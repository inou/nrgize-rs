import "std/docker" as docker;

// Validation shared by direct calls, recipes and rollbacks.
fn validate_hosts(hosts, service) {
    let seen = [];
    for host in hosts {
        if type_of(host) != "string" { throw "Expected a host name"; }
        let name = host;
        name.trim();
        if name == "" || name != host || name.starts_with("-") || name.contains("/") { throw "Invalid deploy host: " + host; }
        if seen.contains(host) { throw "Duplicate deployment host: " + host; }
        seen.push(host);
        if has_state(service + ".transition." + host) {
            throw "Unreconciled deployment transition for " + service + " on " + host +
                  "; verify remote routing and containers before clearing this journal. Run nrg reconcile " + service;
        }
    }
    // A malformed history must stop the run before the first side effect.
    release_history(service);
}

fn validate_options(cfg, count, service) {
    let integers = ["container_port", "health_attempts", "health_interval", "health_consecutive",
                    "keep_images", "history_limit", "canary", "batch_size", "batch_pause", "parallelism"];
    let flags = ["skip_build", "skip_push", "skip_lock", "publish_all_interfaces", "pin_digest", "__skip_pre_deploy_hook"];
    let maps = ["build_args", "envs", "volumes", "runtimes", "metric", "verification"];
    let strings = ["health_path", "build_context", "dockerfile", "platform", "build_host", "network",
                   "pre_deploy", "pre_deploy_cmd", "pre_deploy_undo", "pre_deploy_version", "post_deploy_cmd",
                   "domain", "proxy", "proxy_version", "batch_check", "resume_id", "__release_version"];
    for k in cfg.keys() {
        let t = type_of(cfg[k]);
        if integers.contains(k) {
            if t != "i64" { throw "cfg." + k + " must be an integer"; }
            if k != "keep_images" && cfg[k] < 0 { throw "cfg." + k + " cannot be negative"; }
        } else if flags.contains(k) {
            if t != "bool" { throw "cfg." + k + " must be a bool"; }
        } else if maps.contains(k) {
            if t != "map" { throw "cfg." + k + " must be a map"; }
        } else if strings.contains(k) {
            if t != "string" { throw "cfg." + k + " must be a string"; }
        } else if k == "notify_webhook" {
            if t != "Secret" { throw "cfg.notify_webhook must be a Secret"; }
        } else if k == "health_timeout" {
            if (t != "i64" && t != "f64") || cfg[k] <= 0 || (t == "f64" && !cfg[k].is_finite()) { throw "cfg.health_timeout must be > 0 and finite"; }
        } else {
            throw "Unknown deploy option cfg." + k;
        }
    }
    let attempts = if cfg.contains("health_attempts") { cfg.health_attempts } else { 30 };
    let streak = if cfg.contains("health_consecutive") { cfg.health_consecutive } else { 1 };
    if attempts < 1 || streak < 1 || streak > attempts { throw "Require 1 <= health_consecutive <= health_attempts"; }
    if cfg.contains("container_port") && (cfg.container_port < 1 || cfg.container_port > 65535) { throw "Invalid cfg.container_port"; }
    if cfg.contains("canary") && cfg.canary > count { throw "cfg.canary exceeds host count"; }
    if cfg.contains("batch_size") && cfg.batch_size < 1 { throw "cfg.batch_size must be positive"; }
    if cfg.contains("history_limit") && cfg.history_limit < 2 { throw "cfg.history_limit must be at least 2"; }
    if cfg.contains("parallelism") && (cfg.parallelism < 1 || cfg.parallelism > 32) {
        throw "cfg.parallelism must be between 1 and 32";
    }
    if cfg.contains("metric") { validate_metric(cfg.metric); }
    if cfg.contains("verification") { validate_verification(cfg.verification); }
    if cfg.contains("resume_id") {
        let id = cfg.resume_id;
        id.trim();
        if id == "" || id != cfg.resume_id { throw "Expected a nonblank resume_id"; }
        if !cfg.contains("skip_build") || !cfg.skip_build || !cfg.contains("skip_push") || !cfg.skip_push ||
           (cfg.contains("skip_lock") && cfg.skip_lock) || (cfg.contains("pin_digest") && cfg.pin_digest) {
            throw "Resumable deployments require a prebuilt image, skip_build, skip_push and host locks. Pass any digest directly.";
        }
        for k in ["pre_deploy", "pre_deploy_undo", "pre_deploy_version"] {
            if cfg.contains(k) && cfg[k] != "" { throw "Run migrations separately from resumable batches"; }
        }
    }
    check_proxy_cfg(cfg);
    let platform = if cfg.contains("platform") { cfg.platform } else { "" };
    let skip_build = if cfg.contains("skip_build") { cfg.skip_build } else { false };
    let skip_push = if cfg.contains("skip_push") { cfg.skip_push } else { false };
    let pre_deploy = if cfg.contains("pre_deploy") { cfg.pre_deploy } else { "" };
    let pre_deploy_undo = if cfg.contains("pre_deploy_undo") { cfg.pre_deploy_undo } else { "" };
    let pre_deploy_version = if cfg.contains("pre_deploy_version") { cfg.pre_deploy_version } else { "" };
    let keep_images = if cfg.contains("keep_images") { cfg.keep_images } else { -1 };
    if pre_deploy_undo != "" && pre_deploy == "" {
        throw "cfg.pre_deploy_undo is set for '" + service + "' but cfg.pre_deploy is not — there is " +
              "no pre_deploy step for it to undo. Set cfg.pre_deploy (e.g. \"bin/rails db:migrate\") " +
              "or remove cfg.pre_deploy_undo.";
    }
    if pre_deploy_version != "" && pre_deploy == "" {
        throw "cfg.pre_deploy_version is set for '" + service + "' but cfg.pre_deploy is not — there is " +
              "no pre_deploy step to read the schema version around. Set cfg.pre_deploy or remove " +
              "cfg.pre_deploy_version.";
    }
    if pre_deploy_undo.contains("{before}") && pre_deploy_version == "" {
        throw "cfg.pre_deploy_undo for '" + service + "' uses {before}, but cfg.pre_deploy_version is not " +
              "set, so there is no version to put there. Set cfg.pre_deploy_version (e.g. " +
              "\"bin/rails db:version\") or remove {before}.";
    }
    if !skip_build && skip_push && platform.contains(",") {
        throw "cfg.skip_push is set, but cfg.platform (" + platform + ") is a comma-separated " +
            "multi-platform manifest-list build — buildx can only publish a manifest list via " +
            "`--push` at build time (there's no `--load`-only variant for more than one " +
            "platform), so the registry write can't be skipped here. Omit cfg.skip_push, or " +
            "build a single platform instead if you need a local-only, unpushed image.";
    }
    if cfg.contains("keep_images") && keep_images < 0 {
        throw "deploy() called with a negative cfg.keep_images (" + keep_images + ") for '" +
              service + "' — must be >= 0 (0 keeps only the current and, if any, previous " +
              "version; omit the key entirely to disable tagged-image pruning).";
    }
}

