//! Compare retained snapshots offline. Only public metadata and the names of
//! changed configuration sections may cross the presentation boundary.
use super::audit::display_safe;
use crate::engine::{
    releases::{History, Release},
    state::{self, StateStore},
};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};

#[derive(clap::Args)]
pub struct DiffArgs {
    pub service: String,
    /// Earlier version, image or #ID. Defaults to the penultimate snapshot.
    pub from: Option<String>,
    /// Later version, image or #ID. Defaults to the newest snapshot.
    pub to: Option<String>,
    #[arg(long)]
    pub json: bool,
}

fn select<'a>(
    h: &'a History,
    selector: &Option<String>,
    offset: usize,
) -> Result<&'a Release, String> {
    match selector {
        Some(s) if s.trim().is_empty() => Err("Empty release selector".into()),
        Some(s) => h.target(&[], s)?.ok_or_else(|| "Unknown release".into()),
        None => h
            .entries
            .iter()
            .rev()
            .nth(offset)
            .ok_or_else(|| "Need two retained releases to compare".into()),
    }
}

fn host(r: &Release, name: &str) -> Value {
    if !r.hosts.iter().any(|h| h == name) {
        return Value::Null;
    }
    json!({"runtime":r.runtime_for(name), "target":r.targets.get(name), "metrics":r.metrics.get(name)})
}

fn compare(args: &DiffArgs) -> Result<Value, String> {
    let root = state::find_project_root()?;
    let store = StateStore::load(&root)?.with_dest(super::destination());
    let history = History::load(&store, &args.service)?;
    let a = select(&history, &args.from, 1)?;
    let b = select(&history, &args.to, 0)?;
    let mut changes = BTreeMap::new();
    let mut change = |name: String, before: Value, after: Value| {
        if before != after {
            changes.insert(name, json!({"from": before, "to":after}));
        }
    };
    change("image".into(), json!(a.image), json!(b.image));
    change("version".into(), json!(a.version), json!(b.version));
    change(
        "parallelism".into(),
        json!(a.parallelism),
        json!(b.parallelism),
    );
    change("rollback".into(), json!(a.rollback), json!(b.rollback));
    for h in a.hosts.iter().chain(&b.hosts).collect::<BTreeSet<_>>() {
        change(format!("host {h}"), host(a, h), host(b, h));
    }
    let config = |r: &Release| {
        serde_json::from_str::<BTreeMap<String, Value>>(&r.config)
            .map_err(|_| format!("Invalid saved configuration for #{}", r.id))
    };
    let (left, right) = (config(a)?, config(b)?);
    let mut sections = BTreeSet::new();
    for key in left.keys().chain(right.keys()) {
        if left.get(key) != right.get(key) {
            sections.insert(match key.as_str() {
                "envs"
                | "volumes"
                | "network"
                | "domain"
                | "health_path"
                | "health_attempts"
                | "health_consecutive"
                | "health_timeout"
                | "health_interval"
                | "publish_all_interfaces"
                | "container_port"
                | "keep_images"
                | "pre_deploy"
                | "pre_deploy_cmd"
                | "pre_deploy_undo"
                | "post_deploy_cmd"
                | "history_limit" => key.as_str(),
                _ => "other",
            });
        }
    }
    if a.migration != b.migration {
        sections.insert("migration");
    }
    Ok(
        json!({"service":args.service,"from":a.id,"to":b.id,"changes":changes,"changed_config":sections}),
    )
}

pub fn execute(args: &DiffArgs) -> i32 {
    let diff = match compare(args) {
        Ok(v) => v,
        Err(e) => {
            eprintln!("Diff failed: {}", display_safe(&e));
            return 1;
        }
    };
    if args.json {
        println!("{diff}");
    } else {
        println!(
            "{}  #{} → #{}",
            display_safe(&args.service),
            diff["from"],
            diff["to"]
        );
        let changes = diff["changes"].as_object().unwrap();
        let config = diff["changed_config"].as_array().unwrap();
        if changes.is_empty() && config.is_empty() {
            println!("No release differences.");
        }
        for (name, value) in changes {
            println!(
                "  {}  {} → {}",
                display_safe(name),
                display_safe(&value["from"].to_string()),
                display_safe(&value["to"].to_string())
            );
        }
        for section in config {
            println!("  config  {} changed", section.as_str().unwrap());
        }
    }
    0
}
