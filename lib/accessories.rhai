import "std/docker" as docker;
// ---------------------------------------------------------------------------
// Accessories (databases, redis, etc. — long-lived, NOT part of the roll)
// ---------------------------------------------------------------------------

// accessory_run(host, name, image, cfg) — start a long-lived accessory container
// if it isn't already running.
//   cfg: #{ ports: #{}, envs: #{}, volumes: #{}, network: "", cmd: "" }
fn accessory_run(host, name, image, cfg) {
    if docker::docker_container_running(host, name) {
        print("  accessory " + name + " already running on " + host);
        return;
    }
    start_accessory(host, name, image, cfg);
}

// start_accessory — remove any same-named container, start the accessory, and verify it did not
// exit immediately. accessory_run calls it after its running check; a dry-run
// accessory_upgrade calls it directly.
private fn start_accessory(host, name, image, cfg) {
    // A STOPPED-but-present container by this name (a prior crashed run,
    // or a manual `docker stop`) used to make `docker run --name` below fail with "the container
    // name ... is already in use" — correctly thrown as an error (see the `!r.ok` check below),
    // but that meant every future deploy stayed permanently wedged until an operator manually
    // removed it by hand. Idempotent teardown first (same `rm -f ... || true` shape every other
    // start-fresh path in this codebase already uses) makes a stopped-but-present accessory
    // self-heal on the very next deploy instead.
    docker::docker_remove(host, name);

    print("  starting accessory " + name + " on " + host);
    let ports = if cfg.contains("ports") { cfg.ports } else { #{} };
    let envs = if cfg.contains("envs") { cfg.envs } else { #{} };
    let volumes = if cfg.contains("volumes") { cfg.volumes } else { #{} };
    let network = if cfg.contains("network") { cfg.network } else { "" };
    let cmd = if cfg.contains("cmd") { cfg.cmd } else { "" };

    let r = docker::docker_run(host, image, name, #{
        ports: ports,
        envs: envs,
        volumes: volumes,
        network: network,
        extra: cmd,
    });
    if !r.ok {
        throw "Failed to start accessory " + name + " on " + host + ":\n" + r.stderr;
    }

    // `docker run -d`'s exit code only reflects that the container
    // STARTED — it says nothing about whether it's still running a moment later. A misconfigured
    // accessory (e.g. a database given the wrong credentials) can exit almost immediately after
    // starting, and `r.ok` alone can't tell that apart from a genuinely healthy start — the app
    // would then deploy against a dead accessory with no signal anything went wrong. This is
    // deliberately NOT a full health check (accessories have no `health_path` concept in this
    // stdlib) — just a brief re-probe to catch the "exited almost immediately" case.
    // A dry run started nothing, so there is nothing to verify.
    if is_dry_run() {
        return;
    }
    sleep(1);
    if !docker::docker_container_running(host, name) {
        throw "Accessory " + name + " on " + host + " exited immediately after starting — check " +
              "its logs (`docker logs " + name + "` on " + host + ", e.g. via `nrg ssh " + host +
              "`) for why.";
    }
}

// accessory_run(host, name, image) — 3-arg overload (defaults).
fn accessory_run(host, name, image) {
    accessory_run(host, name, image, #{})
}

// accessory_stop(host, name) — stop a long-lived accessory container, keeping it (and its named
// volumes) around for a later accessory_restart/accessory_upgrade. Idempotent: a no-op, not an
// error, if the accessory isn't running (matches docker_stop's own `|| true` semantics one level
// up, so a caller never has to check first).
fn accessory_stop(host, name) {
    if !docker::docker_container_running(host, name) {
        print("  accessory " + name + " already stopped on " + host);
        return;
    }
    print("  stopping accessory " + name + " on " + host);
    docker::docker_stop(host, name);
}

// accessory_restart(host, name) — restart the EXISTING accessory container in place (`docker
// restart`), reusing whatever image/config it's already running — NOT a re-create, and no image
// argument because none is needed. Useful to pick up a config change delivered via a mounted
// volume, or clear a stuck process, without touching the image itself. For an image bump, use
// accessory_upgrade instead — restarting the same container can never change what image it runs.
fn accessory_restart(host, name) {
    print("  restarting accessory " + name + " on " + host);
    let r = docker::docker_restart(host, name);
    if !r.ok {
        throw "Failed to restart accessory " + name + " on " + host + ":\n" + r.stderr;
    }
}

// accessory_upgrade(host, name, image, cfg) / accessory_upgrade(host, name, image) — bump an
// existing accessory to a new image, keeping its named volume(s). This is the route
// accessory_run itself can never provide: accessory_run's "already running" check is BY NAME
// only, so a running "myapp-db" container permanently blocks it from ever noticing an image
// bump — the first `postgres:16` -> `postgres:17` this stdlib had no answer for. Pulls the NEW
// image FIRST (matching deploy()'s own pull-before-transaction ordering) so a bad
// tag or registry-auth failure throws with the OLD container still up, instead of destroying it
// first and only then discovering the new image can't run. Only after that succeeds does it stop
// and remove the OLD container (never `-v`, so named volumes are untouched — a bind-mounted host
// path is unaffected either way, since removing a container never touches the host filesystem),
// then start `name` fresh on the NEW image via accessory_run itself, reusing its own
// start-and-verify logic so a misconfigured new image that exits immediately is caught exactly
// the way a fresh accessory_run would catch it.
//   cfg: #{ ports: #{}, envs: #{}, volumes: #{}, network: "", cmd: "" }  — same shape as
//   accessory_run's; pass the SAME cfg you deployed the old image with, unless the upgrade is
//   also changing ports/envs/etc.
fn accessory_upgrade(host, name, image, cfg) {
    print("  upgrading accessory " + name + " to " + image + " on " + host);
    docker::docker_pull(host, image);
    docker::docker_stop(host, name);
    docker::docker_remove(host, name);
    // The remove above is only planned in a dry run, so accessory_run's running check would
    // still see the old container and report it as already running.
    if is_dry_run() {
        start_accessory(host, name, image, cfg);
    } else {
        accessory_run(host, name, image, cfg);
    }
}

// accessory_upgrade(host, name, image) — 3-arg overload (defaults).
fn accessory_upgrade(host, name, image) {
    accessory_upgrade(host, name, image, #{})
}
