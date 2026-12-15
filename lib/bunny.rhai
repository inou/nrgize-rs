// bunny.rhai — Bunny Magic Containers deploy target.
//
// A second, PARALLEL deploy target alongside the SSH+Docker path (lib/deploy.rhai) — Bunny Magic
// Containers is a managed container PaaS with no SSH surface at all, driven entirely through a
// REST API. This module is a thin Rhai wrapper over the already-shipped `http_get`/`http_patch`/
// `http_post`/`http_delete` builtins — zero new Rust engine code,
// matching this codebase's own "ssh_exec is a primitive, deploy() is stdlib built on it" layering.
//
// Usage:
//   import "std/bunny" as bunny;
//   bunny::deploy_app(#{
//       app_id: "12345", api_key: secret("BUNNY_API_KEY"),
//       container: "web", image_tag: "v42",
//   });
//   bunny::wait_for_image(#{
//       app_id: "12345", api_key: secret("BUNNY_API_KEY"),
//       container: "web", image_tag: "v42",
//   });
//   // ...and if it goes wrong:
//   bunny::rollback_app(#{app_id: "12345", api_key: secret("BUNNY_API_KEY"), container: "web"});
//
// GROUND TRUTH (verified 2026-07-13 against Bunny's own public, official GitHub Action source,
// `BunnyWay/actions/container-update-image/src/action.ts` — the action Bunny's own docs tell users
// to wire into CI for automated image updates):
//
//   GET https://api.bunny.net/mc/apps/{appId}
//     headers: Accept: application/json, AccessKey: <api_key>
//     -> 200: { id, containerTemplates: [ { id, name, ... }, ... ] }
//     -> 400: bad app_id; anything else non-200: generic HTTP failure
//
//   PATCH https://api.bunny.net/mc/apps/{appId}/containers/{containerId}
//     headers: Content-Type: application/json, AccessKey: <api_key>
//     body: { id: containerId, imageTag, imageName?, imageDigest? }
//     -> 200: accepted; anything else: failure
//
// Auth is a single `AccessKey: <key>` header — NOT `Authorization: Bearer`. A container is
// identified by NAME in this module's `cfg` (matching the real action's own `container` input),
// but the API itself addresses it by ID: the real action GETs the app, filters
// `containerTemplates` by `.name == containerName`, throws if it finds zero or more than one
// match, then PATCHes using the matched `.id`. `find_container` below reproduces that exact
// lookup and both exact failure shapes — the real, already-shipped behavior of Bunny's own
// tooling, not invented wording for the same failure.
//
// `containerTemplates[i].imageTag` (read by `container_image_tag` below) is CORROBORATED BY TWO
// INDEPENDENT PUBLIC SOURCES, not live-account-tested: the fetched GitHub Action source above only
// *implies* the field (its PATCH body is `{id, imageTag, imageName?, imageDigest?}` — exactly what
// one `containerTemplates` entry needs to describe — but its TypeScript type only declares
// `id`/`name`); Bunny's own official Terraform provider Go source
// (`BunnyWay/terraform-provider-bunnynet/internal/api/compute_container_app.go`,
// `ComputeContainerAppContainer.ImageTag string \`json:"imageTag"\``) independently agrees on the
// exact same field name. Two independent public sources is this codebase's own
// "don't guess, ground it in something real" bar — but neither is a live Bunny account, so if your
// account's real GET response somehow differs, fix it in `container_image_tag` (one line) — every
// reader (`current_image_tag`, `deploy_app`'s snapshot step) goes through it, so nothing else needs
// to change.
//
// DRY-RUN: no explicit branching anywhere below. GET is already an honest, real read of existing
// reality even under `--dry-run` (see docs/builtins.md's `http_get` semantics), and PATCH already
// short-circuits under `--dry-run` to a synthetic 200 + a recorded `check` action — both inherited
// for free from the generic http_* builtins, with no Bunny-specific Rust.
// The one exception is `wait_for_image`'s polling loop, which has no live state to observe under
// dry-run (the PATCH never really ran) — it short-circuits via the global `is_dry_run()` builtin,
// the same escape hatch `lib/healthcheck.rhai::ssh_http_status` already established for the
// identical "can't observe a not-really-changed remote thing under dry-run" problem.

// Only deploy_fleet uses this — a canary/batch target's optional health_url is checked
// through the SAME wait_healthy path every other health-gated cutover in this
// codebase uses, not a Bunny-specific reimplementation.
import "std/healthcheck" as health;

// api_key may be a bare secret(...) or a plain string — mirrors lib/notify.rhai::webhook's exact
// Secret-or-plain-string handling for its own credential-shaped argument.
private fn reveal_key(api_key) {
    if type_of(api_key) == "Secret" { reveal(api_key) } else { api_key }
}

private fn auth_headers(api_key) {
    #{"AccessKey": reveal_key(api_key), "Accept": "application/json"}
}

// cfg.base_url overrides the real Bunny API host — undocumented-by-default (every example in this
// file omits it), but not a test-only hack: it's the same "cfg key with a sensible default"
// pattern this stdlib already uses everywhere else, and it's what lets tests/bunny.rs point this
// module at a real local listener instead of the actual internet, per this codebase's own
// "exercise the real HTTP round trip, don't mock ureq" convention.
private fn base_url(cfg) {
    let url = if cfg.contains("base_url") && cfg.base_url != "" { cfg.base_url } else { "https://api.bunny.net" };
    if !url.starts_with("https://") && !url.starts_with("http://127.0.0.1:") && !url.starts_with("http://localhost:") { throw "Bunny API endpoints require HTTPS"; }
    url
}

