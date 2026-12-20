//! `nrg status [service]` — show the deployed version/image and per-host state for a service
//! (or every service found in state), by reading `.energize/state.json` and, unless
//! `--offline`, probing each host's canonical container (`<service>-web`, per `lib/deploy.rhai`'s
//! naming convention) over SSH.

use crate::engine::releases::History;
use crate::engine::runner::{CommandRunner, RealRunner};
use crate::engine::secret::posix_quote;
use crate::engine::state::{self, StateStore};
use clap::Args;
use crossterm::style::Stylize;

#[derive(Args)]
pub struct StatusArgs {
    /// Service name (the `service` argument passed to `deploy()`). Shows every service found
    /// in state if omitted.
    pub service: Option<String>,

    /// Skip the live per-host container probe; show only what's recorded in state.json.
    #[arg(long)]
    pub offline: bool,
    /// Require healthy containers, expected images, Caddy routes and no pending switches.
    #[arg(long, conflicts_with = "offline")]
    pub check: bool,
    /// Emit structured service and host status.
    #[arg(long)]
    pub json: bool,
}

pub fn execute(args: &StatusArgs) -> i32 {
    let root = match state::find_project_root() {
        Ok(r) => r,
        Err(e) => {
            eprintln!("Error: {e}");
            return 1;
        }
    };
    let store = match StateStore::load(&root).map(|s| s.with_dest(crate::cli::destination())) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("Error: {e}");
            return 1;
        }
    };

    let services = match &args.service {
        Some(s) => vec![s.clone()],
        None => {
            let mut services = store.services();
            services.extend(
                store
                    .all()
                    .keys()
                    .filter_map(|k| k.split_once(".transition.").map(|(s, _)| s.to_string())),
            );
            services.sort();
            services.dedup();
            services
        }
    };
    let runner = RealRunner::default();
    let mut reports = Vec::new();
    let mut ok = !services.is_empty();
    for svc in services {
        let history = match History::load(&store, &svc) {
            Ok(h) => h,
            Err(e) => {
                eprintln!("Error: {e}");
                return 1;
            }
        };
        let mut hosts = Vec::new();
        for host in status_hosts(&store, &svc) {
            let report = inspect(&store, &history, &runner, &svc, &host, args.offline);
            ok &= report.consistent() && !report.pending;
            hosts.push(report);
        }
        let mixed = [
            hosts
                .iter()
                .filter_map(|h| h.expected_image.as_ref())
                .collect::<std::collections::BTreeSet<_>>(),
            hosts
                .iter()
                .filter_map(|h| h.actual_image.as_ref())
                .collect(),
        ]
        .iter()
        .any(|images| images.len() > 1);
        ok &= !hosts.is_empty() && !mixed;
        reports.push(ServiceReport {
            mixed,
            version: store.get(&format!("{svc}.version")),
            image: store.get(&format!("{svc}.image")),
            deployed_at: store.get(&format!("{svc}.deployed_at")),
            previous: store.get(&format!("{svc}.prev")),
            service: svc,
            hosts,
        });
    }
    if args.json {
        println!("{}", serde_json::to_string_pretty(&reports).unwrap());
    } else if reports.is_empty() {
        println!("No deployed services found in state (run a `deploy()` first).");
    } else {
        for report in reports {
            println!("{}", safe(&report.service).bold());
            println!(
                "  version:      {}",
                safe(
                    report
                        .version
                        .as_deref()
                        .unwrap_or("(none — no deploy recorded)")
                )
            );
            for (label, value) in [
                ("image", report.image),
                ("deployed_at", report.deployed_at),
                ("previous", report.previous),
            ] {
                if let Some(v) = value {
                    println!("  {label}:      {}", safe(&v));
                }
            }
            if report.mixed {
                println!("  Mixed release versions. Check each host before retrying.");
            }
            if report.hosts.is_empty() {
                println!("  hosts:        none recorded");
            } else {
                println!("  hosts:");
            }
            for h in report.hosts {
                println!("    {:<28} {}", safe(&h.host), h.summary());
            }
        }
    }
    if args.check && !ok {
        1
    } else {
        0
    }
}

