mod audit;
mod cli;
mod engine;
mod secrets;
mod ssh;
#[cfg(test)]
mod test_support;
mod trust;

use clap::Parser;
use cli::{Cli, Commands};

fn main() {
    let raw: Vec<String> = std::env::args().collect();
    if let Err(e) = cli::check_dest_conflict(&raw) {
        eprintln!("Error: {e}");
        std::process::exit(2);
    }
    let cli = Cli::parse();
    if let Some(d) = &cli.dest {
        if !engine::state::is_valid_dest_name(d) {
            eprintln!("Error: invalid --dest {d:?}: must be non-empty and contain only letters, digits, '-', or '_'");
            std::process::exit(1);
        }
    }
    cli::set_destination(cli.dest.as_deref());
    if let Some(dest) = &cli.dest {
        eprintln!("[nrg] destination: {}", cli::audit::display_safe(dest));
    }

    let audit_command = match &cli.command {
        Commands::Restore(a) if a.apply => Some("restore"),
        Commands::Remove(_) => Some("remove"),
        Commands::Reconcile(a) if a.apply => Some("reconcile"),
        Commands::Lock(_) => Some("lock"),
        Commands::App(_) => Some("app"),
        Commands::Secrets(_) => Some("secrets"),
        Commands::Setup(args) if !args.dry_run => Some("setup"),
        _ => None,
    };
    let audit_root = audit_command.and_then(|_| engine::state::find_project_root().ok());
    let mut audit_args = cli::destination()
        .map(|d| vec![format!("--dest={d}")])
        .unwrap_or_default();
    let target = admin_metadata(&cli.command, &mut audit_args);
    if let (Some(command), Some(root)) = (audit_command, &audit_root) {
        audit::append(
            root,
            &audit::AuditEntry::new(command, "", target.as_deref(), &audit_args, "begin".into()),
        );
    }
    let exit_code = match cli.command {
        Commands::Dashboard(args) => cli::dashboard::execute(&args),
        Commands::Diff(args) => cli::diff::execute(&args),
        Commands::Restore(args) => cli::restore::execute(&args),
        Commands::Reconcile(args) => cli::reconcile::execute(&args),
        Commands::History(args) => cli::history::execute(&args),
        Commands::Validate(args) => cli::validate::execute(&args),
        Commands::Rehearse(args) => cli::rehearse::execute(&args),
        Commands::Run(args) => cli::run::execute(&args),
        Commands::Tasks(args) => cli::tasks::execute(&args),
        Commands::Ssh(args) => cli::ssh::execute(&args),
        Commands::Init(args) => cli::init::execute(&args),
        Commands::Doctor(args) => cli::doctor::execute(&args),
        Commands::Secrets(args) => cli::secrets::execute(&args),
        Commands::Exec(args) => cli::exec::execute(&args),
        Commands::Status(args) => cli::status::execute(&args),
        Commands::Audit(args) => cli::audit::execute(&args),
        Commands::Logs(args) => cli::logs::execute(&args),
        Commands::App(args) => cli::app::execute(&args),
        Commands::Remove(args) => cli::remove::execute(&args),
        Commands::Rollback(args) => cli::rollback::execute(&args),
        Commands::Lock(args) => cli::lock::execute(&args),
        Commands::Setup(args) => cli::setup::execute(&args),
    };

    if let (Some(command), Some(root)) = (audit_command, &audit_root) {
        audit::append(
            root,
            &audit::AuditEntry::new(
                command,
                "",
                target.as_deref(),
                &audit_args,
                if exit_code == 0 {
                    "success".into()
                } else {
                    format!("failed (exit {exit_code})")
                },
            ),
        );
    }
    std::process::exit(exit_code);
}

// Record only operation metadata. Arbitrary command arguments and secret tokens
// must never be copied into an administrative entry.
fn admin_metadata(command: &Commands, args: &mut Vec<String>) -> Option<String> {
    use cli::{app::AppCommand, lock::LockCommand, secrets::SecretsCommand};
    let (service, host) = match command {
        Commands::Remove(a) => {
            args.push(if a.yes { "--yes" } else { "preview" }.into());
            if a.purge_state {
                args.push("--purge-state".into());
            }
            (&a.service, &a.host)
        }
        Commands::Reconcile(a) => {
            args.push("--apply".into());
            (&a.service, &a.host)
        }
        Commands::App(a) => match &a.command {
            AppCommand::Exec(a) => {
                args.push("exec".into());
                (&a.service, &a.host)
            }
        },
        Commands::Lock(a) => match &a.command {
            LockCommand::Status(a) => {
                args.push("status".into());
                (&a.service, &a.host)
            }
            LockCommand::Acquire(a) => {
                args.push("acquire".into());
                (&a.service, &a.host)
            }
            LockCommand::Release(a) => {
                args.push("release".into());
                args.push(if a.yes { "--yes" } else { "preview" }.into());
                (&a.service, &a.host)
            }
        },
        Commands::Setup(a) => {
            args.extend(a.hosts.iter().map(|h| format!("--host={h}")));
            return None;
        }
        Commands::Secrets(a) => {
            args.push(
                match &a.command {
                    SecretsCommand::Init => "init",
                    SecretsCommand::Encrypt { .. } => "encrypt",
                    SecretsCommand::Decrypt { .. } => "decrypt",
                }
                .into(),
            );
            return None;
        }
        _ => return None,
    };
    args.push(match host {
        Some(h) => format!("--host={h}"),
        None => "hosts-from-state".into(),
    });
    Some(service.clone())
}