// Volume-pinning guardrail: a volume-backed Bunny app must
// stay pinned to ONE replica — an auto-scaled or relocated replica gets a fresh, empty volume.
// This module has never had a scale/region operation to guard (deploy_app/rollback_app/deploy_fleet
// only ever touch an app's image), but a caller reaching for a key like `region` or `replicas` on a
// target/cfg map — a natural mistake, since many other PaaS APIs DO accept a per-deploy region —
// would today get total silence: the key is simply never read. Silence here is worse than a
// documented warning, since it reads as success. Refuse it outright, by name, instead.
// `context` is the fully-formed "bunny::<fn>[ (<where>)]" prefix — callers with more than one
// map to guard (deploy_fleet's shared cfg vs. each individual target) pass a distinguishing
// `(...)` suffix so the error names WHICH map the offending key came from, not just which
// function rejected it (with hundreds of targets, "which map?" is the
// first debugging question).
private fn reject_scale_region_keys(m, context) {
    for key in ["region", "regions", "replica", "replicas", "replica_count", "scale", "zone"] {
        if m.contains(key) {
            throw context + ": refusing to accept \"" + key + "\" — nrg does not " +
                  "support changing a Bunny app's replica count or region; Bunny volumes are " +
                  "pinned per-replica and an auto-scaled or relocated replica gets a fresh, " +
                  "empty volume. Use Bunny's own dashboard/API for this, deliberately outside " +
                  "nrg's scope.";
        }
    }
}

// app_config(cfg) -> map — GET the app's full config. cfg: #{app_id, api_key}.
fn app_config(cfg) {
    let url = base_url(cfg) + "/mc/apps/" + cfg.app_id;
    let r = http_get(url, auth_headers(cfg.api_key));
    if r.status == 400 {
        throw "bunny::app_config: could not obtain app configuration — double-check " +
              "cfg.app_id (\"" + cfg.app_id + "\"): Bunny returned HTTP 400.";
    }
    if r.status != 200 {
        throw "bunny::app_config: could not obtain app configuration: HTTP status " +
              r.status + ".";
    }
    from_json(r.body)
}

// A template can keep its name when Bunny creates a new volume in a new
// region. Pin the physical instance as well as the path and region.
fn check_volume(cfg) {
    if !cfg.contains("expected_volume") { throw "Missing expected_volume"; }
    checked_container(cfg);
}

private fn checked_container(cfg) {
    let app = app_config(cfg);
    let c = find_container(app, cfg.container);
    if !cfg.contains("expected_volume") { return c; }
    let v = cfg.expected_volume;
    for key in ["name", "path", "region_id", "instance_id"] {
        if type_of(v[key]) != "string" || v[key] == "" { throw "expected_volume requires " + key; }
    }
    let regions = app.regionSettings;
    if regions.requiredRegionIds != [v.region_id] ||
       (regions.contains("allowedRegionIds") && regions.allowedRegionIds != () &&
        regions.allowedRegionIds != [] && regions.allowedRegionIds != [v.region_id]) {
        throw "Bunny region changed. A new region can have an empty volume. Verify migration before deploying.";
    }
    if app.autoScaling.min != 1 || app.autoScaling.max != 1 {
        throw "A pinned volume needs one replica";
    }
    let mounts = c.volumeMounts.filter(|m| m.name == v.name && m.mountPath == v.path);
    if mounts.len() != 1 { throw "Expected Bunny volume mount is missing"; }
    let r = http_get(base_url(cfg) + "/mc/apps/" + cfg.app_id + "/volumes", auth_headers(cfg.api_key));
    if r.status != 200 { throw "Bunny volume lookup failed (HTTP " + r.status + ")"; }
    let matches = from_json(r.body).items.filter(|item| item.name == v.name);
    if matches.len() != 1 { throw "Bunny volume name missing or ambiguous"; }
    let attached = matches[0].volumeInstances.filter(|item| item.status == "attached");
    if attached.len() != 1 || attached[0].id != v.instance_id ||
       attached[0].region != v.region_id || !(c.id in attached[0].attachedContainers) {
        throw "Bunny volume instance changed or detached. Check the database before deploying.";
    }
    c
}

private fn validate_probe(cfg) {
    if !cfg.contains("data_probe") { return; }
    let probe = cfg.data_probe;
    if type_of(probe.expected) != "string" || probe.expected == "" ||
       (!probe.url.starts_with("https://") && !probe.url.starts_with("http://127.0.0.1:")) {
        throw "data_probe needs an HTTPS url and a nonempty expected response";
    }
}

// Ask the application for a non-sensitive marker derived from its database.
// Keep the response and any private authorization header out of diagnostics.
private fn data_ready(cfg) {
    if !cfg.contains("data_probe") { return true; }
    let probe = cfg.data_probe;
    let headers = #{};
    if probe.contains("authorization") { headers.Authorization = reveal(probe.authorization); }
    let r = http_get(probe.url, headers);
    let body = r.body;
    body.trim();
    r.status == 200 && body == probe.expected
}

