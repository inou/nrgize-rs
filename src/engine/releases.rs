//! Versioned deployment history. The caller publishes this and the compatibility
//! keys in one state_update so a crash cannot advance only one view.
use super::{context::SharedCtx, state::StateStore};
use rhai::{Engine, EvalAltResult, Map};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Serialize, Deserialize, Clone)]
pub struct Release {
    pub id: u64,
    pub version: String,
    pub image: String,
    pub deployed_at: String,
    pub hosts: Vec<String>,
    pub runtime: String,
    pub config: String,
    #[serde(default)]
    pub runtimes: BTreeMap<String, String>,
    #[serde(default)]
    pub targets: BTreeMap<String, String>,
    #[serde(default)]
    pub metrics: BTreeMap<String, Vec<f64>>,
    #[serde(default)]
    pub rollback: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resume_id: Option<String>,
    #[serde(default)]
    pub parallelism: Option<u32>,
    #[serde(default)]
    pub migration: Option<String>,
}
#[derive(Default, Serialize, Deserialize)]
pub struct Host {
    pub current: u64,
    pub previous: Option<u64>,
}
#[derive(Default, Serialize, Deserialize)]
pub struct History {
    pub entries: Vec<Release>,
    pub hosts: BTreeMap<String, Host>,
}
pub fn valid_runtime(cmd: &str) -> bool {
    matches!(cmd, "docker" | "podman" | "nerdctl")
}

fn fallback_runtime(store: &StateStore, service: &str) -> Result<String, String> {
    let cmd = store
        .get(&format!("{service}.runtime.cmd"))
        .or_else(|| store.get("nrg.runtime.cmd"))
        .unwrap_or_else(|| "docker".into());
    // Legacy integrations can use a single custom executable. Keep it
    // shell-safe for the administrative commands that interpolate it.
    if cmd.is_empty()
        || cmd.starts_with('-')
        || !cmd
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_-./".contains(&b))
    {
        return Err("invalid persisted container runtime".into());
    }
    Ok(cmd)
}

impl Release {
    pub fn runtime_for(&self, host: &str) -> &str {
        self.runtimes.get(host).unwrap_or(&self.runtime)
    }
}

impl History {
    pub fn runtime_for(
        &self,
        store: &StateStore,
        service: &str,
        host: &str,
    ) -> Result<String, String> {
        if let Some(release) = self.hosts.get(host).and_then(|h| self.find(h.current)) {
            return Ok(release.runtime_for(host).to_owned());
        }
        // A first deployment can stop before it publishes a release.
        if let Some(raw) = store.get(&format!("{service}.transition.{host}")) {
            if let Ok(value) = serde_json::from_str::<serde_json::Value>(&raw) {
                if let Some(cmd) = value["runtime"].as_str() {
                    if !valid_runtime(cmd) {
                        return Err("invalid transition runtime".into());
                    }
                    return Ok(cmd.to_owned());
                }
            }
        }
        fallback_runtime(store, service)
    }

    pub fn load(store: &StateStore, service: &str) -> Result<Self, String> {
        let get = |field: &str| store.get(&format!("{service}.{field}"));
        if let Some(raw) = get("history") {
            let h: Self = serde_json::from_str(&raw)
                .map_err(|_| format!("Invalid release history for {service}"))?;
            if h.entries.iter().any(|r| {
                !valid_runtime(&r.runtime) || r.runtimes.values().any(|c| !valid_runtime(c))
            }) {
                return Err("invalid persisted container runtime".into());
            }
            if h.entries.windows(2).any(|p| p[0].id >= p[1].id)
                || h.hosts.values().any(|host| {
                    h.find(host.current).is_none()
                        || host.previous.is_some_and(|id| h.find(id).is_none())
                })
            {
                return Err(format!("Inconsistent release history for {service}"));
            }
            return Ok(h);
        }
        // Seed both pointers before the first subset operation on a legacy project.
        let mut h = Self::default();
        let hosts = store.hosts_for(service);
        for (field, config) in [("prev", "prev_config"), ("image", "config")] {
            if let Some(image) = get(field) {
                let current = field == "image";
                let version = image
                    .rsplit('/')
                    .next()
                    .and_then(|s| s.rsplit_once(':'))
                    .map(|(_, v)| v)
                    .unwrap_or("latest");
                let id = h.entries.len() as u64 + 1;
                h.entries.push(Release {
                    id,
                    version: if current { get("version") } else { None }
                        .unwrap_or_else(|| version.into()),
                    image,
                    config: get(config)
                        .or_else(|| get("config"))
                        .unwrap_or_else(|| "{}".into()),
                    runtime: fallback_runtime(store, service)?,
                    runtimes: BTreeMap::new(),
                    targets: if current {
                        hosts
                            .iter()
                            .filter_map(|host| {
                                get(&format!("target.{host}")).map(|v| (host.clone(), v))
                            })
                            .collect()
                    } else {
                        BTreeMap::new()
                    },
                    metrics: BTreeMap::new(),
                    rollback: false,
                    resume_id: None,
                    parallelism: None,
                    hosts: hosts.clone(),
                    deployed_at: if current { get("deployed_at") } else { None }
                        .unwrap_or_default(),
                    migration: if current {
                        get("pre_deploy_probe")
                    } else {
                        None
                    },
                });
                if current {
                    for host in &hosts {
                        h.hosts.insert(
                            host.clone(),
                            Host {
                                current: id,
                                previous: (id > 1).then_some(id - 1),
                            },
                        );
                    }
                }
            }
        }
        Ok(h)
    }
    pub fn find(&self, id: u64) -> Option<&Release> {
        self.entries.iter().find(|r| r.id == id)
    }
    fn push(&mut self, mut release: Release, limit: usize) -> Result<(), String> {
        release.id = self
            .entries
            .last()
            .map_or(0, |r| r.id)
            .checked_add(1)
            .ok_or("release id exhausted")?;
        // A legacy state file may have only the service image and no host list.
        let legacy = self.hosts.is_empty() && self.entries.iter().all(|r| r.hosts.is_empty());
        for host in &release.hosts {
            let previous = match self.hosts.get(host) {
                Some(old)
                    if self
                        .find(old.current)
                        .is_some_and(|r| r.image == release.image) =>
                {
                    old.previous
                }
                Some(old) => Some(old.current),
                None if legacy => self
                    .entries
                    .iter()
                    .rev()
                    .find(|r| r.image != release.image)
                    .map(|r| r.id),
                None => None,
            };
            self.hosts.insert(
                host.clone(),
                Host {
                    current: release.id,
                    previous,
                },
            );
        }
        self.entries.push(release);
        let mut keep = BTreeSet::new();
        for host in self.hosts.values() {
            keep.insert(host.current);
            keep.extend(host.previous);
        }
        keep.extend(self.entries.iter().rev().take(limit).map(|r| r.id));
        self.entries.retain(|r| keep.contains(&r.id));
        Ok(())
    }

