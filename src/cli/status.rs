//! `nrg status [service]` — show the deployed version/image and per-host state for a service
//! (or every service found in state), by reading `.energize/state.json` and, unless
//! `--offline`, probing each host's canonical container (`<service>-web`, per `lib/deploy.rhai`'s
//! naming convention) over SSH.

pub(super) use crate::engine::live::{inspect, probe_container, ProbeResult};
use crate::engine::releases::History;
use crate::engine::state::{self, StateStore};
use crate::engine::{live::HostReport, runner::RealRunner};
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
    /// Fail on missing hosts, unhealthy containers, mixed versions, image, port or route drift,
    /// or pending switches. Does not send an HTTP request to the app.
    #[arg(long, conflicts_with = "offline")]
    pub check: bool,
    /// Emit structured service and host status.
    #[arg(long)]
    pub json: bool,
}

pub(super) fn collect(
    service: &Option<String>,
    offline: bool,
    host_filter: Option<&str>,
) -> Result<(Vec<ServiceReport>, bool), String> {
    let root = state::find_project_root()?;
    let store = StateStore::load(&root)?.with_dest(super::destination());
    let services = match service {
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
        let history = History::load(&store, &svc)?;
        let mut hosts = Vec::new();
        for host in status_hosts(&store, &svc) {
            if host_filter.is_some_and(|filter| filter != host) {
                continue;
            }
            let report = inspect(&store, &history, &runner, &svc, &host, offline)?;
            ok &= report.consistent() && !report.pending;
            hosts.push(report);
        }
        if host_filter.is_some() && hosts.is_empty() {
            continue;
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
    Ok((reports, ok))
}

pub fn execute(args: &StatusArgs) -> i32 {
    let (reports, ok) = match collect(&args.service, args.offline, None) {
        Ok(v) => v,
        Err(e) => {
            eprintln!("Error: {}", safe(&e));
            return 1;
        }
    };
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
pub(super) struct ServiceReport {
    pub mixed: bool,
    pub service: String,
    version: Option<String>,
    image: Option<String>,
    pub deployed_at: Option<String>,
    previous: Option<String>,
    pub hosts: Vec<HostReport>,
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
    pub fn summary(&self) -> String {
        let field = |v: &Option<String>| safe(v.as_deref().unwrap_or("?"));
        let mut s = format!(
            "target {:<22} [{}] {}  expected {}  previous {}",
            safe(self.target.as_deref().unwrap_or("(unknown)")),
            describe(&self.probe),
            self.runtime,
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