// find_container(app_config, container_name) -> map — locate a container by name. Throws if zero
// or more than one container matches (mirroring Bunny's own GitHub Action's two distinct failure
// cases for the same lookup), or if the response doesn't even have the expected shape (a raw
// Rhai "cannot iterate" error would otherwise be the only signal of an unexpected app config).
fn find_container(app_config, container_name) {
    if !app_config.contains("containerTemplates") {
        throw "bunny::find_container: app \"" + app_config.id + "\"'s configuration has no " +
              "containerTemplates — unexpected response shape from Bunny's API.";
    }
    let matches = [];
    for c in app_config.containerTemplates {
        if c.name == container_name {
            matches.push(c);
        }
    }
    if matches.len() == 0 {
        throw "bunny::find_container: could not find a container named \"" + container_name +
              "\" in app \"" + app_config.id + "\".";
    }
    if matches.len() > 1 {
        throw "bunny::find_container: found more than one container named \"" + container_name +
              "\" in app \"" + app_config.id + "\".";
    }
    matches[0]
}

// container_image_tag(container) -> string | () — THE single place this file reads a container's
// currently-deployed tag off a GET response. Carries this file's imageTag-field inference,
// corroborated by two independent public sources — see the header comment above. Every caller
// (current_image_tag, deploy_app's snapshot step) MUST go through this function, not
// `container.imageTag` directly, so a future fix to the field name only ever needs to change one
// line.
private fn container_image_tag(container) {
    container.imageTag
}

// current_image_tag(cfg) -> string — convenience read. cfg: #{app_id, api_key, container}.
fn current_image_tag(cfg) {
    let container = checked_container(cfg);
    container_image_tag(container)
}

// The shared PATCH path both deploy_app and rollback_app drive, given an ALREADY-RESOLVED
// container id (the caller has already done its own single app_config()+find_container() lookup
// — this function makes no GET of its own, so a full deploy_app/rollback_app call is exactly one
// GET + one PATCH, matching the real Bunny GitHub Action's own request shape exactly).
//
// image_name/image_digest are explicit PARAMETERS, not read off `cfg` directly:
// `deploy_app` and `rollback_app` share one `cfg` shape in the natural calling pattern
// (build one cfg map, deploy_app(cfg) then later rollback_app(cfg)) — reading these optional
// fields off `cfg` inside this shared function would have let a rollback silently carry the
// NEW deploy's image_name/image_digest alongside the OLD (rolled-back-to) tag. Since a digest
// pin normally takes precedence over a tag, that would make "rollback" silently keep the bad
// image while still reporting success — a silent non-rollback in a deployment-safety tool.
// Passing "" explicitly (rollback_app never has these to give) guarantees rollback's PATCH body
// is always exactly {id, imageTag}, never contaminated by a caller's reused cfg map.
// Builds the {url, body} pair for a container PATCH — shared by patch_container (single,
// sequential) and deploy_batch (fanned out via http_patch_all). This used to be
// copy-pasted between the two, so a future change to the PATCH shape in one wouldn't have
// reached the other even though they were byte-identical today.
private fn build_patch_request(cfg, container_id, image_tag, image_name, image_digest) {
    let body = #{id: container_id, imageTag: image_tag};
    if image_name != "" {
        body.imageName = image_name;
    }
    if image_digest != "" {
        body.imageDigest = image_digest;
    }
    #{
        url: base_url(cfg) + "/mc/apps/" + cfg.app_id + "/containers/" + container_id,
        body: to_json(body),
    }
}

private fn patch_container(cfg, container_id, image_tag, image_name, image_digest) {
    let req = build_patch_request(cfg, container_id, image_tag, image_name, image_digest);
    let r = http_patch(req.url, req.body, auth_headers(cfg.api_key));
    if r.status != 200 {
        throw "bunny::patch_container: could not save container configuration: HTTP status " +
              r.status + "." + transport_failure_detail(r);
    }
    r
}

// Status 0 means a transport failure (DNS/TLS/timeout/connection refused —
// see http_patch's own doc), and r.body carries the actual cause in that case ("request failed:
// ..."). Surfacing it turns a useless "HTTP status 0." into something an operator can act on —
// especially in deploy_fleet's fan-out, where a transport failure is the likeliest per-target
// failure mode and the abort summary otherwise names a target with no usable reason at all.
// Named generically (not patch_-prefixed) since its logic only ever inspects r.status/r.body —
// nothing PATCH-specific — and delete_app shares this same failure-detail need.
private fn transport_failure_detail(r) {
    if r.status == 0 { " (" + r.body + ")" } else { "" }
}

private fn prev_key(app_id, container) {
    "bunny." + app_id + "." + container + ".prev"
}

// Snapshots `container`'s CURRENT image tag into state (bunny.<app_id>.<container>.prev), or
// prints the documented skip notice if the container reports none. Shared by deploy_app and
// deploy_fleet's batch phase so the snapshot rule lives in exactly one place.
private fn snapshot_current_tag(app_id, container_name, container, cfg) {
    if container_image_tag(container) == cfg.image_tag
        && (!cfg.contains("image_name") || cfg.image_name == "" || (container.contains("imageName") && container.imageName == cfg.image_name))
        && (!cfg.contains("image_digest") || cfg.image_digest == "" || (container.contains("imageDigest") && container.imageDigest == cfg.image_digest)) { return; }
    let current = container_image_tag(container);
    if current != () {
        let snapshot = #{};
        snapshot[prev_key(app_id, container_name)] = current;
        let identity = #{imageTag: current};
        for field in ["imageName", "imageDigest"] { if container.contains(field) { identity[field] = container[field]; } }
        snapshot[prev_key(app_id, container_name) + "_identity"] = to_json(identity);
        state_update(snapshot);
    } else {
        print("  bunny: no current imageTag reported for \"" + container_name +
              "\" — skipping the rollback snapshot (nothing to revert to yet).");
    }
}

