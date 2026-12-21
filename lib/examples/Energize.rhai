// Energize.rhai — Rails deployment example.
//
// A single file that defines your entire
// deployment workflow. Run with: nrg exec
//
// Customize the variables below, add your hosts, and you have a production
// deployment pipeline.
//
// PORT NOTE (Starlark -> Rhai):
//   - `load("lib/x.star", "fn")` becomes `import "std/x" as x;` + `x::fn(...)`.
//   - Keyword args become a single config map: deploy(hosts, image, service, #{...}).
//   - Pass secret("X") directly in app envs to save a reference for rollback.
//     Use reveal() only when composing a string. Protect state containing such strings.
//     Pass the raw Secret to registry_login for streaming via --password-stdin.

import "std/runtime" as rt;
import "std/deploy" as deploy;
import "std/registry" as registry;
import "std/recipe" as recipe;

// Auto-detect container runtime (Docker, Podman, OrbStack, nerdctl).
rt::set_runtime("auto");

// ---------------------------------------------------------------------------
// Configuration
// ---------------------------------------------------------------------------

let SERVICE    = "myapp";
let IMAGE      = "ghcr.io/myorg/myapp";
let VERSION    = env_or("DEPLOY_TAG", "latest");
let FULL_IMAGE = IMAGE + ":" + VERSION;

let WEB_HOSTS = [
    "deploy@10.0.0.1",
    "deploy@10.0.0.2",
];

// Replace the private IP here and in both port mappings below.
let DB_HOST = "deploy@10.0.0.3";

let REGISTRY_SERVER   = "ghcr.io";
let REGISTRY_USER     = env_or("REGISTRY_USER", "deploy");
let REGISTRY_PASSWORD = secret("REGISTRY_PASSWORD");

// ---------------------------------------------------------------------------
// Deploy
// ---------------------------------------------------------------------------

// 1. Authenticate with the registry everywhere (the Secret streams to --password-stdin).
print("==> Registry login");
registry::registry_login("local", REGISTRY_SERVER, REGISTRY_USER, REGISTRY_PASSWORD);
registry::registry_login_all(WEB_HOSTS, REGISTRY_SERVER, REGISTRY_USER, REGISTRY_PASSWORD);

// 2. Ensure accessories are running.
print("\n==> Accessories");
deploy::accessory_run(DB_HOST, SERVICE + "-db", "postgres:16", #{
    ports:   #{ "10.0.0.3:5432": "5432" },
    envs:    #{
        "POSTGRES_DB":       SERVICE + "_production",
        "POSTGRES_USER":     SERVICE,
        "POSTGRES_PASSWORD": reveal(secret("DB_PASSWORD")),
    },
    volumes: #{ "myapp-db-data": "/var/lib/postgresql/data" },
});

deploy::accessory_run(DB_HOST, SERVICE + "-redis", "redis:7", #{
    ports:   #{ "10.0.0.3:6379": "6379" },
    volumes: #{ "myapp-redis-data": "/data" },
});

// 3. Deploy behind Caddy. Each host switches after its readiness check.
//    The default rollout keeps old containers through the final checks.
//    After the run, use nrg status <service> --check to inspect the fleet.
//    DB_HOST here is "deploy@10.0.0.3" — take the hostname part for the URLs. The DB password is
//    a Secret; reveal() it AND url_encode() it so a password containing @ / : / # can't corrupt
//    the postgres:// connection string. Redaction matches a registered secret as a SUBSTRING, so
//    the encoded password ("p%40ssw0rd%231") would not match the registered plaintext — which is
//    why url_encode() registers the ENCODED form for redaction too.
let DB_PASSWORD = url_encode(reveal(secret("DB_PASSWORD")));
let DB_HOSTNAME = recipe::db_hostname(DB_HOST);
deploy::deploy(WEB_HOSTS, FULL_IMAGE, SERVICE, #{
    domain: "myapp.example.com",
    container_port: 3000,
    envs: #{
        "DATABASE_URL":     "postgres://" + SERVICE + ":" + DB_PASSWORD + "@" + DB_HOSTNAME + ":5432/" + SERVICE + "_production",
        "REDIS_URL":        "redis://" + DB_HOSTNAME + ":6379/0",
        "RAILS_ENV":        "production",
        "SECRET_KEY_BASE":  secret("SECRET_KEY_BASE"),
    },
    health_path: "/up",
    // Migrations run ONCE in a throwaway container built on the NEW image (not an exec into the
    // old one), before any traffic switches; a failure aborts and unwinds the fleet.
    pre_deploy: "bin/rails db:migrate",
});

print("\nDone! " + SERVICE + " " + VERSION + " is live.");