// Proxy config check — Caddy (lib/caddy.rhai) is the only reverse proxy. `cfg` is forwarded
// whole to proxy_boot: `cfg.proxy_version` pins the proxy container's image tag; keys it
// doesn't read are ignored. `cfg.proxy` is accepted only as "caddy": a stale legacy value (from
// a script or a persisted config replayed by rollback) must fail before anything is mutated.
private fn check_proxy_cfg(cfg) {
    if !cfg.contains("proxy") || cfg.proxy == "caddy" { return; }
    if cfg.proxy == "kamal" {
        throw "cfg.proxy names a proxy backend that was removed in 0.2; Caddy is the only proxy. If the script sets it, remove cfg.proxy and run setup to boot Caddy. If it comes from the saved .config or .prev_config, redeploy the image you want to roll back to, or call deploy::rollback(hosts, service, #{ proxy: \"caddy\" }) from a script";
    }
    throw "unknown cfg.proxy " + cfg.proxy + " — Caddy is the only proxy; remove cfg.proxy";
}

// Only names of direct Secret values enter the durable snapshot. A reference
// restored from state is resolved using the current destination's credentials.
fn prepare_env(envs) {
    let saved = envs;
    let live = envs;
    for k in envs.keys() {
        let v = envs[k];
        if type_of(v) == "map" {
            if v.len() != 1 || !v.contains("secret_ref") { throw "Invalid secret reference for " + k; }
            v = secret(v.secret_ref);
        }
        if type_of(v) == "Secret" {
            saved[k] = #{secret_ref: secret_name(v)};
            live[k] = reveal(v);
        }
        docker::validate_env_entry(k, live[k]);
    }
    #{ saved:saved, live:live }
}

private fn validate_metric(m) {
    if type_of(m.command) != "string" || m.command == "" || (!m.contains("min") && !m.contains("max")) {
        throw "cfg.metric requires command and at least one of min or max";
    }
    for k in m.keys() {
        if k == "min" || k == "max" {
            let t = type_of(m[k]);
            if t != "i64" && (t != "f64" || !m[k].is_finite()) { throw "Expected a finite metric threshold"; }
        } else if k == "samples" || k == "interval" {
            if type_of(m[k]) != "i64" || m[k] < 0 || (k == "samples" && (m[k] == 0 || m[k] > 100)) {
                throw "Expected 1-100 metric samples and a nonnegative interval";
            }
        } else if k == "failures" {
            if type_of(m.failures) != "i64" || m.failures < 1 { throw "Expected a positive metric failure count"; }
        } else if k != "command" { throw "Unknown cfg.metric option " + k; }
    }
    let samples = if m.contains("samples") { m.samples } else { 1 };
    if m.contains("failures") && m.failures > samples { throw "cfg.metric.failures exceeds samples"; }
    if m.contains("min") && m.contains("max") && m.min > m.max { throw "Invalid metric range"; }
}