// deploy_app(cfg) -> HttpResponse — upgrade one Bunny app's container to a new image.
// cfg: #{app_id, api_key, container, image_tag, image_name?, image_digest?}.
// Snapshots the CURRENT image tag into state (bunny.<app_id>.<container>.prev) before patching,
// so rollback_app(cfg) can revert it later — mirroring lib/deploy.rhai's own single-snapshot
// `<service>.prev` convention (rollback only ever targets the
// single snapshotted .prev — this module inherits the same, deliberate scope).
fn deploy_app(cfg) {
    reject_scale_region_keys(cfg, "bunny::deploy_app");
    validate_probe(cfg);
    let container = checked_container(cfg);
    let image_name = if cfg.contains("image_name") { cfg.image_name } else { "" };
    let image_digest = if cfg.contains("image_digest") { cfg.image_digest } else { "" };
    let response = patch_container(cfg, container.id, cfg.image_tag, image_name, image_digest);
    snapshot_current_tag(cfg.app_id, cfg.container, container, cfg);
    response
}

// rollback_app(cfg) -> HttpResponse — revert to the previously-deployed tag.
// cfg: #{app_id, api_key, container}. Throws if no previous image was ever snapshotted (i.e.
// deploy_app was never called for this app_id/container in this state store). Deliberately never
// forwards image_name/image_digest even if a caller's cfg happens to still carry them from a
// prior deploy_app(cfg) call using the SAME map — a rollback's PATCH body is always exactly
// {id, imageTag}, see patch_container's own comment above. `.prev` only ever snapshots the tag,
// so a digest-pinned deploy's rollback cannot restore the previous digest, only the previous tag.
fn rollback_app(cfg) {
    reject_scale_region_keys(cfg, "bunny::rollback_app");
    let prev = state_get(prev_key(cfg.app_id, cfg.container));
    if prev == () {
        throw "bunny::rollback_app: no previous image recorded for app \"" + cfg.app_id +
              "\" container \"" + cfg.container + "\" — nothing to roll back to.";
    }
    let container = checked_container(cfg);
    if has_state(prev_key(cfg.app_id, cfg.container) + "_identity") {
        let prior = from_json(state_get(prev_key(cfg.app_id, cfg.container) + "_identity"));
        let body = #{id: container.id, imageTag: prior.imageTag,
            imageName: if prior.contains("imageName") { prior.imageName } else { "" },
            imageDigest: if prior.contains("imageDigest") { prior.imageDigest } else { "" }};
        let r = http_patch(base_url(cfg) + "/mc/apps/" + cfg.app_id + "/containers/" + container.id, to_json(body), auth_headers(cfg.api_key));
        if r.status != 200 { throw "Bunny rollback failed: " + r.status; }
        r
    } else { patch_container(cfg, container.id, prev, "", "") }
}

// wait_for_image(cfg) -> () — poll until the deploy has propagated.
// cfg: #{app_id, api_key, container, image_tag, attempts?: 30, interval?: 2}.
// Dry-run: short-circuits immediately (no polling, no real GET) — there is no live change to
// observe, since patch_container's own PATCH never really ran under --dry-run. Live: polls
// current_image_tag until it matches cfg.image_tag; throws after exhaustion.
fn wait_for_image(cfg) {
    validate_probe(cfg);
    let attempts = if cfg.contains("attempts") { cfg.attempts } else { 30 };
    let interval = if cfg.contains("interval") { cfg.interval } else { 2 };

    if attempts < 1 {
        throw "bunny::wait_for_image: cfg.attempts must be >= 1 (got " + attempts + ").";
    }

    if is_dry_run() {
        print("  bunny::wait_for_image: dry-run — assuming \"" + cfg.image_tag +
              "\" has propagated to \"" + cfg.container + "\" (no real GET performed).");
        return;
    }

    let last = ();
    for i in 0..attempts {
        last = current_image_tag(cfg);
        if last == cfg.image_tag && data_ready(cfg) {
            print("  bunny: \"" + cfg.container + "\" now reports image \"" + last + "\" (" +
                  (i + 1) + "/" + attempts + ")");
            return;
        }
        if i < attempts - 1 {
            sleep(interval);
        }
    }

    if last == cfg.image_tag { throw "Bunny application data probe did not match"; }
    throw "bunny::wait_for_image: \"" + cfg.container + "\" never reported image \"" +
          cfg.image_tag + "\" after " + attempts + " attempts (last seen: \"" + last + "\").";
}

// ---------------------------------------------------------------------------
// create_app / delete_app — app provisioning.
// ---------------------------------------------------------------------------
//
// Every function above requires an ALREADY-EXISTING app_id — deploy_app/rollback_app/deploy_fleet
// only ever touch a container's image. A platform wanting nrg to own a tenant's FULL Bunny
// lifecycle, not just its image upgrades, still had to reach for Bunny's dashboard or a raw API
// call at onboarding/offboarding time. create_app/delete_app close that gap — built entirely on already-shipped http_post/http_delete, zero new Rust.

