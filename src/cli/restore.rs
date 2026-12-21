use crate::engine::state::{self, StateStore};

#[derive(clap::Args)]
pub struct RestoreArgs {
    /// Replace the project state from state.json.bak. The default only checks it.
    #[arg(long)]
    pub apply: bool,
}

pub fn execute(args: &RestoreArgs) -> i32 {
    if super::destination().is_some() {
        eprintln!("Restoration covers all destinations. Omit --dest.");
        return 2;
    }
    match state::find_project_root().and_then(|root| StateStore::restore(&root, args.apply)) {
        Ok(summary) => {
            println!("{summary}");
            0
        }
        Err(e) => {
            eprintln!("Restore failed: {}", super::audit::display_safe(&e));
            1
        }
    }
}
