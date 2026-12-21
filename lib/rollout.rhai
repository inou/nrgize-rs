// Opt-in partial commits. A retry skips only the hosts whose snapshot and
// live route still agree. Acquire all host locks before looking at progress.
private fn deploy_batches(hosts, image, service, cfg, config) {
    let id = cfg.remove("resume_id");
    let size = if cfg.contains("batch_size") { cfg.batch_size } else { 1 };
    let first = if cfg.contains("canary") && cfg.canary > 0 { cfg.canary } else { size };
    cfg.canary = 0;
    cfg.skip_lock = true;
    let locks = hosts;
    locks.sort();
    let dir = "/tmp/nrg-deploy-lock-" + service;
    let held = [];
    try {
        for h in locks {
            acquire_deploy_lock(h, dir, service);
            held.push(h);
        }
        let done = verified_checkpoints(service, hosts, id, image, config);
        for h in done { print("  [" + h + "] verified checkpoint, skipping"); }
        let pending = hosts.filter(|h| !done.contains(h));
        let offset = 0;
        while offset < pending.len() {
            let count = if done.is_empty() && offset == 0 { first } else { size };
            let batch = pending.extract(offset, count);
            deploy_inner(batch, image, service, cfg, false, id);
            for h in batch {
                if has_state(service + ".transition." + h) {
                    throw "Cleanup incomplete on " + h + ". Reconcile before resuming.";
                }
            }
            offset += batch.len();
            if offset < pending.len() && cfg.contains("batch_pause") { sleep(cfg.batch_pause); }
        }
    } catch (e) {
        for h in held { release_deploy_lock(h, dir, service); }
        throw e;
    }
    for h in held { release_deploy_lock(h, dir, service); }
}

private fn batch_gate(hosts, cfg, more) {
    if cfg.contains("batch_check") && cfg.batch_check != "" {
        for host in hosts {
            let r = ssh_exec(host, cfg.batch_check);
            if !r.ok { throw "Batch verification failed on " + host + ": " + r.stderr; }
        }
    }
    let readings = #{};
    if cfg.contains("metric") {
        let m = cfg.metric;
        let samples = if m.contains("samples") { m.samples } else { 1 };
        let limit = if m.contains("failures") { m.failures } else { 1 };
        let streaks = #{};
        for h in hosts { readings[h] = []; streaks[h] = 0; }
        for i in 0..samples {
            if i > 0 && m.contains("interval") { sleep(m.interval); }
            for h in hosts {
                let r = ssh_exec(h, m.command);
                if is_dry_run() { continue; }
                if !r.ok { throw "Metric command failed on " + h; }
                let raw = r.stdout;
                raw.trim();
                let value = 0.0;
                try { value = parse_float(raw); } catch { throw "Invalid metric on " + h; }
                if !value.is_finite() { throw "Invalid metric on " + h; }
                if (m.contains("min") && value < m.min) || (m.contains("max") && value > m.max) {
                    streaks[h] += 1;
                    if streaks[h] >= limit {
                        throw "Metric outside allowed range on " + h + " (" + value + ")";
                    }
                    print("[warn] Metric outside allowed range on " + h + " (" + streaks[h] + "/" + limit + ")");
                } else {
                    streaks[h] = 0;
                }
                readings[h].push(value);
            }
        }
    }
    if more && cfg.contains("batch_pause") { sleep(cfg.batch_pause); }
    readings
}

private fn unrestored_flag(service, host) {
    "nrg.deploy.unrestored." + service + "." + host
}


