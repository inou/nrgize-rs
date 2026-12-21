// deploy.rhai — Fleet-atomic, zero-downtime deployment orchestration.
//
// Validate and lock every host before building, pushing or pulling.
// One transaction covers the migration, proxy switches and batch gates.
// A failure unwinds the switches before any migration compensation runs.
// Interrupted or uncertain switches leave a journal for reconciliation.
//
// After the transaction succeeds, publish history, config and targets in
// one state update. Retire old containers and promote each candidate before
// clearing that host's journal. Pruning and notifications are best effort.
//
// Usage:
//   import "std/deploy" as deploy;
//   deploy::deploy(["web1", "web2"], "ghcr.io/org/app:v42", "app", #{});
//
// IMPORTANT: imports are PER-FILE in Rhai (NOT inherited from the caller), so
// this module imports every stdlib module it touches directly. The runtime
// choice is shared across these fresh module instances via the ephemeral,
// per-run session store (see lib/runtime.rhai), not module globals — it is
// NOT the durable StateStore, so it never leaks into a later run.

import "std/notify" as notify;
import "std/docker" as docker;
import "std/caddy" as proxy;
import "std/deploy_config" as deploy_config;
import "std/retention" as retention;
import "std/migration" as migration;
import "std/accessories" as accessories;
import "std/healthcheck" as health;
import "std/runtime" as rt;

// state_set / state_get / has_state / transaction / on_rollback are GLOBAL
// builtins (no import).

// ---------------------------------------------------------------------------
// Full fleet-atomic deploy
// ---------------------------------------------------------------------------

// deploy(hosts, image, service, cfg) — fleet-atomic zero-downtime deploy.
//
//   cfg: #{
//     container_port: 3000,        // port the app listens on inside the container
//     envs: #{}, volumes: #{},     // container env / volume mounts
//     health_path: "/up",          // HTTP health path (relative to container_port)
//     health_attempts: 30, health_interval: 2,
//     health_consecutive: 1,       // consecutive passing checks required
//     health_timeout: 30,          // per-request HTTP timeout in seconds
//     build_context: ".", dockerfile: "Dockerfile", build_args: #{},
//     skip_build: false, skip_push: false,
//     network: "",
//     publish_all_interfaces: false, // the new container's auto-picked host port is published on
//                                  // LOOPBACK ONLY (`-p 127.0.0.1:<port>:<container_port>`) by
//                                  // default — see deploy_one_host. Set true to publish it on
//                                  // every interface (0.0.0.0) instead, which also exposes the
//                                  // app to anyone who can reach the host, bypassing the proxy.
//     domain: "",                  // a non-empty domain adds a Caddy host match -> automatic HTTPS
//     pre_deploy: "",              // in-container release command (e.g. "bin/rails db:migrate"), run
//                                  // ONCE from a throwaway container on the NEW image on hosts[0].
//     pre_deploy_version: "",      // optional command that prints the DB schema version (e.g.
//                                  // "bin/rails db:version"); run on hosts[0] in the new image
//                                  // right before and right after pre_deploy. The version is the
//                                  // last word of the last output line ([A-Za-z0-9._:+-], 1-128
//                                  // chars). Unchanged => nothing to undo. `{before}` in
//                                  // pre_deploy_undo becomes the version read before. Needs
//                                  // pre_deploy.
//     pre_deploy_undo: "",         // optional compensation for pre_deploy (e.g. "bin/rails db:rollback"):
//                                  // run ONCE, same container/envs/network as pre_deploy, only if
//                                  // pre_deploy SUCCEEDED and a LATER step fails — after the fleet's
//                                  // own compensations, and only if EVERY host was put back on its
//                                  // old containers (otherwise it is skipped with a warning).
//                                  // Never in rollback(). Requires pre_deploy. A failing undo is reported
//                                  // loudly but never masks the original error.
//     pre_deploy_cmd: "", post_deploy_cmd: "",  // TRUSTED-INPUT-ONLY raw shell:
//                                  // run verbatim via ssh_exec, with NO
//                                  // sh_quote()/escaping applied — unlike every OTHER cfg
//                                  // field, which the stdlib quotes for you. Never build these
//                                  // strings from untrusted input (see docs/safety.md,
//                                  // "Escape hatches: trusted-input-only raw shell").
//     // keep_images: unset,       // tagged-image retention, opt-in:
//                                  // N >= 0 prunes image_repo's OTHER tags on each host beyond
//                                  // the N most recent, always protecting the current and
//                                  // (if any) previous version. Omit entirely to disable.
//     skip_lock: false,            // opt OUT of the cross-machine deploy lock — the lock is on by default.
//   }
//
// Throws if any host fails; attempts best-effort fleet compensation before re-raising.
fn deploy(hosts, image, service, cfg) {
    try {
        if cfg.contains("runtimes") {
            with_host_runtimes(cfg.runtimes, || deploy_inner(hosts, image, service, cfg, false, ()));
        } else {
            deploy_inner(hosts, image, service, cfg, false, ());
        }
    } catch (e) {
        notify::deployment(cfg, "deploy", "failed", service, image, hosts);
        throw e;
    }
    notify::deployment(cfg, "deploy", "succeeded", service, state_get(service + ".image"), hosts);
}