fn safe(value: &str) -> String {
    super::audit::display_safe(value)
}

#[derive(serde::Serialize)]
struct ServiceReport {
    mixed: bool,
    service: String,
    version: Option<String>,
    image: Option<String>,
    deployed_at: Option<String>,
    previous: Option<String>,
    hosts: Vec<HostReport>,
}
#[derive(serde::Serialize)]
pub(super) struct HostReport {
    host: String,
    pub target: Option<String>,
    pub probe: ProbeResult,
    pub expected_image: Option<String>,
    pub actual_image: Option<String>,
    pub route: Option<String>,
    pub pending: bool,
    pub ports: Vec<String>,
    pub previous_image: Option<String>,
    pub drifted: bool,
}

/// The live state of a probed container, distinguishing "not running" from "no such container"
/// from "couldn't even ask" — a down host, a container that was simply never deployed there, and
/// a cleanly stopped container are three different operator-facing facts, not one.
#[derive(Debug, PartialEq, serde::Serialize)]
#[serde(tag = "state", content = "detail", rename_all = "snake_case")]
pub(super) enum ProbeResult {
    Running {
        healthy: Option<bool>,
    },
    Stopped,
    Offline,
    Failed {
        exit_code: i64,
        message: String,
    },
    /// The host answered SSH, but no container by that name exists there (e.g. `docker inspect`
    /// returned "No such object") — reachable host, nothing deployed under that name.
    NotDeployed,
    /// SSH itself could not reach the host (connection refused/timed out/auth failure).
    Unreachable(String),
}

fn describe(probe: &ProbeResult) -> String {
    match probe {
        ProbeResult::Offline => "offline".into(),
        ProbeResult::Failed { exit_code, message } => {
            format!("probe failed (exit {exit_code}): {}", safe(message))
        }
        ProbeResult::Running {
            healthy: Some(true),
        } => "running, healthy".to_string().green().to_string(),
        ProbeResult::Running {
            healthy: Some(false),
        } => "running, unhealthy".to_string().yellow().to_string(),
        ProbeResult::Running { healthy: None } => "running".to_string().green().to_string(),
        ProbeResult::Stopped => "stopped".to_string().red().to_string(),
        ProbeResult::NotDeployed => "not deployed here".to_string().yellow().to_string(),
        ProbeResult::Unreachable(msg) => format!("{}: {}", "unreachable".red(), safe(msg)),
    }
}

impl HostReport {
    pub fn consistent(&self) -> bool {
        matches!(
            self.probe,
            ProbeResult::Running {
                healthy: None | Some(true)
            }
        ) && !self.drifted
    }
    pub fn summary(&self) -> String {
        let field = |v: &Option<String>| safe(v.as_deref().unwrap_or("?"));
        let mut s = format!(
            "target {:<22} [{}] expected {}  previous {}",
            safe(self.target.as_deref().unwrap_or("(unknown)")),
            describe(&self.probe),
            field(&self.expected_image),
            field(&self.previous_image)
        );
        if self.probe != ProbeResult::Offline {
            let ports = if self.ports.is_empty() {
                "?".to_string()
            } else {
                self.ports.join(",")
            };
            s.push_str(&format!(
                "  actual {}  ports {}  route {}",
                field(&self.actual_image),
                ports,
                field(&self.route)
            ));
        }
        if self.drifted {
            s.push_str("  DRIFT");
        }
        if self.pending {
            s.push_str("  PENDING TRANSITION");
        }
        s
    }
}

pub(super) fn status_hosts(store: &StateStore, svc: &str) -> Vec<String> {
    let mut hosts = store.hosts_for(svc);
    let prefix = format!("{svc}.transition.");
    hosts.extend(
        store
            .all()
            .keys()
            .filter_map(|k| k.strip_prefix(&prefix).map(str::to_string)),
    );
    hosts.sort();
    hosts.dedup();
    hosts
}

pub(super) fn runtime(store: &StateStore, svc: &str) -> String {
    store
        .get(&format!("{svc}.runtime.cmd"))
        .or_else(|| store.get("nrg.runtime.cmd"))
        .unwrap_or_else(|| "docker".into())
}

