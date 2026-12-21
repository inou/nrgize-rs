use super::audit::display_safe;
use crate::engine::{
    releases::History,
    state::{self, StateStore},
};

#[derive(clap::Args)]
pub struct HistoryArgs {
    pub service: String,
    #[arg(long)]
    pub json: bool,
}
pub fn execute(args: &HistoryArgs) -> i32 {
    let result = state::find_project_root()
        .and_then(|root| StateStore::load(&root))
        .and_then(|s| History::load(&s.with_dest(super::destination()), &args.service));
    let h = match result {
        Ok(h) => h,
        Err(e) => {
            eprintln!("Error: {e}");
            return 1;
        }
    };
    let mut rows = Vec::new();
    for r in h.entries.iter().rev() {
        let active: Vec<_> = h
            .hosts
            .iter()
            .filter(|(_, v)| v.current == r.id)
            .map(|(k, _)| k.clone())
            .collect();
        let operation = if r.rollback { "rollback" } else { "deploy" };
        let previous: Vec<_> = h
            .hosts
            .iter()
            .filter(|(_, v)| v.previous == Some(r.id))
            .map(|(k, _)| k.clone())
            .collect();
        if args.json {
            rows.push(serde_json::json!({
                "id": r.id, "version": r.version, "image": r.image, "deployed_at": r.deployed_at,
                "hosts": r.hosts, "current_hosts": active, "previous_hosts": previous, "runtime": r.runtime,
                "resume_id": r.resume_id, "schema_probe": r.migration.is_some(), "operation":operation, "runtimes": r.runtimes,
                "targets": r.targets, "metrics":r.metrics, "parallelism":r.parallelism
            }));
        } else {
            println!(
                "#{}  {}  {}  {}  {}  current [{}]  previous [{}]",
                r.id,
                display_safe(&r.deployed_at),
                operation,
                display_safe(&r.version),
                display_safe(&r.image),
                display_safe(&active.join(", ")),
                display_safe(&previous.join(", "))
            );
            for host in &r.hosts {
                let target = r.targets.get(host).map_or("?", String::as_str);
                let samples = r
                    .metrics
                    .get(host)
                    .map(|values| format!("  metric {values:?}"))
                    .unwrap_or_default();
                println!(
                    "    {}  {}  {}{}",
                    display_safe(host),
                    r.runtime_for(host),
                    display_safe(target),
                    samples
                );
            }
        }
    }
    if args.json {
        println!("{}", serde_json::Value::Array(rows));
    } else if h.entries.is_empty() {
        println!("No recorded releases.");
    }
    0
}