private fn deploy_inner(hosts, image, service, cfg, is_rollback, checkpoint) {
    // REFUSE to run nested inside an already-active transaction(). deploy() wraps its own transaction() around the rolling loop,
    // then runs POST-COMMIT cleanup (rename/stop/remove the old container) right after that
    // transaction returns Ok, treating the commit as final. But a nested transaction's
    // compensations are deliberately kept alive on the stack for an ENCLOSING transaction's
    // later unwind (see docs/safety.md, "Nesting") — so if this deploy() were called from
    // inside a caller's own transaction() (e.g. wrapping several deploy() calls for a
    // multi-service atomic release), an unrelated LATER failure in that outer transaction would
    // resurrect this deploy()'s already-superseded per-host compensations, acting on state
    // (the old container) that post-commit already removed — a real outage. Checked BEFORE any
    // build/push/pull work, matching the arch-mismatch preflight's fail-fast philosophy.
    if in_transaction() {
        throw "deploy() cannot be called from inside an active transaction() — nesting it would " +
              "let an unrelated later failure resurrect this deploy's already-committed rollback " +
              "compensations against state that no longer matches them, causing a real outage. " +
              "Call deploy() at the top level for each service instead.";
    }

    // An empty `hosts` array used to either panic (an out-of-bounds
    // `hosts[0]` below, reached whenever `cfg.pre_deploy`/arch-checking touched it first) or,
    // with neither of those in play, silently "succeed" having touched NO host at all while
    // still persisting new `.version`/`.image`/`.prev` state below — claiming a release that
    // never actually happened anywhere, and repointing the rollback chain at a version nothing
    // is running. Checked here, before any of that, matching every other precondition above.
    if hosts.is_empty() {
        throw "deploy() called with an empty hosts array for '" + service + "' — nothing would " +
              "actually be deployed, but state would still be persisted as if it had been. " +
              "Pass at least one host.";
    }

    deploy_config::validate_hosts(hosts, service);
    deploy_config::validate_options(cfg, hosts.len(), service);
    let limit = if cfg.contains("history_limit") { cfg.history_limit } else { 10 };
    let batch_size = if cfg.contains("batch_size") { cfg.batch_size } else { hosts.len() };
    let canary = if cfg.contains("canary") { cfg.canary } else { 0 };

    let version = if cfg.contains("__release_version") { cfg.__release_version } else { retention::extract_version(image) };

    let container_port = if cfg.contains("container_port") { cfg.container_port } else { 3000 };
    let prepared = deploy_config::prepare_env(if cfg.contains("envs") { cfg.envs } else { #{} });
    let envs = prepared.live;
    let volumes = if cfg.contains("volumes") { cfg.volumes } else { #{} };
    let health_path = if cfg.contains("health_path") { cfg.health_path } else { "/up" };
    let health_attempts = if cfg.contains("health_attempts") { cfg.health_attempts } else { 30 };
    let health_interval = if cfg.contains("health_interval") { cfg.health_interval } else { 2 };
    // A single 200 used to pass the gate — an app that answers /up once
    // during boot then crashes still got traffic switched to it. health_consecutive requires that
    // many CONSECUTIVE passing checks before deploy() considers the new container healthy.
    let health_consecutive = if cfg.contains("health_consecutive") { cfg.health_consecutive } else { 1 };
    // Each health-check HTTP request used to have a hardcoded 30s timeout
    // unrelated to health_interval — a hanging endpoint made `attempts: 30` (intended as roughly a
    // 1-minute budget at the default 2s interval) actually take up to 30 * 30s = 15 minutes.
    let health_timeout = if cfg.contains("health_timeout") { cfg.health_timeout } else { 30 };
    let build_context = if cfg.contains("build_context") { cfg.build_context } else { "." };
    let dockerfile = if cfg.contains("dockerfile") { cfg.dockerfile } else { "Dockerfile" };
    let build_args = if cfg.contains("build_args") { cfg.build_args } else { #{} };
    // A single target platform (e.g. "linux/amd64"), or a comma-separated list (e.g.
    // "linux/amd64,linux/arm64") for a multi-platform manifest-list build — see docker_build's
    // own doc comment in lib/docker.rhai. Empty means "build for whatever architecture this
    // machine is" (the historical default).
    let platform = if cfg.contains("platform") { cfg.platform } else { "" };
    // Build on a remote host over SSH instead of this machine (e.g. a
    // native arm64 builder, so an arm64 target needs no buildx/qemu emulation at all) — see
    // docker_build's own doc comment in lib/docker.rhai. Empty (default) is the existing local
    // build, unchanged.
    let build_host = if cfg.contains("build_host") { cfg.build_host } else { "" };
    let skip_build = if cfg.contains("skip_build") { cfg.skip_build } else { false };
    let skip_push = if cfg.contains("skip_push") { cfg.skip_push } else { false };
    let network = if cfg.contains("network") { cfg.network } else { "" };
    // The auto-picked host port of each new container is published on LOOPBACK ONLY by default
    // (see deploy_one_host for the full reasoning). Opt-in escape hatch for the rare host that
    // really does need the container reachable from off-box; forwarded to deploy_one_host below.
    let publish_all_interfaces = if cfg.contains("publish_all_interfaces") { cfg.publish_all_interfaces } else { false };
    // pre_deploy: an IN-CONTAINER release command (e.g. "bin/rails db:migrate") run ONCE from a
    // throwaway container built on the NEW image, BEFORE the roll (issue #8). pre_deploy_cmd is
    // the legacy per-host RAW host command (kept for non-migration hooks); prefer pre_deploy for
    // anything that must run against the new image's code.
    let pre_deploy = if cfg.contains("pre_deploy") { cfg.pre_deploy } else { "" };
    let pre_deploy_cmd = if cfg.contains("pre_deploy_cmd") { cfg.pre_deploy_cmd } else { "" };
    // pre_deploy_undo: the compensation for pre_deploy (see Phase 3b). Raw in-container shell,
    // TRUSTED-INPUT-ONLY like pre_deploy. Saved in effective_cfg below (only when pre_deploy ran
    // here) so `rollback(.., #{ undo_pre_deploy: true })` can find the command THIS release was
    // deployed with; a rollback() replay always strips it from its own cfg, so a release made by
    // a rollback never carries one.
    let pre_deploy_undo = if cfg.contains("pre_deploy_undo") { cfg.pre_deploy_undo } else { "" };
    // pre_deploy_version: the schema-version probe (see Phase 3b). Raw in-container shell like
    // pre_deploy, TRUSTED-INPUT-ONLY. Not part of the saved `.config`, so a rollback replay never
    // runs it as a deploy step; when the release changed the schema version the command is kept
    // in the `<service>.pre_deploy_probe` record (it may hold a revealed secret, like `.config`),
    // and only a flagged rollback (undo_pre_deploy) runs it again.
    let pre_deploy_version = if cfg.contains("pre_deploy_version") { cfg.pre_deploy_version } else { "" };
    let post_deploy_cmd = if cfg.contains("post_deploy_cmd") { cfg.post_deploy_cmd } else { "" };
    let domain = if cfg.contains("domain") { cfg.domain } else { "" };
    // `docker_cleanup`'s prune only ever removed DANGLING images —
    // `image_repo`'s own old TAGGED versions accumulated on every host forever, until the disk
    // filled. Strictly opt-in (unset means "unchanged behavior, no tagged-image pruning at all"):
    // an operator must explicitly ask for this, since it's a destructive disk-freeing operation.
    let keep_images = if cfg.contains("keep_images") { cfg.keep_images } else { -1 };
    let effective_cfg = #{
        container_port: container_port,
        envs: prepared.saved,
        volumes: volumes,
        health_path: health_path,
        health_attempts: health_attempts,
        health_interval: health_interval,
        health_consecutive: health_consecutive,
        health_timeout: health_timeout,
        network: network,
        domain: domain,
        pre_deploy: pre_deploy,
        pre_deploy_cmd: pre_deploy_cmd,
        post_deploy_cmd: post_deploy_cmd,
    };
    // Unlike skip_build/skip_push/build_context/dockerfile/build_args/
    // platform (all forced to build-nothing on rollback replay regardless, so persisting them
    // would be meaningless), keep_images is a disk-hygiene behavior toggle a caller who set it
    // once should keep getting on every replayed rollback — added ONLY when the caller actually
    // set it (never the -1 "unset" sentinel): the sentinel doubles as an explicit-negative-value
    // validation trigger above, so persisting it unconditionally would make EVERY future
    // rollback() replay hit that same "negative cfg.keep_images" throw, permanently breaking
    // rollback for any service that has ever deployed without this key set.
    if cfg.contains("history_limit") { effective_cfg.history_limit = limit; }
    if cfg.contains("keep_images") {
        effective_cfg.keep_images = keep_images;
    }
    // Same "only when the caller actually set it" treatment as keep_images just above, for the
    // same reason in reverse: a service deployed with `publish_all_interfaces: true` must keep
    // that bind on a replayed rollback (issue #6 — a rollback must boot the container the way the
    // deploy it reverts to booted it, not with defaults), while a service that never set the key
    // keeps its persisted config byte-identical to before this key existed.
    if cfg.contains("publish_all_interfaces") {
        effective_cfg.publish_all_interfaces = publish_all_interfaces;
    }
    // Each resumable batch publishes its own immutable history record.
    if cfg.contains("resume_id") {
        if is_rollback || version.to_lower() == "latest" {
            throw "Use resume_id only for forward deployments of an immutable tag or digest";
        }
        return deploy_batches(hosts, image, service, cfg, to_json(effective_cfg));
    }
    // Every controller takes host locks in the same order.
    let skip_lock = if cfg.contains("skip_lock") { cfg.skip_lock } else { false };
    let lock_hosts = hosts;
    lock_hosts.sort();
    lock_hosts.dedup();
    let lock_dir = "/tmp/nrg-deploy-lock-" + service;
    if !skip_lock {
        for lock_host in lock_hosts { acquire_deploy_lock(lock_host, lock_dir, service); }
    }

    print("==> Deploying " + service + " " + version + " to " + hosts.len() + " host(s)");
    try {
    // rollback() runs this hook itself, once, before replaying the release.
    let skip_pre_deploy_hook = if cfg.contains("__skip_pre_deploy_hook") { cfg.__skip_pre_deploy_hook } else { false };
    if !skip_pre_deploy_hook {
        call_pre_deploy_hook(service, image, hosts);
    }

    // ":latest" (or no tag at all, which Docker treats identically) is a
    // MUTABLE registry pointer. If this build turns out to be broken, rollback() may not be able
    // to safely undo it — the registry tag can already point at this SAME broken build by the
    // time a rollback runs, silently turning "rollback" into a no-op redeploy of the broken image.
    // A soft warning, not a hard refusal: ":latest" is the documented quickstart default (see
    // docs/getting-started.md), so blocking it outright would break that flow. rollback() itself
    // (below) refuses outright when it would actually act on a mutable snapshot. Case-insensitive
    // (`.to_lower()`): Docker's own tag charset allows uppercase (e.g. a tag literally named
    // "LATEST" is syntactically valid and distinct from "latest"), so a CI script or operator
    // typo using a different case must still be caught — this is the same mutable-tag risk, just
    // spelled differently.
    if version.to_lower() == "latest" {
        print(
            "  [warn] deploying a mutable \":latest\" tag for " + service + " — if this build turns " +
            "out to be broken, rollback() may not be able to safely undo it, since the registry tag " +
            "may already point at this same broken build by the time you roll back. " +
            "Prefer an immutable tag (e.g. a git SHA) for anything you might need to " +
            "roll back."
        );
    }

    // -------------------------------------------------------------------
    // Phase 1-2: Build & push (OUTSIDE the transaction — no rollback).
    // -------------------------------------------------------------------
    if !skip_build {
        // Catch a build-machine-vs-deploy-target ARCHITECTURE mismatch here, before spending
        // time on build/push/pull, instead of at container start on the host (an opaque
        // exec-format error, AFTER build/push/pull have all already appeared to succeed). Only
        // when the caller hasn't already told us which platform to target — an explicit
        // `platform` is an intentional cross-arch build, not a mismatch to warn about.
        if platform == "" {
            check_arch_mismatch(build_host, hosts[0]);
        }
        print("\n--- Build ---");
        docker::docker_build(image, #{
            context: build_context,
            dockerfile: dockerfile,
            build_args: build_args,
            platform: platform,
            build_host: build_host,
        });
    }
    // A comma-separated `platform` is a multi-platform manifest-list
    // build — docker_build already pushed it directly via `buildx build --push`, so there is
    // nothing local left for a separate `docker push` to do (buildx --push never loads a local
    // image for that tag, so a plain push here would either fail outright or silently push a
    // stale single-arch image left over from an earlier build under the same tag).
    let is_multi_platform_build = platform.contains(",");
    if !skip_push && !is_multi_platform_build {
        print("\n--- Push ---");
        // When cfg.build_host is set, the image was built THERE and only
        // exists there — pushing from this machine instead would either push nothing (image not
        // found) or a stale image left over from an earlier LOCAL build under the same tag.
        docker::docker_push(build_host, image);
    } else if !skip_push && is_multi_platform_build {
        if skip_build {
            // `docker_build` never ran this call (skip_build), so buildx never
            // pushed anything — don't claim it did.
            print("\n--- Push --- (skipped: cfg.skip_build is set, so there is no build here " +
                  "that could have pushed the manifest list — nothing to push)");
        } else {
            print("\n--- Push --- (skipped: buildx already pushed the manifest list during build)");
        }
    }

    // -------------------------------------------------------------------
    // Phase 3: Pull on ALL hosts (OUTSIDE the transaction). Fan-out is OK
    // here: a pull failure aborts before we touch any running container.
    // -------------------------------------------------------------------
    print("\n--- Pull ---");
    if cfg.contains("pin_digest") && cfg.pin_digest && !image.contains("@") {
        let pull = docker::docker_pull(hosts[0], image);
        image = if is_dry_run() { retention::extract_repo(image) + "@sha256:<pending>" }
                else { pinned_image(image, pull.stdout) };
    }
    docker::docker_pull_all(hosts, image);

    // -------------------------------------------------------------------
    // Phase 3b: Pre-deploy / release command (e.g. DB migrations) — run ONCE,
    // from a THROWAWAY container built on the NEW image (issue #8). It runs
    // against the NEW code (not an exec into the still-running OLD container),
    // exactly once for the fleet, and a FAILURE THROWS (no `|| true` swallow)
    // so a bad migration aborts the deploy before any traffic switches.
    // -------------------------------------------------------------------
    // Phases 3b, 4 and 6 run inside ONE transaction (the fleet transaction below) so that
    // `cfg.pre_deploy_undo`, registered right after pre_deploy succeeds, is the FIRST
    // compensation on the stack and therefore the LAST one the LIFO unwind runs — after the
    // fleet's containers and proxy are restored. Being a transaction compensation (not a
    // script-level catch) it also runs on Ctrl-C/SIGTERM. pre_deploy and the proxy boot register
    // no compensations of their own, so without pre_deploy_undo nothing changes.
    //
    // Read the predecessor without changing rollback history. It is committed
    // atomically with the successful release after all traffic switches.
    let prev_image = if has_state(service + ".image") { state_get(service + ".image") } else { "" };

    // Collect the per-host new-container names so the POST-COMMIT pass can finish
    // the swap (rename new->canonical, remove old) once the whole fleet is up.
    let former = recorded_runtimes(service, hosts);
    let rolled = [];
    let metrics = #{};
    let width = if cfg.contains("parallelism") { cfg.parallelism } else { 1 };
    let undo_host = hosts[0];
    let unrestored_hosts = hosts;
    // "none" | "running" | "ok" | "failed": how pre_deploy went, as seen by the undo
    // compensation. Deliberately SHARED (assigned inside the transaction closure, read inside the
    // on_rollback closure — Rhai promotes a variable used by more than one closure to a shared
    // cell), unlike the captured-by-value copies.
    let pre_status = "none";
    // The undo command actually used: pre_deploy_undo with {before} replaced once the version
    // before pre_deploy is known (shared, like pre_status). ver_before/ver_after are the probe
    // tokens ("" until read, or without pre_deploy_version).
    let eff_undo = pre_deploy_undo;
    let ver_before = "";
    let ver_after = "";

    // Reset the per-host "not restored" flags so a flag left by an earlier deploy in this run can
    // neither suppress nor allow this deploy's undo.
    if pre_deploy_undo != "" {
        for h0 in hosts { session_set(unrestored_flag(service, h0), "0"); }
    }

    transaction(|| {
        if pre_deploy != "" {
            // Registered BEFORE pre_deploy runs (so an interrupt mid-migration still reaches it),
            // hence FIRST on the stack and LAST in the LIFO unwind. It decides by pre_status:
            // "ok" runs the undo, "failed" does nothing (a failed step is not compensated),
            // "running" means an interrupt landed while the migration was in flight — we cannot
            // know whether it applied, so warn instead of guessing. Never throws.
            if pre_deploy_undo != "" {
                on_rollback(|| {
                    if pre_status == "running" {
                        print("\n  [WARN] pre_deploy was interrupted on " + undo_host + " while it was running. " +
                              "It may or may not have been applied, so pre_deploy_undo was NOT run. " +
                              "If the migration did apply, undo it by hand: " + eff_undo);
                        return;
                    }
                    if pre_status == "probing-after" {
                        print("\n  [WARN] pre_deploy ran on " + undo_host + ", but the schema version after it could not " +
                              "be read, so pre_deploy_undo was NOT run. The version before pre_deploy was " + ver_before +
                              ". If the migration changed anything, undo it by hand: " + eff_undo);
                        return;
                    }
                    // Only a migration that is KNOWN to have succeeded is undone: "none" (the
                    // interrupt landed before pre_deploy started) and "failed" do nothing.
                    if pre_status != "ok" { return; }
                    // This compensation runs LAST, after every host's own. Run the undo only if
                    // every host really went back to its old containers: a host whose restore or
                    // cleanup failed may still be serving the NEW code, which needs the new schema.
                    let stuck = [];
                    for uh in unrestored_hosts {
                        let k = unrestored_flag(service, uh);
                        if has_session(k) && session_get(k) == "1" { stuck.push(uh); }
                    }
                    if !stuck.is_empty() {
                        print("\n  [WARN] pre_deploy_undo was NOT run: " + join(stuck, ", ") + " could not be put " +
                              "back on the old containers, so the new containers may still be serving there and " +
                              "need the new schema. The migration was left in place. Once those hosts are sorted " +
                              "out, undo it by hand with: " + eff_undo);
                        return;
                    }
                    print("\n--- Undo pre-deploy on " + undo_host + " ---");
                    print("    " + eff_undo);
                    let ur_ok = false;
                    let ur_err = "";
                    try {
                        let ur = docker::docker_run_once(undo_host, image, eff_undo, #{
                            envs: envs,
                            network: network,
                        });
                        ur_ok = ur.ok;
                        ur_err = ur.stderr;
                    } catch (err) {
                        ur_err = "" + err;
                    }
                    if !ur_ok {
                        print("  [ERROR] the pre_deploy_undo command FAILED on " + undo_host + ": " + eff_undo);
                        print("    " + ur_err);
                        print("    The database may STILL HAVE THE NEW SCHEMA. Check it and undo the migration by hand.");
                    }
                });
            }
            // Schema version BEFORE pre_deploy. A failure here fails the deploy before anything ran.
            if pre_deploy_version != "" {
                print("\n--- Schema version before pre_deploy on " + undo_host + " ---");
                print("    " + pre_deploy_version);
                ver_before = migration::probe_schema_version(undo_host, image, pre_deploy_version, envs, network);
                if !is_dry_run() {
                    eff_undo = pre_deploy_undo;
                    eff_undo.replace("{before}", ver_before);
                    print("    version: " + ver_before);
                }
            }
            print("\n--- Pre-deploy (new-image release task) on " + undo_host + " ---");
            print("    " + pre_deploy);
            // Dry run: say what WOULD run if a later step failed. A plain print, not a
            // planned effect — nothing fails in a dry run, so the undo never executes.
            if pre_deploy_undo != "" && is_dry_run() {
                print("    if a later step fails, this will run on " + undo_host + " to undo it: " + pre_deploy_undo);
            }
            pre_status = "running";
            let rr = docker::docker_run_once(undo_host, image, pre_deploy, #{
                envs: envs,
                network: network,
            });
            if !rr.ok {
                pre_status = "failed";
                throw "Pre-deploy release command failed on " + undo_host + ":\n" + rr.stderr;
            }
            pre_status = "ok";
            // Schema version AFTER pre_deploy: unchanged means the migration did nothing, so there
            // is nothing to undo. A failure here leaves "probing-after" (warning, no undo).
            if pre_deploy_version != "" {
                pre_status = "probing-after";
                print("\n--- Schema version after pre_deploy on " + undo_host + " ---");
                print("    " + pre_deploy_version);
                ver_after = migration::probe_schema_version(undo_host, image, pre_deploy_version, envs, network);
                pre_status = "ok";
                if !is_dry_run() {
                    if ver_after == ver_before {
                        print("    version unchanged (" + ver_before + "): nothing to undo");
                        pre_status = "unchanged";
                    } else {
                        print("    version " + ver_before + " -> " + ver_after);
                    }
                }
            }
        }

        print("\n--- Proxy ---");
        for host in hosts {
            proxy::proxy_boot(host, cfg);
        }

        print("\n--- Deploy (fleet-atomic) ---");
        let options = #{
            former: former,
            version: version,
            container_port: container_port,
            envs: envs,
            volumes: volumes,
            health_path: health_path,
            health_attempts: health_attempts,
            health_interval: health_interval,
            health_consecutive: health_consecutive,
            health_timeout: health_timeout,
            network: network,
            publish_all_interfaces: publish_all_interfaces,
            pre_deploy_cmd: pre_deploy_cmd,
            domain: domain,
        };
        let size = if canary > 0 { canary } else { batch_size };
        while rolled.len() < hosts.len() {
            let batch = hosts.extract(rolled.len(), size);
            let start = 0;
            while start < batch.len() {
                let wave = batch.extract(start, width);
                for h in wave { print("\n  [" + h + "]"); }
                if wave.len() == 1 || is_dry_run() {
                    for h in wave { rolled.push(deploy_one_host(h, image, service, options)); }
                } else {
                    let results = rollout_wave(wave, image, service, options,
                        |h, img, svc, opts| deploy_one_host(h, img, svc, opts));
                    for row in results { rolled.push(row); }
                }
                start += wave.len();
            }
            let readings = batch_gate(batch, cfg, rolled.len() < hosts.len());
            for h in readings.keys() { metrics[h] = readings[h]; }
            size = batch_size;
        }
        // Every old backend and its compensation is still available here.
        if cfg.contains("verification") {
            print("Verifying all hosts for " + cfg.verification.duration + "s before committing...");
            verify_rollout(hosts, cfg.verification);
        }
    });

    // -------------------------------------------------------------------
    // The switches succeeded. Publish the release before retiring old containers.
    // The undo saved with this release (empty = none). Without pre_deploy_version it is the
    // plain pre_deploy_undo. With it, only a release whose pre_deploy CHANGED the schema version
    // saves one, with {before} already substituted, plus a probe record in its own state key
    // (`<service>.pre_deploy_probe`; deliberately NOT inside `.config`, whose strings are all
    // registered as secrets on the rollback path — a short version token would blank unrelated output).
    let undo_to_save = "";
    let probe_record = ();
    let probe_kept = false;
    if pre_deploy != "" && pre_deploy_undo != "" {
        if pre_deploy_version == "" {
            undo_to_save = pre_deploy_undo;
        } else if pre_status == "ok" {
            // This call's own before/after. If the SAME image was already deployed (a canary) and
            // the database is exactly where that call left it (its `after` is our `before`), chain:
            // keep the ORIGINAL before, so the saved undo goes back to the version before the whole
            // release, not just before this call. (The deploy-time undo above still uses this
            // call's own before: the canary needs to go back to where IT started.) If the database
            // moved in between, do not chain.
            let rec_before = ver_before;
            let rec_undo = eff_undo;
            if prev_image == image && ver_before != "" && has_state(service + ".pre_deploy_probe") {
                let old_rec = from_json(state_get(service + ".pre_deploy_probe"));
                if old_rec.image == image && old_rec.after == ver_before {
                    rec_before = old_rec.before;
                    rec_undo = pre_deploy_undo;
                    rec_undo.replace("{before}", rec_before);
                }
            }
            undo_to_save = rec_undo;
            probe_record = #{ image: image, undo: rec_undo, cmd: pre_deploy_version, before: rec_before, after: ver_after };
        } else if pre_status == "unchanged" && prev_image == image && has_state(service + ".config") && has_state(service + ".pre_deploy_probe") {
            // The SAME image deployed again (a canary, then the rest; a re-run) whose pre_deploy
            // changed nothing this time: keep the undo the first call saved, or this call would
            // overwrite it with none and break a flagged rollback of the release.
            let prev_cfg = from_json(state_get(service + ".config"));
            let prev_rec = from_json(state_get(service + ".pre_deploy_probe"));
            if prev_cfg.contains("pre_deploy_undo") && prev_rec.image == image && prev_rec.undo == prev_cfg.pre_deploy_undo {
                undo_to_save = prev_cfg.pre_deploy_undo;
                probe_kept = true;
            }
        }
    }
    let save_undo = undo_to_save != "";
    if save_undo {
        effective_cfg.pre_deploy_undo = undo_to_save;
    }
    let release = #{};
    if prev_image != "" && prev_image != image {
        release[service + ".prev"] = prev_image;
        if has_state(service + ".config") { release[service + ".prev_config"] = state_get(service + ".config"); }
    }
    release[service + ".runtime.cmd"] = rt::container_cmd();
    release[service + ".runtime.name"] = rt::runtime_name();
    release[service + ".config"] = to_json(effective_cfg);
    if probe_record != () { release[service + ".pre_deploy_probe"] = to_json(probe_record); }
    // A probe record that this deploy neither writes nor carries is stale (it describes an older
    // release): remove it in the same atomic write.
    let stale_keys = [];
    if probe_record == () && !probe_kept && has_state(service + ".pre_deploy_probe") {
        stale_keys.push(service + ".pre_deploy_probe");
    }
    // Every host the CURRENT release (image) is deployed to, across deploy calls, so an undoing
    // rollback can refuse a partial host list. A repeat deploy of the SAME image (a canary host
    // first, then the rest) adds to the list; a new image starts it afresh. Tracked on every
    // deploy, not only ones with a pre_deploy_undo, so a canary deployed without one still counts.
    let release_hosts = [];
    if prev_image == image && has_state(service + ".release_hosts") {
        release_hosts = from_json(state_get(service + ".release_hosts"));
    }
    for rh in hosts {
        if !release_hosts.contains(rh) { release_hosts.push(rh); }
    }
    release[service + ".release_hosts"] = to_json(release_hosts);
    // A deploy of an image whose migration an earlier rollback undid re-runs its pre_deploy:
    // drop that image from the "undone" list.
    if has_state(service + ".undone_images") {
        let before = from_json(state_get(service + ".undone_images"));
        let after = [];
        for u in before { if u != image { after.push(u); } }
        if after.len() != before.len() { release[service + ".undone_images"] = to_json(after); }
    }
    release[service + ".version"] = version;
    release[service + ".image"] = image;
    release[service + ".deployed_at"] = timestamp();
    // Re-persist the runtime THIS deploy
    // actually resolved to (via the ephemeral session store, see lib/runtime.rhai) on every
    // successful deploy — not just when the script happens to call set_runtime() explicitly.
    // Without this, editing a script to remove a `set_runtime("podman")` call correctly makes
    // the NEXT deploy use docker (as it should), but the durable mirror `nrg status`/`nrg logs`/
    // `nrg app exec` read would keep saying "podman" forever, since nothing else ever
    // overwrites it — silently misleading those commands about a runtime this service hasn't
    // used since. Writing it here keeps the durable copy honest: it always reflects the last
    // ACTUAL deploy's runtime, not just the last explicit `set_runtime()` call.
    release["nrg.runtime.cmd"] = rt::container_cmd();
    release["nrg.runtime.name"] = rt::runtime_name();

    let runtimes = #{};
    let targets = #{};
    for entry in rolled {
        runtimes[entry.host] = host_runtime(entry.host);
        targets[entry.host] = "localhost:" + entry.new_port;
        release[service + ".port." + entry.host] = "" + entry.new_port;
        release[service + ".target." + entry.host] = "localhost:" + entry.new_port;
    }
    let migration_record = if probe_kept { state_get(service + ".pre_deploy_probe") }
        else if probe_record != () { to_json(probe_record) } else { () };
    release[service + ".history"] = release_snapshot(service, to_json(#{
        id: 0, version: version, image: image, deployed_at: release[service + ".deployed_at"],
        runtimes: runtimes, targets: targets, metrics: metrics, resume_id: checkpoint, rollback: is_rollback, parallelism: width,
        hosts: hosts, runtime: rt::container_cmd(), config: release[service + ".config"], migration: migration_record,
    }), limit);
    if stale_keys.is_empty() { state_update(release); } else { state_update(release, stale_keys); }

    print("\n--- Post-commit cleanup ---");
    let canonical = service + "-web";
    let old_name = service + "-web-old";
    let image_repo = retention::extract_repo(image);

    for entry in rolled {
        let host = entry.host;
        let new_name = entry.new_name;
        // The old canonical container is still running; retire it, promote the new.
        let r1 = docker::docker_rename(host, canonical, old_name);
        if !r1.ok { print("[warn] active route saved; rename requires reconciliation: " + r1.stderr); continue; }
        let r2 = docker::docker_promote(host, new_name, canonical);
        if !r2.ok { print("[warn] active route saved; promotion requires reconciliation: " + r2.stderr); continue; }
        let r3 = docker::docker_stop(host, old_name);
        let r4 = docker::docker_remove(host, old_name);
        let failed = [];
        if !r3.ok { failed.push("stop " + old_name + ": " + r3.stderr); }
        if !r4.ok { failed.push("remove " + old_name + ": " + r4.stderr); }

        if !failed.is_empty() {
            print(
                "  [warn] post-commit cleanup on " + host + " may not have completed — an SSH " +
                "command failed to reach the host (e.g. a dropped connection), so the OLD and " +
                "NEW containers there may BOTH still be running under their pre-swap names " +
                "(wasted capacity, possibly stale code still being served). This host's " +
                "active port/target were saved; the transition journal remains pending. " +
                "Failed step(s):\n    " +
                join(failed, "\n    ") + "\n  Verify " + host + " manually before the next deploy."
            );
            continue;
        }
        if entry.changed_runtime {
            print("[warn] Runtime changed on " + host + ". Inspect the previous runtime and reconcile before deploying again.");
            continue;
        }
        state_del(service + ".transition." + host);
        // Preserve the host's predecessor even after a same-image redeploy.
        if keep_images >= 0 {
            let previous = release_previous(service, host);
            let protect_tags = retention::protected_tags(image, version, previous);
            let pr = docker::docker_prune_old_images(host, image_repo, keep_images, protect_tags);
            if !pr.ok {
                print(
                    "  [warn] could not list " + image_repo + " images on " + host + " to prune " +
                    "old tagged versions — skipped rather than " +
                    "act on incomplete data: " + pr.stderr
                );
            } else if !pr.removed.is_empty() {
                print("  pruned old tagged image(s) on " + host + ": " + join(pr.removed, ", "));
            }
        }
    }

    // Post-deploy hook (best-effort, after the fleet is committed).
    if post_deploy_cmd != "" {
        run_post_deploy_hook(hosts, post_deploy_cmd);
    }

    // -------------------------------------------------------------------
    print("\n==> Deploy complete: " + service + " " + version);
    } catch (err) {
        if !skip_lock { for lock_host in lock_hosts { release_deploy_lock(lock_host, lock_dir, service); } }
        throw err;
    }
    if !skip_lock { for lock_host in lock_hosts { release_deploy_lock(lock_host, lock_dir, service); } }

    // An optional, orchestration-file-defined `hook_post_deploy(service, image,
    // hosts)` — called AFTER the lock is released, so a slow notification never extends how long
    // this deploy holds the cross-machine lock. Best-effort by the same
    // convention run_post_deploy_hook already established above: the fleet has already committed,
    // so a hook that throws can't roll anything back — it's reported loudly, not swallowed
    // silently, but it never turns an already-successful deploy into a reported failure.
    call_post_deploy_hook(service, image, hosts);
}