pub(super) fn inspect(
    store: &StateStore,
    history: &History,
    runner: &dyn CommandRunner,
    svc: &str,
    host: &str,
    offline: bool,
) -> HostReport {
    let target = store.get(&format!("{svc}.target.{host}"));
    let pending = store.get(&format!("{svc}.transition.{host}")).is_some();
    let record = history.hosts.get(host);
    let expected_image = record
        .and_then(|h| history.find(h.current))
        .map(|r| r.image.clone())
        .or_else(|| store.get(&format!("{svc}.image")));
    let previous_image = record
        .and_then(|h| h.previous)
        .and_then(|id| history.find(id))
        .map(|r| r.image.clone());
    let mut report = HostReport {
        host: host.into(),
        target,
        pending,
        expected_image,
        previous_image,
        probe: ProbeResult::Offline,
        actual_image: None,
        ports: vec![],
        route: None,
        drifted: false,
    };
    if offline {
        return report;
    }
    (report.probe, report.actual_image, report.ports) =
        probe_container(runner, host, &runtime(store, svc), &format!("{svc}-web"));
    if report.expected_image.is_some() || pending {
        let url = format!(
            "http://localhost:2019/id/{}",
            crate::engine::builtins::util::percent_encode(svc)
        );
        let out = runner.run_ssh(
            host,
            &format!("curl --max-time 10 -fsS {}", posix_quote(&url)),
        );
        if out.exit_code == 0 {
            report.route = parse_route(&out.stdout, svc);
        }
        report.drifted = report.expected_image.is_none()
            || report.actual_image != report.expected_image
            || report.target.is_none()
            || report.target != report.route
            || !report
                .target
                .as_ref()
                .is_some_and(|t| report.ports.contains(t));
    }
    report
}

// Only the unambiguous single-upstream shape generated by std/caddy is verifiable.
fn parse_route(raw: &str, svc: &str) -> Option<String> {
    let route: serde_json::Value = serde_json::from_str(raw).ok()?;
    if route["@id"] != svc {
        return None;
    }
    let [handler] = route.get("handle")?.as_array()?.as_slice() else {
        return None;
    };
    if handler["handler"] != "reverse_proxy" {
        return None;
    }
    let [upstream] = handler.get("upstreams")?.as_array()?.as_slice() else {
        return None;
    };
    upstream.get("dial")?.as_str().map(str::to_string)
}

pub(super) fn probe_container(
    runner: &dyn CommandRunner,
    host: &str,
    container_cmd: &str,
    name: &str,
) -> (ProbeResult, Option<String>, Vec<String>) {
    let template="{{.State.Running}}|{{if .State.Health}}{{.State.Health.Status}}{{else}}none{{end}}|{{.Config.Image}}|{{json .NetworkSettings.Ports}}";
    let cmd = format!(
        "{} inspect -f {} {}",
        posix_quote(container_cmd),
        posix_quote(template),
        posix_quote(name)
    );
    let out = runner.run_ssh(host, &cmd);
    let mut parts = out.stdout.trim().splitn(4, '|');
    let running = parts.next().unwrap_or_default();
    let health = parts.next().unwrap_or_default();
    let image = parts.next().filter(|s| !s.is_empty()).map(str::to_string);
    let mut ports = vec![];
    if let Some(raw) = parts.next() {
        if let Ok(serde_json::Value::Object(o)) = serde_json::from_str(raw) {
            for (key, bindings) in o {
                if !key.ends_with("/tcp") {
                    continue;
                }
                for binding in bindings.as_array().into_iter().flatten() {
                    if let Some(port) = binding["HostPort"]
                        .as_str()
                        .and_then(|p| p.parse::<u16>().ok())
                    {
                        if matches!(
                            binding["HostIp"].as_str(),
                            Some("127.0.0.1" | "0.0.0.0" | "::" | "::1")
                        ) {
                            ports.push(format!("localhost:{port}"));
                        }
                    }
                }
            }
        }
    }
    (
        parse_probe_output(out.exit_code, &format!("{running}|{health}"), &out.stderr),
        image,
        ports,
    )
}

