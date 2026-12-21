//! Final gate for a deployment. The transaction owns rollback and the old
//! containers until this check returns. No background task survives it.
use super::exec::{effect, to_result};
use crate::engine::{context::SharedCtx, secret::assert_no_secret_leak};
use rhai::{Array, Engine, EvalAltResult, Map};
use serde::Deserialize;
use std::time::{Duration, Instant};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Window {
    command: String,
    duration: i64,
    interval: i64,
    #[serde(default = "one")]
    failures: i64,
}

fn one() -> i64 {
    1
}

impl Window {
    fn parse(options: Map) -> Result<Self, Box<EvalAltResult>> {
        let w: Self = rhai::serde::from_dynamic(&options.into())
            .map_err(|e| format!("Invalid cfg.verification: {e}"))?;
        assert_no_secret_leak(&w.command)?;
        if w.command.trim().is_empty() || w.command.contains('\0') {
            return Err("cfg.verification.command must be a nonempty SSH command".into());
        }
        if w.interval < 1 || w.duration < w.interval || w.duration > 86400 {
            return Err(
                "Require 1 <= verification.interval <= verification.duration <= 86400 seconds"
                    .into(),
            );
        }
        if w.failures < 1 || w.failures > w.rounds() {
            return Err(
                "verification.failures must be positive and fit within the number of checks".into(),
            );
        }
        Ok(w)
    }

    fn rounds(&self) -> i64 {
        1 + (self.duration - 1) / self.interval
    }

    fn run(&self, ctx: &SharedCtx, hosts: Array) -> Result<(), Box<EvalAltResult>> {
        let hosts = hosts
            .into_iter()
            .map(|h| h.into_string().map_err(|_| "Invalid verification host"))
            .collect::<Result<Vec<_>, _>>()?;
        if hosts.is_empty() {
            return Err("Verification requires at least one host".into());
        }
        let mut streaks = vec![0; hosts.len()];
        let start = Instant::now();
        let end = start + Duration::from_secs(self.duration as u64);
        // Keep the cadence anchored to the start, including the final partial
        // interval. Never grant a slow host a fresh window of its own.
        for round in 0..self.rounds() {
            let next = end.min(start + Duration::from_secs(((round + 1) * self.interval) as u64));
            for (host, streak) in hosts.iter().zip(&mut streaks) {
                ctx.check_interrupt()?;
                let budget = next.saturating_duration_since(Instant::now());
                if !ctx.is_dry_run() && budget.is_zero() {
                    return Err(
                        format!("Verification deadline exceeded before checking {host}").into(),
                    );
                }
                let result = effect(
                    ctx,
                    "ssh",
                    Some(host),
                    "verification",
                    &self.command,
                    |ctx| {
                        to_result(
                            host,
                            ctx.runner.run_ssh_bounded(host, &self.command, budget),
                        )
                    },
                )?;
                if result.exit_code < 0
                    || result.exit_code == 255
                    || (!ctx.is_dry_run() && Instant::now() > next)
                {
                    return Err(format!(
                        "Verification could not complete on {host} (SSH or deadline failure)"
                    )
                    .into());
                }
                if result.exit_code == 0 {
                    *streak = 0;
                } else {
                    *streak += 1;
                    let message = ctx.redacted(&format!(
                        "Verification failed on {host} ({streak}/{} consecutive checks)",
                        self.failures
                    ));
                    if *streak >= self.failures {
                        return Err(message.into());
                    }
                    eprintln!("[warn] {message}");
                }
            }
            if ctx.is_dry_run() {
                // One entry per host even for a long window.
                return Ok(());
            }
            while Instant::now() < next {
                ctx.check_interrupt()?;
                std::thread::sleep(
                    next.saturating_duration_since(Instant::now())
                        .min(Duration::from_millis(50)),
                );
            }
        }
        ctx.check_interrupt()
    }
}

pub fn register(engine: &mut Engine, ctx: SharedCtx) {
    engine.register_fn("validate_verification", |options: Map| {
        Window::parse(options).map(|_| ())
    });
    engine.register_fn("verify_rollout", move |hosts: Array, options: Map| {
        Window::parse(options)?.run(&ctx, hosts)
    });
}
