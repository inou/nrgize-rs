use super::exec::{execute_with, resolve_file, AuditMeta};
use crate::engine::eval;

#[derive(clap::Args)]
pub struct ValidateArgs {
    /// Task to validate. Omit to evaluate only the top level.
    pub task: Option<String>,
    /// String arguments for this task.
    pub args: Vec<String>,
    #[arg(long)]
    pub file: Option<String>,
}

pub fn execute(args: &ValidateArgs) -> i32 {
    let path = match resolve_file(&args.file, "Choose a script with --file.") {
        Ok(p) => p,
        Err(e) => {
            eprintln!("Error: {e}");
            return 1;
        }
    };
    let meta = AuditMeta {
        command: "validate",
        target: args.task.as_deref(),
        args: &args.args,
        json: false,
    };
    execute_with(
        &path,
        true,
        None,
        super::destination(),
        meta,
        |p, ctx| match &args.task {
            Some(task) => eval::run_fn(p, task, &args.args, ctx),
            None => eval::run_file(p, ctx),
        },
    )
}