/// SSH's own reserved exit code when IT fails to connect/authenticate — as opposed to a
/// successful connection whose REMOTE command (`docker inspect`) exits non-zero on its own
/// (e.g. "No such object"). Not airtight (a remote shell could theoretically also exit 255),
/// but it's the documented ssh(1) convention and the only signal we have without a second
/// round-trip.
const SSH_CONNECTION_FAILURE_EXIT: i64 = 255;

fn parse_probe_output(exit_code: i64, stdout: &str, stderr: &str) -> ProbeResult {
    if exit_code == SSH_CONNECTION_FAILURE_EXIT {
        let msg = stderr
            .lines()
            .map(str::trim)
            .find(|l| !l.is_empty())
            .unwrap_or("probe failed")
            .to_string();
        return ProbeResult::Unreachable(msg);
    }
    if exit_code != 0 {
        if crate::engine::builtins::probe::missing_object(exit_code, stderr) {
            return ProbeResult::NotDeployed;
        }
        return ProbeResult::Failed {
            exit_code,
            message: stderr.chars().take(512).collect(),
        };
    }
    let out = stdout.trim();
    let mut parts = out.splitn(2, '|');
    let first = parts.next();
    if !matches!(first, Some("true" | "false")) {
        return ProbeResult::Failed {
            exit_code,
            message: "unexpected inspect output".into(),
        };
    }
    let health = parts.next();
    if !matches!(health, Some("healthy" | "unhealthy" | "starting" | "none")) {
        return ProbeResult::Failed {
            exit_code,
            message: "unexpected inspect health output".into(),
        };
    }
    if first == Some("false") {
        return ProbeResult::Stopped;
    }
    ProbeResult::Running {
        healthy: match health {
            Some("healthy") => Some(true),
            Some("none") => None,
            _ => Some(false),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::runner::FakeRunner;

    #[test]
    fn parses_running_and_healthy() {
        assert_eq!(
            parse_probe_output(0, "true|healthy\n", ""),
            ProbeResult::Running {
                healthy: Some(true)
            }
        );
    }

    #[test]
    fn parses_running_without_healthcheck() {
        assert_eq!(
            parse_probe_output(0, "true|none\n", ""),
            ProbeResult::Running { healthy: None }
        );
    }

    #[test]
    fn parses_running_unhealthy() {
        assert_eq!(
            parse_probe_output(0, "true|unhealthy\n", ""),
            ProbeResult::Running {
                healthy: Some(false)
            }
        );
    }

    #[test]
    fn parses_stopped() {
        assert_eq!(
            parse_probe_output(0, "false|none\n", ""),
            ProbeResult::Stopped
        );
    }

    #[test]
    fn ssh_level_failure_exit_255_is_unreachable() {
        let r = parse_probe_output(
            255,
            "",
            "ssh: connect to host web1 port 22: Connection refused\n",
        );
        assert_eq!(
            r,
            ProbeResult::Unreachable(
                "ssh: connect to host web1 port 22: Connection refused".to_string()
            )
        );
    }

    #[test]
    fn reachable_host_missing_container_is_not_deployed_not_unreachable() {
        // `docker inspect` on a name that was never deployed there exits non-zero (1), but the
        // SSH connection itself succeeded — must not be conflated with a down host (255).
        let r = parse_probe_output(1, "", "Error: No such object: app-web\n");
        assert_eq!(r, ProbeResult::NotDeployed);
    }

    #[test]
    fn probe_container_builds_one_quoted_ssh_call() {
        let runner = FakeRunner::new(); // default canned output: exit 0, empty stdout/stderr
        let _ = probe_container(&runner, "web1", "docker", "app-web; rm -rf /");
        let calls = runner.calls();
        assert_eq!(calls.len(), 1);
        // The container name is single-quote escaped, so an embedded `;` can never break out
        // of the inspect argument (same shell-safety contract as the rest of the stdlib).
        assert!(
            calls[0].contains("'app-web; rm -rf /'"),
            "got: {}",
            calls[0]
        );
    }
}