    pub fn target(&self, hosts: &[String], selector: &str) -> Result<Option<&Release>, String> {
        if !selector.is_empty() {
            let found = if let Some(id) = selector.strip_prefix('#') {
                id.parse().ok().and_then(|id| self.find(id))
            } else {
                self.entries
                    .iter()
                    .rev()
                    .find(|r| r.version == selector || r.image == selector)
            };
            return found
                .map(Some)
                .ok_or_else(|| format!("Unknown release {selector:?} in deployment history"));
        }
        let mut selected: Option<&Release> = None;
        for host in hosts {
            if let Some(r) = self
                .hosts
                .get(host)
                .and_then(|h| h.previous)
                .and_then(|id| self.find(id))
            {
                if selected.is_some_and(|s| s.image != r.image || s.config != r.config) {
                    return Err("Hosts have different rollback targets. Select a release with --to or roll back hosts separately.".into());
                }
                selected = Some(r);
            }
        }
        // A new host may join a fleet rollback of the release it just joined.
        // On its own it has no predecessor, and an unrelated host must never
        // supply one just because the service-level compatibility key exists.
        if let Some(target) = selected {
            for host in hosts {
                let current = self.hosts.get(host).and_then(|h| self.find(h.current));
                if self.hosts.get(host).is_some_and(|h| h.previous.is_some()) {
                    continue;
                }
                let compatible = current.is_some_and(|r| {
                    r.image == target.image
                        || hosts.iter().any(|other| {
                            self.hosts.get(other).is_some_and(|h| {
                                h.previous.is_some()
                                    && self.find(h.current).is_some_and(|o| o.image == r.image)
                            })
                        })
                });
                if !compatible {
                    return Err(format!(
                        "No compatible previous release for {host}. Select a release with --to."
                    ));
                }
            }
        }
        Ok(selected)
    }
}

// Called under the deployment locks. Only a current, healthy snapshot can
// stand in for work on retry. Do not retain the state mutex during probes.
fn verified_checkpoints(
    ctx: &SharedCtx,
    service: &str,
    hosts: rhai::Array,
    id: &str,
    image: &str,
    config: &str,
) -> Result<rhai::Array, Box<EvalAltResult>> {
    let history = History::load(&ctx.state.lock().unwrap(), service)?;
    let checkpoints: Vec<_> = history
        .entries
        .iter()
        .filter(|r| r.resume_id.as_deref() == Some(id))
        .collect();
    if checkpoints
        .iter()
        .any(|r| r.image != image || r.config != config)
    {
        return Err(
            "Resume ID already belongs to a different image or release configuration".into(),
        );
    }
    let mut completed = Vec::new();
    for host in hosts {
        let host = host.into_string().map_err(|_| "invalid checkpoint host")?;
        let Some(release) = checkpoints.iter().rev().find(|r| r.hosts.contains(&host)) else {
            continue;
        };
        if history.hosts.get(&host).map(|p| p.current) != Some(release.id)
            || release.runtime_for(&host) != super::builtins::probe::runtime_cmd(ctx, &host)
        {
            return Err(format!("Release or runtime changed on {host} since checkpoint").into());
        }
        let saved = super::live::inspect(
            &ctx.state.lock().unwrap(),
            &history,
            &*ctx.runner,
            service,
            &host,
            true,
        )?;
        if saved.pending || saved.target.as_ref() != release.targets.get(&host) {
            return Err(format!("Pending transition or changed target on {host}").into());
        }
        let live = super::live::probe_report(saved, &*ctx.runner, service);
        ctx.check_interrupt()?;
        if !live.consistent() || !super::live::health_check(&live, release, &*ctx.runner)? {
            return Err(format!("Cannot verify deployment checkpoint on {host}").into());
        }
        completed.push(host.into());
    }
    Ok(completed)
}

