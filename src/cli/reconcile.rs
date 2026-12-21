//! Reconciliation proves the committed route is safe before clearing a journal.
//! Never guess the winner of an interrupted switch or remove a live backend.
use super::status::{self, ProbeResult};
use crate::engine::{
    releases::History,
    remote_lock::RemoteLock,
    runner::RealRunner,
    state::{self, StateStore},
};
use std::sync::Arc;

#[derive(clap::Args)]
pub struct ReconcileArgs {
    pub service: String,
    #[arg(long)]
    pub host: Option<String>,
    /// Inspect only (the default).
    #[arg(long, conflicts_with = "apply")]
    pub dry_run: bool,
    /// Clear verified transition records under the deployment locks.
    #[arg(long)]
    pub apply: bool,
}

#[derive(serde::Deserialize)]
struct Transition {
    runtime: Option<String>,
    previous_runtime: Option<String>,
    new_name: String,
    new_port: u16,
    old_target: String,
    image: String,
}

pub fn execute(args: &ReconcileArgs) -> i32 {
    match reconcile(args) {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("Error: {}", super::audit::display_safe(&e));
            1
        }
    }
}

fn reconcile(args: &ReconcileArgs) -> Result<(), String> {
    let service = &args.service;
    let root = state::find_project_root()?;
    let mut lock = if args.apply {
        Some(state::open_lock(&root).map_err(|e| e.to_string())?)
    } else {
        None
    };
    let _guard = lock
        .as_mut()
        .map(|l| l.try_write())
        .transpose()
        .map_err(|e| format!("State is locked: {e}"))?;
    let mut store = StateStore::load(&root)?.with_dest(super::destination());
    let history = History::load(&store, service)?;
    let mut hosts = status::status_hosts(&store, service);
    if let Some(h) = &args.host {
        hosts.retain(|name| name == h);
    }
    if hosts.is_empty() {
        return Err("No matching hosts recorded".into());
    }
    let runner = Arc::new(RealRunner::default());
    let mut locks = Vec::new();
    if args.apply {
        for host in &hosts {
            locks.push(RemoteLock::acquire(
                runner.clone(),
                host,
                &format!("/tmp/nrg-deploy-lock-{service}"),
            )?);
        }
    }
    let mut clear = Vec::new();
    let mut unresolved = Vec::new();
    for host in hosts {
        let report = status::inspect(&store, &history, &*runner, service, &host, false)?;
        let key = format!("{service}.transition.{host}");
        let mut verified = report.consistent();
        let mut action = "consistent";
        if let Some(raw) = store.get(&key) {
            let t: Transition =
                serde_json::from_str(&raw).map_err(|_| format!("Invalid transition for {host}"))?;
            let new_target = format!("localhost:{}", t.new_port);
            let name_ok = t.new_name.starts_with(&format!("{service}-web-"))
                && t.new_name.ends_with(&format!("-{}", t.new_port));
            let committed = report.target.as_ref() == Some(&new_target)
                && report.expected_image.as_ref() == Some(&t.image);
            let restored =
                report.target.as_ref() == Some(&t.old_target) && t.old_target != new_target;
            verified &= name_ok && (committed || restored);
            // The route may have reverted to a healthy release on a different
            // runtime. Its absence check cannot prove the candidate was removed.
            let mut runtimes = vec![report.runtime.as_str()];
            for cmd in [t.runtime.as_deref(), t.previous_runtime.as_deref()]
                .into_iter()
                .flatten()
            {
                if !crate::engine::releases::valid_runtime(cmd) {
                    return Err(format!("Invalid transition runtime for {host}"));
                }
                if !runtimes.contains(&cmd) {
                    runtimes.push(cmd);
                }
            }
            for runtime in runtimes {
                let old = format!("{service}-web-old");
                let canonical = format!("{service}-web");
                let mut names = vec![&t.new_name, &old];
                if runtime != report.runtime {
                    names.push(&canonical);
                }
                for name in names {
                    let (probe, _, _) = status::probe_container(&*runner, &host, runtime, name);
                    if !matches!(probe, ProbeResult::NotDeployed) {
                        println!(
                            "  Inspect {} with {runtime} before clearing the transition",
                            super::audit::display_safe(name)
                        );
                        verified = false;
                    }
                }
            }
            if verified {
                let release = history
                    .hosts
                    .get(&host)
                    .and_then(|h| history.find(h.current))
                    .ok_or("Missing release snapshot")?;
                verified = crate::engine::live::health_check(&report, release, &*runner)?;
                if !verified {
                    println!(
                        "  Health probe failed on {}",
                        super::audit::display_safe(&host)
                    );
                }
            }
            if verified {
                clear.push(key);
                action = "clear verified transition";
            }
        }
        if !verified {
            action = "manual inspection required";
            unresolved.push(host.clone());
        }
        println!(
            "{}  {}  {action}",
            super::audit::display_safe(&host),
            report.summary()
        );
    }
    if !unresolved.is_empty() {
        return Err(format!(
            "Unverified hosts: {}. No records changed.",
            unresolved.join(", ")
        ));
    }
    if args.apply && !clear.is_empty() {
        store.update(Default::default(), &clear)?;
        println!("Cleared {} verified transition(s).", clear.len());
    } else if !args.apply {
        println!("Preview only. Use --apply to clear verified transitions.");
    }
    Ok(())
}