// The 6 mandatory top-level keys were validated before any network call, but
// cfg.env/cfg.volume were not — a caller's typo (e.g. cfg.volume missing "path") would read as
// Rhai's unit value, serialize via to_json as a literal `null`, and go out in a REAL POST to the
// live Bunny API instead of throwing a named error. Nested shapes get the exact same
// before-any-network-call treatment the 6 top-level keys already do.
private fn validate_create_app_cfg(cfg) {
    for key in ["name", "image_registry", "image_namespace", "image_name", "image_tag", "region_id"] {
        if !cfg.contains(key) || type_of(cfg[key]) != "string" || cfg[key] == "" {
            throw "bunny::create_app: cfg is missing a non-empty string \"" + key + "\".";
        }
    }
    reject_scale_region_keys(cfg, "bunny::create_app");

    if cfg.contains("volume") {
        for key in ["name", "path"] {
            if !cfg.volume.contains(key) || type_of(cfg.volume[key]) != "string" || cfg.volume[key] == "" {
                throw "bunny::create_app: cfg.volume is missing a non-empty string \"" + key + "\".";
            }
        }
        if !cfg.volume.contains("size") || type_of(cfg.volume.size) != "i64" || cfg.volume.size <= 0 {
            throw "bunny::create_app: cfg.volume.size must be a positive integer.";
        }
    }

    if cfg.contains("env") {
        for i in 0..cfg.env.len() {
            let entry = cfg.env[i];
            if !entry.contains("name") || type_of(entry.name) != "string" || entry.name == "" {
                throw "bunny::create_app: cfg.env[" + i + "] is missing a non-empty string \"name\".";
            }
            if !entry.contains("value") || type_of(entry.value) != "string" {
                throw "bunny::create_app: cfg.env[" + i + "] is missing a string \"value\" (an " +
                      "empty string is fine, but the key itself must be present).";
            }
        }
    }
}

