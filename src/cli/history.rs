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
        if args.json {
            rows.push(serde_json::json!({"id":r.id,"version":r.version,"image":r.image,"deployed_at":r.deployed_at,
                "hosts":r.hosts,"current_hosts":active,"runtime":r.runtime,"schema_probe":r.migration.is_some()}));
        } else {
            println!(
                "#{}  {}  {}  {}  hosts [{}]  current [{}]",
                r.id,
                display_safe(&r.deployed_at),
                display_safe(&r.version),
                display_safe(&r.image),
                display_safe(&r.hosts.join(", ")),
                display_safe(&active.join(", "))
            );
        }
    }
    if args.json {
        println!("{}", serde_json::Value::Array(rows));
    } else if h.entries.is_empty() {
        println!("No recorded releases.");
    }
    0
}