pub fn register(engine: &mut Engine, ctx: SharedCtx) {
    engine.register_fn("pinned_image", pinned_image);
    let c = ctx.clone();
    engine.register_fn(
        "verified_checkpoints",
        move |service: &str, hosts: rhai::Array, id: &str, image: &str, config: &str| {
            verified_checkpoints(&c, service, hosts, id, image, config)
        },
    );
    let c = ctx.clone();
    engine.register_fn(
        "recorded_runtimes",
        move |service: &str, hosts: rhai::Array| -> Result<Map, Box<EvalAltResult>> {
            let store = c.state.lock().unwrap();
            let history = History::load(&store, service)?;
            let mut map = Map::new();
            for host in hosts {
                let host = host.into_string().map_err(|_| "invalid host")?;
                let runtime = history.runtime_for(&store, service, &host)?;
                map.insert(host.into(), runtime.into());
            }
            Ok(map)
        },
    );
    let c = ctx.clone();
    engine.register_fn(
        "release_history",
        move |service: &str| -> Result<String, Box<EvalAltResult>> {
            let history = History::load(&c.state.lock().unwrap(), service)?;
            serde_json::to_string(&history).map_err(|e| e.to_string().into())
        },
    );
    let c = ctx.clone();
    engine.register_fn(
        "release_snapshot",
        move |service: &str, record: &str, limit: i64| -> Result<String, Box<EvalAltResult>> {
            let mut history = History::load(&c.state.lock().unwrap(), service)?;
            let entry: Release =
                serde_json::from_str(record).map_err(|_| "invalid release snapshot")?;
            history.push(
                entry,
                usize::try_from(limit).map_err(|_| "invalid history limit")?,
            )?;
            serde_json::to_string(&history).map_err(|e| e.to_string().into())
        },
    );
    let c = ctx.clone();
    engine.register_fn(
        "release_previous",
        move |service: &str, host: &str| -> Result<Map, Box<EvalAltResult>> {
            let h = History::load(&c.state.lock().unwrap(), service)?;
            let mut result = Map::new();
            if let Some(r) = h
                .hosts
                .get(host)
                .and_then(|p| p.previous)
                .and_then(|id| h.find(id))
            {
                result.insert("version".into(), r.version.clone().into());
                result.insert("image".into(), r.image.clone().into());
            }
            Ok(result)
        },
    );
    engine.register_fn(
        "release_target",
        move |service: &str,
              hosts: rhai::Array,
              selector: &str|
              -> Result<Map, Box<EvalAltResult>> {
            let hosts = hosts
                .into_iter()
                .map(|h| h.into_string().map_err(|_| "invalid host"))
                .collect::<Result<Vec<_>, _>>()?;
            let h = History::load(&ctx.state.lock().unwrap(), service)?;
            let mut result = Map::new();
            if let Some(r) = h.target(&hosts, selector)? {
                result.insert("version".into(), r.version.clone().into());
                result.insert("image".into(), r.image.clone().into());
                result.insert("config".into(), r.config.clone().into());
                if let Ok(cfg) = serde_json::from_str(&r.config) {
                    register_config(&ctx, &cfg);
                }
            }
            Ok(result)
        },
    );
}

/// Resolve a tagged pull to the manifest digest returned by that very pull.
/// Resolving via a separate tag lookup would race registry updates.
pub fn pinned_image(image: &str, output: &str) -> Result<String, Box<EvalAltResult>> {
    let digest = output
        .lines()
        .filter_map(|line| line.trim().strip_prefix("Digest: sha256:"))
        .next_back()
        .filter(|s| s.len() == 64 && s.bytes().all(|c| c.is_ascii_hexdigit()))
        .ok_or("Cannot pin image: runtime pull did not return a sha256 manifest digest")?;
    let repo = match image.rsplit_once(':') {
        Some((r, tag)) if !tag.contains('/') => r,
        _ => image,
    };
    Ok(format!("{repo}@sha256:{digest}"))
}

pub(super) fn register_config(ctx: &SharedCtx, value: &serde_json::Value) {
    match value {
        serde_json::Value::String(s) if !s.is_empty() => ctx.register_secret(s),
        serde_json::Value::Array(a) => {
            for v in a {
                register_config(ctx, v);
            }
        }
        serde_json::Value::Object(o) => {
            for v in o.values() {
                register_config(ctx, v);
            }
        }
        _ => (),
    }
}