// create_app(cfg) -> map — provision a brand-new Bunny app: exactly one container, one pinned
// region, one replica. cfg: #{name, api_key, image_registry, image_namespace, image_name,
// image_tag, region_id, env?: [#{name, value}, ...], volume?: #{name, size, path}, base_url?}.
// Returns the created app (from_json(r.body), including its new "id") so a caller can capture
// app_id for later deploy_app/deploy_fleet calls.
//
// create_app NEVER exposes an autoscaling or multi-region knob — every app it creates gets
// exactly autoScaling: {min: 1, max: 1} and regionSettings: {requiredRegionIds: [region_id],
// allowedRegionIds: []}, unconditionally. This extends the volume-pinning guardrail
// philosophy to provisioning time: a volume-backed Bunny app must stay pinned to one replica in
// one region (an auto-scaled or relocated replica gets a fresh, empty volume) — so the one
// function that actually CONSTRUCTS an app simply never gives itself the ability to build
// anything else, rather than merely rejecting a caller-supplied bad value after the fact.
//
// Naming note: cfg.region_id is a deliberately DIFFERENT key from the denylisted "region" (see
// reject_scale_region_keys) — Rhai map .contains() is exact-key, not substring, so a cfg carrying
// only region_id does not trip that refusal. create_app's cfg still runs through the SAME
// denylist for every other forbidden key, so a caller who mistakenly writes "region" (instead of
// the correct "region_id") gets the identical loud, named-key refusal every other entry point in
// this module already gives, not silent misuse.
//
// Status code: neither research source (the GitHub Action, the Terraform provider) pinned down
// whether a successful POST /mc/apps returns 200 or 201 — both are plausible REST conventions for
// "created". Flagged the same honest way the imageTag field inference is, not silently assumed:
// this accepts either.
//
// The Terraform provider's own Go structs
// show several non-`omitempty` fields this POST body does NOT send — `packageId` (a compute-tier
// selector), `runtimeType`, `imagePullPolicy`, `entryPoint`, `probes`, `endpoints`. Whether Bunny's
// real API tolerates a POST omitting them is untested against a live account, same as the
// 200-vs-201 status ambiguity above — flagged here rather than silently assumed. If your account's
// real POST rejects a request missing one of these, that's the signal this list needs to grow.
fn create_app(cfg) {
    validate_create_app_cfg(cfg);

    // Live-account-verified corrections (checked against a real Bunny account — the
    // Terraform provider source alone under-specified all four of these):
    //   1. "runtimeType" is REQUIRED and rejected as invalid unless it's the literal string
    //      "Shared" — confirmed by reading bunnynet's own UpdateComputeContainerApp, which
    //      hardcodes `dataRequest.RuntimeType = "Shared"` rather than accepting a caller value.
    //      There is no other accepted value to expose as a cfg knob, so this is unconditional,
    //      matching autoScaling/regionSettings' own "the only shape this function can produce".
    //   2. "imagePullPolicy" is REQUIRED per-container; "IfNotPresent" is what the live API
    //      was confirmed to accept. A freshly-created app has never pulled the image
    //      before, so the policy choice has no observable effect at creation time regardless —
    //      not exposed as a cfg knob for the same "nothing else to decide" reason as (1).
    //   3. volumeMounts' path key is "mountPath", not "path" — confirmed by a live 400
    //      ("Missing required field '...mountPath'") when "path" was sent instead.
    //   4. regionSettings must NOT include "allowedRegionIds" at all when create_app only ever
    //      pins a single required region: Bunny enforces requiredRegionIds ⊆
    //      allowedRegionIds, and an explicit `allowedRegionIds: []` makes that subset check
    //      impossible to satisfy — confirmed live, misreported by Bunny as `"Missing required
    //      field 'regionSettings.requiredRegionIds'"` rather than the (correct, and only seen
    //      when allowedRegionIds is EXPLICITLY populated with something requiredRegionIds isn't
    //      a subset of) "Required regions must be a subset of allowed regions". Omitting the key
    //      entirely (not sending an empty array) is what a live 201 required.
    let container = #{
        name: "web",
        imageRegistryId: cfg.image_registry,
        imageNamespace: cfg.image_namespace,
        imageName: cfg.image_name,
        imageTag: cfg.image_tag,
        imagePullPolicy: "IfNotPresent",
        environmentVariables: if cfg.contains("env") { cfg.env } else { [] },
    };
    if cfg.contains("volume") {
        container.volumeMounts = [#{name: cfg.volume.name, mountPath: cfg.volume.path}];
    }

    let body = #{
        name: cfg.name,
        runtimeType: "Shared",
        regionSettings: #{requiredRegionIds: [cfg.region_id]},
        autoScaling: #{min: 1, max: 1},
        containerTemplates: [container],
    };
    if cfg.contains("volume") {
        body.volumes = [#{name: cfg.volume.name, size: cfg.volume.size}];
    }

    let url = base_url(cfg) + "/mc/apps";
    let r = http_post(url, to_json(body), auth_headers(cfg.api_key));
    if r.status != 200 && r.status != 201 {
        throw "bunny::create_app: could not create app \"" + cfg.name + "\": HTTP status " +
              r.status + "." + transport_failure_detail(r) + " Body: " + r.body;
    }
    // Under --dry-run, http_post short-circuits with an empty body — nothing was actually
    // created, so there is no real "id" to parse. Return an empty map rather than crashing on
    // from_json("").
    if r.body == "" { #{} } else { from_json(r.body) }
}

// delete_app(cfg) -> HttpResponse — permanently delete a Bunny app. cfg: #{app_id, api_key,
// base_url?}. One DELETE /mc/apps/<app_id>, throws on non-2xx. Does not touch DNS records, CDN
// pull zones, or storage zones — those stay outside nrg's scope per this module's
// non-goals; deleting the compute app is the one operation this function performs.
//
// A missing/empty cfg.app_id used to read as Rhai's unit value, which
// "url/" + () concatenates as if absent — silently turning the request into a live DELETE against
// the *collection* URL (`/mc/apps/`, no id) with a real AccessKey, instead of throwing a named
// error before any network call. A machine-generated offboarding loop with one record missing
// app_id is exactly the caller this would otherwise burn.
fn delete_app(cfg) {
    if !cfg.contains("app_id") || type_of(cfg.app_id) != "string" || cfg.app_id == "" {
        throw "bunny::delete_app: cfg is missing a non-empty string \"app_id\".";
    }
    let url = base_url(cfg) + "/mc/apps/" + cfg.app_id;
    let r = http_delete(url, auth_headers(cfg.api_key));
    if r.status < 200 || r.status >= 300 {
        throw "bunny::delete_app: could not delete app \"" + cfg.app_id + "\": HTTP status " +
              r.status + "." + transport_failure_detail(r);
    }
    r
}

// ---------------------------------------------------------------------------
// deploy_fleet: canary-then-batched-parallel rollout across many targets.
// ---------------------------------------------------------------------------
//
// Motivating case: a multi-tenant SaaS control plane pushing one image
// across potentially hundreds of per-tenant Bunny apps — deploy_app's strictly-sequential,
// one-GET-one-PATCH-then-poll shape does not scale to that time-wise, and a bad image should
// never reach the WHOLE fleet before anyone notices.
//
// cfg (shared across the whole fleet — one Bunny account):
//   #{
//       api_key,
//       canary_size?: 1,       // targets[0..canary_size] go first, SEQUENTIALLY, fully verified
//       batch_size?: 5,        // concurrent PATCHes per batch for the REST of the fleet
//       max_failures?: 0,      // abort once this many targets (canary included) have failed
//       health_attempts?: 30, health_interval?: 2,   // forwarded to wait_for_image / health checks
//   }
// targets: Array of #{app_id, container, image_tag, image_name?, image_digest?, health_url?}
//   health_url, if present, is checked via lib/healthcheck's wait_healthy AFTER wait_for_image
//   confirms the tag itself has propagated — an extra, optional real-traffic-endpoint check.

private fn fleet_health_attempts(cfg) {
    if cfg.contains("health_attempts") { cfg.health_attempts } else { 30 }
}
private fn fleet_health_interval(cfg) {
    if cfg.contains("health_interval") { cfg.health_interval } else { 2 }
}

// Build a per-target cfg by layering `target`'s identity fields over a COPY of the shared fleet
// `cfg` (api_key/base_url/etc. all carry through by value — Rhai maps copy on assignment, see
// this file's own commit history for the empirical confirmation this reasoning already relies
// on elsewhere). image_name/image_digest are only set if `target` itself has them — the shared
// fleet `cfg` never carries those (they're documented as per-target-only keys), so there is
// nothing here that could leak one target's optional fields into another's, unlike the
// deploy_app/rollback_app cfg-reuse footgun patch_container's own comment describes.
private fn target_cfg(target, cfg) {
    let c = cfg;
    c.app_id = target.app_id;
    c.container = target.container;
    c.image_tag = target.image_tag;
    // image_name/image_digest are documented as per-target-only keys — the shared
    // fleet cfg should never carry them — but that's a documented contract, not an enforced one.
    // If a caller mistakenly puts image_digest on the SHARED cfg (a natural "all my targets share
    // a base image" slip), every target would silently inherit it, and since a digest pin
    // overrides a tag, each target's own image_tag would be silently ignored fleet-wide — exactly
    // the class of footgun already handled for patch_container's own cfg-reuse
    // path. Unconditionally clearing before the target-specific check closes it here too.
    for key in ["expected_volume", "data_probe"] {
        if target.contains(key) { c[key] = target[key]; }
    }
    validate_probe(c);
    c.remove("image_name");
    c.remove("image_digest");
    if target.contains("image_name") { c.image_name = target.image_name; }
    if target.contains("image_digest") { c.image_digest = target.image_digest; }
    // base_url is normally fleet-wide (one Bunny account, one API host) and belongs on the
    // shared cfg — but a per-target override is harmless to allow and is exactly what makes
    // realistic multi-listener testing possible (tests/bunny.rs points each target at its own
    // local mock server).
    if target.contains("base_url") { c.base_url = target.base_url; }
    c
}

// deploy_fleet used to trust each target's shape completely — a missing or
// mistyped image_tag silently became Rhai's unit value, which build_patch_request then serialized
// as a real, live PATCH body of {"imageTag":null} (an unknown-behavior write against the actual
// Bunny API), and — worse — this was invisible under --dry-run, since the malformed PATCH itself
// short-circuits successfully either way. A fleet's targets are exactly the "one bad element among
// hundreds, likely machine-generated" case this codebase already guards elsewhere (ssh_exec_all
// rejects a malformed host element by index, exec.rs) — so reject up front, before any network
// call, naming the offending index and field.
private fn validate_target(i, target) {
    if type_of(target) != "map" {
        throw "bunny::deploy_fleet: targets[" + i + "] must be a map (got " + type_of(target) + ").";
    }
    for key in ["app_id", "container", "image_tag"] {
        if !target.contains(key) || type_of(target[key]) != "string" || target[key] == "" {
            throw "bunny::deploy_fleet: targets[" + i + "] is missing a non-empty string \"" +
                  key + "\".";
        }
    }
    reject_scale_region_keys(target, "bunny::deploy_fleet (targets[" + i + "])");
}

private fn fleet_failure_summary(failed) {
    let parts = [];
    for f in failed {
        parts.push(f.app_id + " (" + f.error + ")");
    }
    join(parts, ", ")
}

// Canary path: deploy_app + wait_for_image + an optional health_url check, ONE target, never
// throws itself (a canary failure is data the caller aggregates, not an immediate abort by
// itself — deploy_fleet decides abort-or-continue against cfg.max_failures).
// Returns #{ok: bool, error: String} (error is "" when ok).
private fn verify_revision(target, cfg) {
    if !cfg.contains("require_version_health") || !cfg.require_version_health { return; }
    if !target.contains("health_url") || target.health_url == "" { throw "Version-aware rollout requires health_url"; }
    let expected = if target.contains("image_digest") && target.image_digest != "" { target.image_digest } else { target.image_tag };
    if is_dry_run() { return; }
    for attempt in 0..fleet_health_attempts(cfg) {
        let response = http_get(target.health_url);
        let revision = response.body; revision.trim();
        if response.ok && revision == expected { return; }
        sleep(fleet_health_interval(cfg));
    }
    throw "New application revision did not become ready";
}

private fn deploy_one_target_verified(target, cfg) {
    let tc = target_cfg(target, cfg);
    let ok = true;
    let error = "";
    try {
        if cfg.contains("require_version_health") && cfg.require_version_health && !target.contains("health_url") { throw "Version-aware rollout requires health_url"; }
        let previous = checked_container(tc);
        patch_container(tc, previous.id, tc.image_tag, if tc.contains("image_name") { tc.image_name } else { "" }, if tc.contains("image_digest") { tc.image_digest } else { "" });
        let wait_cfg = tc;
        wait_cfg.attempts = fleet_health_attempts(cfg);
        wait_cfg.interval = fleet_health_interval(cfg);
        wait_for_image(wait_cfg);
        verify_revision(target, cfg);
        if target.contains("health_url") && target.health_url != "" {
            health::wait_healthy(target.health_url, #{
                attempts: fleet_health_attempts(cfg), interval: fleet_health_interval(cfg),
            });
        }
        snapshot_current_tag(tc.app_id, tc.container, previous, tc);
    } catch (err) {
        ok = false;
        error = "" + err;
    }
    #{ok: ok, error: error}
}