// deploy(hosts, image, service) — 3-arg overload (defaults).
fn deploy(hosts, image, service) {
    deploy(hosts, image, service, #{})
}

// run_post_deploy_hook(hosts, cmd) -> Array — run `cmd` on every host via ssh_exec,
// best-effort. Returns the list of "<host>: <stderr>" strings for hosts where it failed (empty
// if all hosts succeeded) — so a caller (or a test) can inspect exactly what failed without
// having to scrape the printed warning.
//
// This used to discard ssh_exec's result entirely — a hook that failed
// on some (or all) hosts still reported the whole deploy as a full success, with no visible
// signal anything went wrong. Called AFTER the fleet has already committed (the whole point of
// "best-effort"), so a failure here can't roll anything back — but it must at least be reported
// loudly instead of silently swallowed. Pulled out of deploy() into its own function so it's
// directly unit-testable without needing a full live deploy to reach it. Not marked `private`
// (unlike deploy_one_host) — unlike that function, calling this standalone has no correctness
// hazard (it doesn't bypass any transaction/guard), so there's no reason to hide it.
// `cmd` is a TRUSTED-INPUT-ONLY raw-shell escape hatch: run verbatim
// via ssh_exec on every host, with NO sh_quote()/escaping applied.
fn run_post_deploy_hook(hosts, cmd) {
    let failed = [];
    for host in hosts {
        print("    post-deploy on " + host + ": " + cmd);
        let r = ssh_exec(host, cmd);
        if !r.ok {
            failed.push(host + ": " + r.stderr);
        }
    }
    if !failed.is_empty() {
        print(
            "  [warn] post-deploy hook failed on: " + join(failed, "; ") + " — " +
            "the fleet traffic switch already committed and is NOT affected, " +
            "but this hook did not run successfully everywhere; verify manually."
        );
    }
    failed
}

// ---------------------------------------------------------------------------
// Lifecycle hooks — OPTIONAL Rhai functions the orchestration file may
// (but need not) define. Unlike cfg.pre_deploy (an in-container release command STRING run
// against the new image) and cfg.pre_deploy_cmd/post_deploy_cmd (TRUSTED-INPUT-ONLY raw host
// shell), these are full Rhai FUNCTIONS the calling script defines by
// NAME, called back via Rhai's `is_def_fn`/`Fn(name).call(...)` — deliberately named
// `hook_*` (not `pre_deploy`/`post_deploy`) to avoid any confusion with those existing,
// unrelated cfg keys.
//
//   fn hook_pre_deploy(service, image, hosts) { ... }     // may THROW to block the deploy
//   fn hook_post_deploy(service, image, hosts) { ... }     // best-effort; a throw is only warned
//   fn hook_post_rollback(service, image, hosts) { ... }   // best-effort; a throw is only warned
//
// `is_def_fn(name, arity)` + `Fn(name).call(...)` see every function defined at the TOP LEVEL of
// the running script (the orchestration file), even when called from deep inside an imported
// module like this one — verified empirically before implementing this feature, since Rhai's
// function resolution is global-per-AST-execution, not lexically scoped to the importing file.
// A hook is looked up by exact name AND arity (3 positional args here) — an orchestration file
// that defines `fn hook_post_deploy(service)` (wrong arity) is treated the same as not having
// defined the hook at all, rather than erroring on a mismatched call.
//
// `Fn(name).call(...)` resolves a MODULE-internal function of the same name+arity in
// PREFERENCE to the calling script's top-level one (verified empirically) — so `hook_pre_deploy`,
// `hook_post_deploy`, and `hook_post_rollback` are effectively RESERVED 3-arg names across this
// entire module and everything it imports (`docker`, `proxy` (caddy.rhai), `healthcheck`, `runtime`).
// None currently exists; never add an internal 3-arg function under any of these three names —
// doing so would make `is_def_fn` report every caller as "having defined" that hook (even one
// that defined nothing), silently invoking the wrong function.
// Session-store key of the "this host was NOT cleanly restored during an unwind" flag (see
// deploy_one_host and the pre_deploy_undo compensation in deploy()).
private fn call_pre_deploy_hook(service, image, hosts) {
    if is_def_fn("hook_pre_deploy", 3) {
        Fn("hook_pre_deploy").call(service, image, hosts);
    }
}

private fn call_post_deploy_hook(service, image, hosts) {
    if is_def_fn("hook_post_deploy", 3) {
        try {
            Fn("hook_post_deploy").call(service, image, hosts);
        } catch (err) {
            print(
                "  [warn] hook_post_deploy threw: " + err + " — the deploy already succeeded " +
                "and is unaffected."
            );
        }
    }
}

private fn call_post_rollback_hook(service, image, hosts) {
    if is_def_fn("hook_post_rollback", 3) {
        try {
            Fn("hook_post_rollback").call(service, image, hosts);
        } catch (err) {
            print(
                "  [warn] hook_post_rollback threw: " + err + " — the rollback already " +
                "succeeded and is unaffected."
            );
        }
    }
}

// ---------------------------------------------------------------------------
// Rollback
// ---------------------------------------------------------------------------

// Replay the selected snapshot with caller overrides. Hold the fleet locks
// through the nested deploy and any requested migration undo. The same
// state_update as a forward deploy advances history only after success.
fn rollback(hosts, service, cfg) {
    try {
        let runtimes = recorded_runtimes(service, hosts);
        with_host_runtimes(runtimes, || rollback_inner(hosts, service, cfg));
    } catch (e) {
        notify::deployment(cfg, "rollback", "failed", service, "", hosts);
        throw e;
    }
    notify::deployment(cfg, "rollback", "succeeded", service, state_get(service + ".image"), hosts);
}

private fn rollback_inner(hosts, service, cfg) {
    if in_transaction() {
        throw "rollback() cannot be called from inside an active transaction() — nesting it " +
              "would let an unrelated later failure resurrect this rollback's already-committed " +
              "rollback compensations against state that no longer matches them, causing a real " +
              "outage. Call rollback() at the top level for each service " +
              "instead.";
    }

    if hosts.is_empty() {
        throw "rollback() called with an empty hosts array for '" + service + "' — nothing " +
              "would actually be rolled back. Pass at least one host.";
    }

    if cfg.contains("keep_images") && cfg.keep_images < 0 {
        throw "rollback() called with a negative cfg.keep_images (" + cfg.keep_images + ") for '" +
              service + "' — must be >= 0 (0 keeps only the current and, if any, previous " +
              "version; omit the key entirely to disable tagged-image pruning).";
    }

    // Opt-in: also undo the CURRENT release's pre_deploy once the containers are back on the
    // previous image (validated below, once the target image is known). The caller's own
    // cfg.pre_deploy_undo is never used.
    let undo_requested = cfg.contains("undo_pre_deploy") && cfg.undo_pre_deploy;
    let undo_cmd = "";
    let undo_image = "";
    let undo_envs = #{};
    let undo_network = "";
    // Set when the release being rolled back saved a schema-version probe (see deploy()): the
    // probe command and the version the database must still be at.
    let undo_probe_cmd = "";
    let undo_after = "";

    deploy_config::validate_hosts(hosts, service);
    let image = if cfg.contains("image") { cfg.image } else { "" };
    let selected = #{};
    if image == "" {
        selected = release_target(service, hosts, if cfg.contains("to") { cfg.to } else { "" });
    }
    if image == "" {
        if selected.contains("image") || (!has_state(service + ".history") && has_state(service + ".prev")) {
            image = if selected.contains("image") { selected.image } else { state_get(service + ".prev") };
            // A snapshotted ".prev" that's itself a MUTABLE tag can't be
            // safely rolled back to — the registry may have already moved that tag on to the very
            // broken build we're trying to escape, so "rolling back" to it would silently redeploy
            // the SAME broken image instead of a working one. An explicit cfg.image override (the
            // `if image == ""` branch above) is a deliberate caller choice and is NOT second-guessed
            // here — only the automatic, caller-invisible ".prev" snapshot is refused.
            // Case-insensitive: Docker's tag charset allows uppercase, so "LATEST"/"Latest" are
            // syntactically distinct, valid tags carrying the exact same mutable-pointer risk.
            if retention::extract_version(image).to_lower() == "latest" {
                throw "Refusing to roll back " + service + " to \"" + image + "\": \":latest\" is a " +
                      "mutable tag, so the registry may already have been overwritten by the very " +
                      "broken build you're trying to escape — a \"rollback\" to it could silently " +
                      "redeploy the SAME broken image instead of a working one. " +
                      "Specify an immutable image explicitly instead, e.g. " +
                      "rollback(hosts, \"" + service + "\", #{ image: \"repo:v1.2.3\" }) or a digest " +
                      "reference (\"repo@sha256:...\").";
            }
        } else {
            let hint = "";
            if has_state(service + ".image") && retention::extract_version(state_get(service + ".image")).to_lower() == "latest" {
                hint = " (this service is on a mutable \":latest\" tag, so repeat deploys under the " +
                       "same tag never record a distinct rollback snapshot)";
            }
            throw "No rollback image found for " + service + hint + ". Specify one explicitly (cfg.image).";
        }
    }

    // A release whose migration a previous `undo_pre_deploy` reverted must not be rolled forward
    // to: its code would run on a schema missing its migration. Keyed by image; a successful
    // deploy() of that image clears it (its pre_deploy re-applies the migration).
    let undone_images = if has_state(service + ".undone_images") { from_json(state_get(service + ".undone_images")) } else { [] };
    for undone in undone_images {
        if undone == image {
            throw "Refusing to roll back " + service + " to " + image + ": its migration was undone by an earlier " +
                  "rollback with undo_pre_deploy, so its code would run on a database without that migration. " +
                  "Deploy this version again with deploy() so its pre_deploy runs. Nothing was changed.";
        }
    }

    // undo_pre_deploy: every refusal happens here, before the lock and before any host is touched.
    if undo_requested {
        let current_image = if has_state(service + ".image") { state_get(service + ".image") } else { "" };
        // (a) Only for the real step back: the target must be the saved previous release and not
        // the current one. Undoing release N's migration under any other code is unsafe.
        let different_config = selected.contains("config") && has_state(service + ".prev_config") &&
                               selected.config != state_get(service + ".prev_config");
        if !has_state(service + ".prev") || image != state_get(service + ".prev") || image == current_image || different_config {
            throw "undo_pre_deploy can only be used when rolling back to the saved previous release of '" + service +
                  "' (not to another image, and not to the image already running) — undoing the current release's " +
                  "migration under other code is unsafe. Nothing was changed. Drop undo_pre_deploy / --undo-pre-deploy, " +
                  "or drop the image override.";
        }
        // (b) The undo saved with the current release.
        let saved = #{};
        if has_state(service + ".config") { saved = from_json(state_get(service + ".config")); }
        if saved.contains("pre_deploy_undo") && saved.pre_deploy_undo != "" {
            undo_cmd = saved.pre_deploy_undo;
            undo_image = current_image;
            undo_envs = if saved.contains("envs") { deploy_config::prepare_env(saved.envs).live } else { #{} };
            undo_network = if saved.contains("network") { saved.network } else { "" };
            if has_state(service + ".pre_deploy_probe") {
                let rec = from_json(state_get(service + ".pre_deploy_probe"));
                if rec.image == current_image && rec.undo == undo_cmd {
                    undo_probe_cmd = rec.cmd;
                    undo_after = rec.after;
                }
            }
        } else {
            throw "rollback() was asked to undo the pre_deploy migration of '" + service + "' (undo_pre_deploy), " +
                  "but the current release has no saved pre_deploy_undo, so there is nothing to undo. " +
                  "It was deployed without pre_deploy_undo, or by an older nrg, or it was itself made by a " +
                  "rollback (a rollback never runs pre_deploy). Nothing was changed. Run the rollback without " +
                  "undo_pre_deploy to roll back the containers only.";
        }
        // (c) All hosts of the current release: a partial rollback would leave the others on the
        // new code with the old schema. `<service>.release_hosts` is saved with the same state
        // write as the undo itself.
        if has_state(service + ".release_hosts") {
            for rh in from_json(state_get(service + ".release_hosts")) {
                if !hosts.contains(rh) {
                    throw "undo_pre_deploy needs every host of the current release of '" + service + "' to be rolled " +
                          "back, but " + rh + " is not in the hosts list — it would stay on the new code with the old " +
                          "schema. Roll back all hosts (omit --host), or drop undo_pre_deploy / --undo-pre-deploy. " +
                          "Nothing was changed.";
                }
            }
        }
    }

    print("==> Rolling back " + service + " to " + image);

    // Start from the persisted effective config so the rollback replays the real deploy shape.
    let replay = #{};
    if selected.contains("config") {
        replay = from_json(selected.config);
    } else if has_state(service + ".config") {
        let config_key = if has_state(service + ".prev") && image == state_get(service + ".prev") && has_state(service + ".prev_config") { ".prev_config" } else { ".config" };
        replay = from_json(state_get(service + config_key));
    } else {
        print("  [warn] no persisted config for " + service + " — rolling back with DEFAULTS \
               (port/health/envs may be wrong). Re-deploy once to record a config.");
    }
    // Caller overrides win over the persisted config.
    for k in cfg.keys() {
        replay[k] = cfg[k];
    }
    // The image already exists in the registry/hosts; never rebuild/repush on rollback.
    replay.skip_build = true;
    replay.skip_push = true;
    // Don't re-run release tasks (migrations) on a rollback by default — rolling the SCHEMA back
    // is a separate, deliberate action. Drop pre_deploy unless the caller explicitly set it.
    if !cfg.contains("pre_deploy") {
        replay.pre_deploy = "";
    }
    // pre_deploy_undo belongs to a forward deploy's pre_deploy only. The replay never runs it
    // (the opt-in undo is run by rollback() itself, below, from the values read above), and
    // dropping it keeps "undo without pre_deploy" from tripping on a replay and keeps the
    // rollback release's own saved config free of an undo.
    if cfg.contains("pre_deploy_undo") {
        print("  [note] ignoring cfg.pre_deploy_undo: a rollback only ever runs the undo saved with the " +
              "release it rolls back, and only with undo_pre_deploy.");
    }
    replay.remove("pre_deploy_undo");
    replay.remove("pre_deploy_version");
    replay.remove("undo_pre_deploy");
    replay.remove("image");
    replay.remove("to");
    if selected.contains("version") { replay.__release_version = selected.version; }
    deploy_config::validate_options(replay, hosts.len(), service);
    if replay.contains("envs") { deploy_config::prepare_env(replay.envs); }

    // A schema refusal must precede the hook. Take the locks early when
    // the undo depends on a live schema check.
    let skip_lock = if cfg.contains("skip_lock") { cfg.skip_lock } else { false };
    let lock_hosts = hosts;
    lock_hosts.sort();
    lock_hosts.dedup();
    let lock_dir = "/tmp/nrg-deploy-lock-" + service;
    let locked_early = false;
    if undo_requested && undo_probe_cmd != "" {
        if !skip_lock {
            for lock_host in lock_hosts { acquire_deploy_lock(lock_host, lock_dir, service); }
        }
        locked_early = true;
        try {
            migration::check_schema_version_for_undo(service, hosts[0], undo_image, undo_probe_cmd, undo_after, undo_envs, undo_network);
        } catch (perr) {
            if !skip_lock { for lock_host in lock_hosts { release_deploy_lock(lock_host, lock_dir, service); } }
            throw perr;
        }
    }
    if locked_early {
        try {
            call_pre_deploy_hook(service, image, hosts);
        } catch (herr) {
            if !skip_lock { for lock_host in lock_hosts { release_deploy_lock(lock_host, lock_dir, service); } }
            throw herr;
        }
    } else {
        call_pre_deploy_hook(service, image, hosts);
    }

    if !locked_early && !skip_lock {
        for lock_host in lock_hosts { acquire_deploy_lock(lock_host, lock_dir, service); }
    }

    try {
        // The outer rollback already took the locks and ran the hook.
        replay.skip_lock = true;
        replay.__skip_pre_deploy_hook = true;
        deploy_inner(hosts, image, service, replay, true, ());
    } catch (err) {
        if !skip_lock { for lock_host in lock_hosts { release_deploy_lock(lock_host, lock_dir, service); } }
        throw err;
    }
    // The containers are now on the previous image and that is committed. Only NOW run the
    // opt-in undo (reverse order of a deploy: serve old code first, then revert the schema). It
    // runs before the lock is released and before hook_post_rollback, so the hook reports the
    // final state. Its failure never re-deploys the newer release.
    let undo_error = "";
    if undo_requested {
        undo_error = migration::run_saved_undo(hosts[0], undo_image, undo_cmd, undo_envs, undo_network);
        if undo_error == "" {
            // Remember that this release's migration is no longer applied (see the check above).
            let marked = undone_images;
            marked.push(undo_image);
            state_set(service + ".undone_images", to_json(marked));
        }
    }
    if !skip_lock { for lock_host in lock_hosts { release_deploy_lock(lock_host, lock_dir, service); } }

    // An optional, orchestration-file-defined `hook_post_rollback(service, image,
    // hosts)` — called AFTER the lock is released, in ADDITION to (not instead of) the nested
    // deploy() call's own `hook_post_deploy` above, since a rollback IS a deploy of a different
    // image — this lets a caller's hooks tell the two apart (e.g. `hook_post_deploy` posts a
    // routine "vNN live" message on every deploy, while `hook_post_rollback` pages someone,
    // since a rollback usually means something just went wrong). Best-effort, same convention as
    // `hook_post_deploy`.
    call_post_rollback_hook(service, image, hosts);
    if undo_error != "" {
        throw "Containers were rolled back to " + image + ", but the migration undo failed: " + undo_error;
    }
}

fn rollback(hosts, service) {
    rollback(hosts, service, #{})
}

fn accessory_run(host, name, image, cfg) { accessories::accessory_run(host, name, image, cfg) }
fn accessory_run(host, name, image) { accessories::accessory_run(host, name, image) }
fn accessory_stop(host, name) { accessories::accessory_stop(host, name) }
fn accessory_restart(host, name) { accessories::accessory_restart(host, name) }
fn accessory_upgrade(host, name, image, cfg) { accessories::accessory_upgrade(host, name, image, cfg) }
fn accessory_upgrade(host, name, image) { accessories::accessory_upgrade(host, name, image) }
// ---------------------------------------------------------------------------
// Private helpers
// ---------------------------------------------------------------------------


private fn acquire_deploy_lock(lock_host, lock_dir, service) {
    remote_lock_acquire(lock_host, lock_dir);
}
private fn release_deploy_lock(lock_host, lock_dir, service) {
    remote_lock_release(lock_host, lock_dir);
}

// timestamp() — UTC timestamp string. local_exec is MUTATING-class, so under
// --dry-run this records the action and returns synthetic empty stdout; the
// deployed_at value is then empty in a plan. Acceptable (plan-only).
private fn timestamp() {
    let r = local_exec("date -u '+%Y-%m-%d %H:%M:%S UTC'");
    let out = r.stdout;
    out.trim();
    out
}

// normalize_arch(arch) — map a raw `uname -m` string to a Docker platform arch name, so the
// SAME architecture reported differently by different `uname`s isn't mistaken for a mismatch —
// notably macOS and Linux both say "arm64" OR "aarch64" for 64-bit ARM depending on the OS, and
// comparing the raw strings would falsely flag an ARM laptop deploying to an ARM VPS.
private fn normalize_arch(arch) {
    if arch == "x86_64" {
        "amd64"
    } else if arch == "aarch64" || arch == "arm64" {
        "arm64"
    } else {
        arch
    }
}

// check_arch_mismatch(build_host, host) — compare the BUILD machine's CPU architecture to
// `host`'s, and THROW with a clear, actionable message if they differ, before any build/push/pull
// runs. Without this, a mismatch surfaces only when the container fails to start on the host with
// an opaque exec-format error — well after the deploy looked like it was succeeding.
//
// `build_host` is the machine the build will actually run ON — "" (the
// default) means this machine (docker_build's own local path). Comparing against the WRONG
// machine here would be worse than not checking at all: it could throw a false mismatch when
// `build_host` is set specifically because it DOES match `host`'s architecture (defeating the
// whole point of setting it), or silently pass a real mismatch when `build_host` differs from
// this machine's own architecture.
//
// DRY-RUN CAVEAT: local_exec is a MUTATING-class builtin, so under --dry-run it's stubbed and
// can't read this machine's REAL architecture (mirrors rt::auto_detect()'s own documented
// caveat). Comparing a real remote probe against a fake local value would be worse than not
// checking at all, so the check is skipped entirely under --dry-run — this is a LIVE-run-only
// safeguard: it never runs in a plan, so a dry run cannot show whether it would fire.
private fn check_arch_mismatch(build_host, host) {
    if is_dry_run() {
        print("  [note] skipping build-arch check under --dry-run (local probe is stubbed)");
        return;
    }

    let build_label;
    let build_raw;
    if build_host == "" {
        build_label = "this machine";
        let local = local_exec("uname -m");
        build_raw = local.stdout;
    } else {
        build_label = build_host;
        // ssh_probe (unlike ssh_exec) is read-only and honest under dry-run too, but we already
        // returned above in that case — this only ever runs live.
        let probe = ssh_probe(build_host, "uname -m");
        if !probe.ok {
            return; // build_host unreachable (e.g. a fresh box) — a different failure, not ours to report
        }
        build_raw = probe.stdout;
    }
    build_raw.trim();
    if build_raw == "" {
        return; // couldn't determine the build machine's arch; don't block the deploy on it
    }

    let remote = ssh_probe(host, "uname -m");
    if !remote.ok {
        return; // host unreachable (e.g. a fresh box) — that's a different failure, not ours to report
    }
    let remote_raw = remote.stdout;
    remote_raw.trim();
    if remote_raw == "" {
        return;
    }

    let build_arch = normalize_arch(build_raw);
    let remote_arch = normalize_arch(remote_raw);
    if build_arch != remote_arch {
        // `normalize_arch` only maps the two Docker platform arch NAMES we're confident about
        // (amd64/arm64); anything else (armv7l, ppc64le, ...) is an identity pass-through, and
        // "linux/<that>" isn't necessarily a valid buildx platform string (32-bit ARM's real
        // form is "linux/arm/v7", not "linux/armv7l") — so only suggest a concrete cfg.platform
        // value when we actually know it's right.
        let suggestion = if remote_arch == "amd64" || remote_arch == "arm64" {
            "cfg.platform: \"linux/" + remote_arch + "\""
        } else {
            "the appropriate cfg.platform value for " + remote_arch
        };
        let build_here = if build_host == "" { "here" } else { "on " + build_host };
        throw "Build-arch mismatch: " + build_label + " is " + build_arch + " (" + build_raw +
              ") but " + host + " is " + remote_arch + " (" + remote_raw + "). Building " +
              build_here + " would produce an image that fails to start on " + host +
              " with an exec-format error. Pass " + suggestion + " to deploy(), or set " +
              "cfg.build_host to a machine matching " + host + "'s architecture.";
    }
}