// deploy_one_host(host, image, service, cfg) -> map
//
// Rolls ONE host forward: starts the NEW container, waits for health, registers
// the rollback compensations, then switches the proxy. The OLD container is
// LEFT RUNNING under its canonical name — the post-commit pass retires it once
// the fleet or resumable batch has committed.
//
//   cfg: #{ version, container_port, envs, volumes, health_path,
//           health_attempts, health_interval, health_consecutive, health_timeout,
//           network, pre_deploy_cmd }
//
// Returns the host, candidate name and published port for the commit and cleanup.
// Throws on any per-host failure (which unwinds the enclosing transaction).
//
// INTERNAL — only ever called from deploy()'s own transaction(), never directly. It relies on
// deploy()'s nesting guard having already run and on deploy()'s post-commit pass to retire
// the old container; calling it standalone bypasses both.
private fn deploy_one_host(host, image, service, cfg) {
    let version = if cfg.contains("version") && cfg.version != "" { cfg.version } else { retention::extract_version(image) };
    let container_port = if cfg.contains("container_port") { cfg.container_port } else { 3000 };
    let envs = if cfg.contains("envs") { cfg.envs } else { #{} };
    let volumes = if cfg.contains("volumes") { cfg.volumes } else { #{} };
    let health_path = if cfg.contains("health_path") { cfg.health_path } else { "/up" };
    let health_attempts = if cfg.contains("health_attempts") { cfg.health_attempts } else { 30 };
    let health_interval = if cfg.contains("health_interval") { cfg.health_interval } else { 2 };
    let health_consecutive = if cfg.contains("health_consecutive") { cfg.health_consecutive } else { 1 };
    let health_timeout = if cfg.contains("health_timeout") { cfg.health_timeout } else { 30 };
    let network = if cfg.contains("network") { cfg.network } else { "" };
    let publish_all_interfaces = if cfg.contains("publish_all_interfaces") { cfg.publish_all_interfaces } else { false };
    let pre_deploy_cmd = if cfg.contains("pre_deploy_cmd") { cfg.pre_deploy_cmd } else { "" };
    let domain = if cfg.contains("domain") { cfg.domain } else { "" };

    // Pre-deploy hook (sequential ssh_exec, not fan-out). TRUSTED-INPUT-ONLY raw shell
    // Run verbatim via ssh_exec, with NO sh_quote()/escaping applied.
    if pre_deploy_cmd != "" {
        print("    pre-deploy: " + pre_deploy_cmd);
        let pr = ssh_exec(host, pre_deploy_cmd);
        if !pr.ok {
            throw "Pre-deploy command failed on " + host + ":\n" + pr.stderr;
        }
    }

    // (a) Capture the OLD proxy target BY VALUE, BEFORE switching. The old
    //     container keeps running on its previous host port, so restoring the
    //     proxy to this value rolls traffic straight back.
    let old_target = if has_state(service + ".target." + host) {
        state_get(service + ".target." + host)
    } else if has_state(service + ".port." + host) {
        "localhost:" + state_get(service + ".port." + host)
    } else if docker::docker_container_running(host, service + "-web") {
        // No `.target.<host>`/`.port.<host>` state exists (fresh CI
        // runner, unshared state, or a state.json reset), but a canonical OLD container is
        // ACTUALLY running here — this is NOT a fresh deploy, we've just lost track of where it's
        // listening. `pick_port` hands out an essentially arbitrary free host port, so
        // guessing "localhost:<container_port>" (the IN-CONTAINER port) is almost certainly
        // wrong. A wrong guess isn't merely cosmetic: if THIS host's roll then fails and the fleet
        // unwinds, the "restore proxy" compensation would "succeed" pointing traffic at a target
        // nothing listens on, while the OTHER registered compensation still tears down the new
        // container — an outage the rollback itself caused, on a host that was serving traffic
        // just fine before this deploy attempt. Fail loudly instead of silently guessing.
        throw "Cannot determine " + service + "'s previous proxy target on " + host + ": a " +
              "container named '" + service + "-web' is already running there, but no " +
              "'" + service + ".target." + host + "' or '" + service + ".port." + host + "' state " +
              "is recorded (fresh runner? state.json reset or not shared with this host?) — " +
              "guessing would risk pointing a rollback's restored proxy target at nothing while " +
              "still removing the new container. Record the real host " +
              "port before retrying: state_set(\"" + service + ".port." + host + "\", <port>).";
    } else {
        // No recorded state AND no old container running here — genuinely nothing to roll back
        // to on this host (first deploy, or a newly added fleet member), so a guessed target
        // can't make anything worse than it already was.
        "localhost:" + container_port
    };

    // Pick a free host port for the NEW container (a real `nc -z` scan when live; the placeholder
    // `<auto>` under dry-run, where nothing is bound). The picked port is free, so it
    // also makes a collision-proof UNIQUE container name (works on macOS/BSD where
    // `date +%s%N` doesn't) that coexists with the still-running old container.
    let new_host_port = if is_dry_run() { "<auto>" } else { pick_port(host, container_port) };
    let new_name = service + "-web-" + version + "-" + new_host_port;

    // Build ONE proxy config map and use it IDENTICALLY for the forward switch AND the restore
    // compensation (issue #7/#23). Previously the restore omitted health_path, so the proxy
    // health-gated the restore against the default `/up`; for an app whose real health
    // path isn't `/up` the restore failed its gate, the compensation threw, and the unwind went
    // on to `rm -f` the new container — blackholing traffic. Same map both ways = no divergence.
    let proxy_cfg = #{ health_path: health_path, domain: domain };

    // Captured-by-value handles for the compensations.
    let svc = service;
    let h = host;
    let ot = old_target;
    let nn = new_name;
    let pcfg = proxy_cfg;
    // NOT captured-by-value: these two are deliberately SHARED between the on_rollback closures
    // below (Rhai auto-promotes a variable referenced by more than one closure in the same scope
    // to a shared cell, so a write in one is visible from the other) — see the rm-new compensation
    // for why. Two flags, not one: `proxy_switched` becomes true only once
    // the FORWARD switch (e) actually happens; `proxy_restored` becomes true only once the
    // restore compensation (d) succeeds. Removing the new container is unsafe ONLY when the proxy
    // was switched to it AND the restore back failed — if the proxy was never switched (e.g. the
    // health check below throws first), the old container is still serving and removing the new,
    // never-healthy one is exactly the correct cleanup, not a blackhole risk.
    let proxy_switched = false;
    let proxy_restored = false;

    // (b) Start the NEW container under its unique name.
    print("    starting " + new_name + " on port " + new_host_port);
    let pmap = #{};
    // Publish on LOOPBACK ONLY (127.0.0.1) by default. A bare "<port>" key renders as
    // `-p '<port>:<cport>'` (lib/docker.rhai), which makes Docker bind 0.0.0.0 — every deployed
    // app then answers plaintext HTTP at a predictable port (the scan window starts at
    // container_port + 10000) to anyone who can reach the host, bypassing the proxy that is the
    // actual enforcement point for TLS, `cfg.domain` host matching and `proxy_maintenance`'s 503.
    // A host firewall does NOT close that path either: Docker's published-port DNAT is evaluated
    // before the INPUT chain a ufw/firewalld rule lives in.
    //
    // Nothing in a deploy needs this port from OFF the host: Caddy runs with
    // `--network host` (lib/caddy.rhai) and dial the "localhost:<port>" target set
    // below, the health gate curls `http://localhost:<port>` FROM the host over SSH
    // (wait_healthy_on_host), and `pick_port`'s free-port scan is an on-host
    // `nc -z localhost <port>`.
    //
    // Deliberately done HERE and not in `docker_run`'s `-p` builder (which already passes an
    // IP-prefixed key straight through, so it needs no change): `accessory_run` shares that
    // builder, and an accessory database published on its own host is legitimately reached across
    // the fleet — accessory publishes stay exactly as the caller wrote them.
    let publish_key = if publish_all_interfaces {
        new_host_port.to_string()
    } else {
        "127.0.0.1:" + new_host_port
    };
    pmap[publish_key] = container_port.to_string();
    if has_state(service + ".transition." + host) {
        throw "Unreconciled deployment transition for " + service + " on " + host + "; verify remote routing and containers before clearing this journal.";
    }
    // Fail-safe "was this host cleanly put back?" signal for deploy()'s pre_deploy_undo guard:
    // an ephemeral session flag (per deploy, reset by deploy() before the transaction). This
    // compensation marks the host NOT restored the moment it starts and clears the mark only
    // after the new container was really removed, so every other way out of it (the early return
    // below, a failed `rm -f`, an error) leaves it set.
    let unrestored_key = unrestored_flag(service, host);
    on_rollback(|| {
        session_set(unrestored_key, "1");
        if proxy_switched && !proxy_restored {
            print("  [rollback] proxy restore did not succeed on " + h + " — leaving " + nn
                + " running instead of removing it (removing it could blackhole traffic); "
                + "clean up manually once the proxy is confirmed pointed at a healthy container");
            return;
        }
        // Idempotent rm -f never errors if the container is already gone.
        let removed = docker::docker_remove(h, nn);
        if removed.ok {
            state_del(svc + ".transition." + h);
            session_set(unrestored_key, "0");
        }
    });
    let transition = #{runtime: host_runtime(host), old_target: old_target, new_name: new_name, new_port: new_host_port, image: image};
    let changed_runtime = has_state(service + ".target." + host) && cfg.former[host] != transition.runtime;
    if changed_runtime { transition.previous_runtime = cfg.former[host]; }
    state_set(service + ".transition." + host, to_json(transition));
    let r = docker::docker_run(host, image, new_name, #{
        ports: pmap,
        envs: envs,
        volumes: volumes,
        network: network,
    });
    if !r.ok {
        throw "Failed to start " + new_name + " on " + host + ":\n" + r.stderr;
    }

    // Register the rm-new compensation IMMEDIATELY after the container starts —
    // BEFORE the health wait — so a health-check failure (the most common failure
    // mode) still tears the new container down on unwind (register-inverse-before-
    // effect, spec §7.1). It runs LAST in the LIFO unwind (after restore-proxy).
    //
    // GUARDED on `proxy_switched` / `proxy_restored`: the
    // engine's unwind is best-effort and error-isolated — if the restore-proxy
    // compensation below THROWS (an SSH blip, the proxy's health gate rejecting a
    // degraded old container, a bogus `old_target`), the unwind still
    // continues to this one regardless. Removing the new container in that case
    // would blackhole traffic ONLY IF the proxy had actually been switched to it
    // (e) — if the health check below throws first (the most common failure mode),
    // the proxy was never switched away from the still-running old container, so
    // removing this never-healthy new container is safe (and correct — matches the
    // original guarantee). Only skip the removal when the proxy was
    // switched AND the restore-back genuinely failed.


    // (c) Wait until the NEW container answers HTTP health on its new port, BEFORE
    //     switching traffic. (HTTP only — matching the legacy deploy; we do NOT
    //     require a Docker HEALTHCHECK, which many images don't define.)
    //
    // This used to build "http://" + host + ":" + new_host_port +
    // health_path and GET it from the CONTROL machine — but `host` is the raw SSH host string
    // (e.g. "deploy@web1" per docs/deploy.md), and userinfo isn't valid in an HTTP authority; even
    // a plain hostname is commonly firewalled to just 22/tcp from the control network, with the
    // app's ephemeral host port never exposed to anything but the host itself. Either way, a
    // perfectly healthy container failed this check and unwound an otherwise-successful fleet.
    // wait_healthy_on_host runs the SAME check from ON the host, over the ssh connection every
    // other operation here already uses — only SSH connectivity is required.
    print("    waiting for health...");
    health::wait_healthy_on_host(host, new_host_port, #{
        path: health_path,
        attempts: health_attempts,
        interval: health_interval,
        consecutive: health_consecutive,
        timeout: health_timeout,
    });

    // (d) Register the restore-proxy compensation BEFORE switching. It runs FIRST
    //     in the LIFO unwind, so on rollback traffic flows back to the still-running
    //     old container BEFORE the new one is removed (no blackhole window). Sets
    //     `proxy_restored` only once `proxy_deploy` returns WITHOUT throwing, so the
    //     rm-new compensation above can tell whether removing the new container is
    //     actually safe.
    on_rollback(|| {
        proxy::proxy_deploy(h, svc, ot, pcfg);
        proxy_restored = true;
    });

    // (e) Switch proxy traffic to the NEW container.
    let new_target = "localhost:" + new_host_port;
    print("    switching traffic -> " + new_target);
    proxy_switched = true; // Dispatch may commit even if its acknowledgment is lost.
    proxy::proxy_deploy(host, service, new_target, proxy_cfg);

    // (f) The OLD container is LEFT RUNNING under `canonical` (svc-web) so the
    //     restore-proxy compensation can route straight back to it. The post-commit
    //     pass retires it. We intentionally do NOT touch `canonical` here, and we do
    //     NOT persist the new port here (that happens post-commit, so a mid-fleet
    //     failure can't leave a stale port that corrupts the next deploy's old_target).
    #{ host: host, new_name: new_name, new_port: new_host_port, changed_runtime: changed_runtime }
}