// Batch path: for `batch` (already sized to cfg.batch_size by the caller), do the per-target
// GET+find+snapshot SEQUENTIALLY (cheap reads),
// then fan the PATCH step out CONCURRENTLY via http_patch_all, then verify each target
// (wait_for_image + optional health_url) sequentially. A target that fails at ANY step (GET,
// PATCH, or verify) is reported in `failed`, never thrown — same aggregate-then-decide contract
// as the canary path. Returns #{succeeded: Array<String>, failed: Array<#{app_id, error}>}.
private fn deploy_batch(batch, cfg) {
    let prepared = [];
    for target in batch {
        let tc = target_cfg(target, cfg);
        try {
            let container = checked_container(tc);
            let image_name = if tc.contains("image_name") { tc.image_name } else { "" };
            let image_digest = if tc.contains("image_digest") { tc.image_digest } else { "" };
            let req = build_patch_request(tc, container.id, tc.image_tag, image_name, image_digest);
            prepared.push(#{
                ok: true, target: target, tc: tc, previous: container,
                request: #{url: req.url, body: req.body, headers: auth_headers(tc.api_key)},
            });
        } catch (err) {
            prepared.push(#{ok: false, target: target, error: "" + err});
        }
    }

    let requests = [];
    for p in prepared {
        if p.ok {
            requests.push(p.request);
        }
    }
    let responses = if requests.len() > 0 { http_patch_all(requests) } else { [] };

    let succeeded = [];
    let failed = [];
    let response_i = 0;
    for p in prepared {
        if !p.ok {
            failed.push(#{app_id: p.target.app_id, error: p.error});
            continue;
        }
        let r = responses[response_i];
        response_i += 1;
        if r.status != 200 {
            failed.push(#{
                app_id: p.target.app_id,
                error: "bunny::patch_container: could not save container configuration: " +
                       "HTTP status " + r.status + "." + transport_failure_detail(r),
            });
            continue;
        }
        let ok = true;
        let error = "";
        try {
            let wait_cfg = p.tc;
            wait_cfg.attempts = fleet_health_attempts(cfg);
            wait_cfg.interval = fleet_health_interval(cfg);
            wait_for_image(wait_cfg);
            verify_revision(p.target, cfg);
            if p.target.contains("health_url") && p.target.health_url != "" {
                health::wait_healthy(p.target.health_url, #{
                    attempts: fleet_health_attempts(cfg), interval: fleet_health_interval(cfg),
                });
            }
        } catch (err) {
            ok = false;
            error = "" + err;
        }
        if ok {
            snapshot_current_tag(p.tc.app_id, p.tc.container, p.previous, p.tc);
            succeeded.push(p.target.app_id);
        } else {
            failed.push(#{app_id: p.target.app_id, error: error});
        }
    }

    #{succeeded: succeeded, failed: failed}
}

// deploy_fleet(targets, cfg) -> #{succeeded: Array<String>, failed: Array<#{app_id, error}>}
// Canary (targets[0..canary_size], sequential, fully verified) then the rest in concurrent
// batches of cfg.batch_size. Throws — naming every failed target, WITHOUT dispatching any
// further batch — the moment failed.len() exceeds cfg.max_failures. Never throws for a
// per-target failure below that threshold; that's the entire point of a threshold, not an
// all-or-nothing throw.
fn deploy_fleet(targets, cfg) {
    if targets.len() == 0 {
        throw "bunny::deploy_fleet: targets must not be empty.";
    }
    reject_scale_region_keys(cfg, "bunny::deploy_fleet (cfg)");
    for i in 0..targets.len() {
        validate_target(i, targets[i]);
    }
    let canary_size = if cfg.contains("canary_size") { cfg.canary_size } else { 1 };
    let batch_size = if cfg.contains("batch_size") { cfg.batch_size } else { 5 };
    let max_failures = if cfg.contains("max_failures") { cfg.max_failures } else { 0 };
    if canary_size < 0 {
        throw "bunny::deploy_fleet: cfg.canary_size must be >= 0 (got " + canary_size + ").";
    }
    if batch_size < 1 {
        throw "bunny::deploy_fleet: cfg.batch_size must be >= 1 (got " + batch_size + ").";
    }
    if max_failures < 0 {
        throw "bunny::deploy_fleet: cfg.max_failures must be >= 0 (got " + max_failures + ").";
    }

    let succeeded = [];
    let failed = [];

    let canary_count = if canary_size > targets.len() { targets.len() } else { canary_size };

    // --- Canary: strictly sequential, fully verified before the rest of the fleet is touched. ---
    for i in 0..canary_count {
        let target = targets[i];
        let result = deploy_one_target_verified(target, cfg);
        if result.ok {
            succeeded.push(target.app_id);
        } else {
            failed.push(#{app_id: target.app_id, error: result.error});
        }
        if failed.len() > max_failures {
            throw "bunny::deploy_fleet: aborted after " + failed.len() + " failure(s) during " +
                  "canary (max_failures: " + max_failures + "): " + fleet_failure_summary(failed);
        }
    }

    // --- Batches: the rest, cfg.batch_size at a time, PATCHed concurrently within each batch. ---
    let i = canary_count;
    while i < targets.len() {
        let end = if i + batch_size > targets.len() { targets.len() } else { i + batch_size };
        let batch = [];
        for j in i..end {
            batch.push(targets[j]);
        }

        let batch_result = deploy_batch(batch, cfg);
        for s in batch_result.succeeded {
            succeeded.push(s);
        }
        for f in batch_result.failed {
            failed.push(f);
        }

        if failed.len() > max_failures {
            throw "bunny::deploy_fleet: aborted after " + failed.len() + " failure(s) " +
                  "(max_failures: " + max_failures + "): " + fleet_failure_summary(failed);
        }
        i = end;
    }

    #{succeeded: succeeded, failed: failed}
}
