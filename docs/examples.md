---
title: Recipes
parent: Guides
nav_order: 7
---

# Recipes

Ready-made starting points for common apps and tasks. Copy one, change the names, run it with `--dry-run`.

## Starter templates

`nrg init --template <name>` writes a complete `Energize.rhai` into the current directory.

| Template | What it deploys | Port | Health path | Stdlib modules |
| --- | --- | --- | --- | --- |
| `release` | A versioned directory on one host, with rollback | 8080 | `/health` | `std/release` |
| `rails` | A Rails container, rolling, with Postgres and Redis | 3000 | `/up` | `std/recipe` |
| `django` | A Django container, with Postgres and Redis | 8000 | `/health/` | `std/recipe` |
| `nextjs` | A Next.js container (Postgres only if `DATABASE_URL` is set) | 3000 | `/api/health` | `std/recipe` |
| `phoenix` | A Phoenix container, with Postgres | 4000 | `/health` | `std/recipe` |
| `laravel` | A Laravel container, with MySQL and Redis | 8000 (HTTP) | `/up` | `std/recipe` |
| `onrush` | [Onrush with persistent SQLite on one host](#onrush-in-containers) | 4321 | `/health` | `std/recipe` |

Before deploying, replace the hosts, image repository and domain. The database accessory examples use `10.0.0.3` for the database server’s private interface. Replace it with an address on that server that only the intended clients can reach. The web containers need database and Redis addresses reachable from their own network. An SSH alias on your laptop may resolve differently there. Restrict access to the [published ports](https://docs.docker.com/engine/network/port-publishing/).

If your installed template uses a bare port such as `"5432": "5432"`, add the private address as shown below. Set `domain` to your public hostname for Caddy to request a certificate.

The framework templates call `recipe::standard_deploy`. This diagram shows a typical container deployment with accessories and a migration. The exact steps depend on the options you supply.

```mermaid
flowchart TD
    A[Log in to the registry<br/>on your machine and each web host] --> B[Start accessories<br/>on the db host]
    B --> C[Build the image from ./Dockerfile]
    C --> D[Push the image]
    D --> E[Pull the image on each web host]
    E --> F[Run pre_deploy once<br/>on the first web host]
    F --> P[Make sure Caddy runs<br/>on each web host]
    P --> G[Per host: start the new container]
    G --> H[Per host: wait for the health check]
    H --> I[Per host: point Caddy at the new container]
    I --> J[Finish configured checks]
    J --> K[Commit the release]
    K --> L[Promote candidates and retire old containers]
```

During a failed rollout, nrg tries to put the old containers back. Registry logins and accessory changes are outside that rollback. See [recovery limits](safety.md#known-limits). The `release` template is for [directory releases](directory-releases.md) instead.

## Production rollout

Use this task when CI has already pushed a versioned image. It deploys to `web1` first. If the canary passes, `web2` and `web3` switch together. All three hosts commit together, so a failed final check can still send the canary back to the previous version.

Prepare [the hosts and registry](deploy.md#before-the-first-deploy). Replace the aliases, repository and domain. Each host needs the following.

- A Docker pull that reports the manifest digest for the tag.
- A local endpoint on port 9100 that prints the routed app’s error fraction as one number, for example `0.003`. Replace the URL with your own metric source.
- A valid certificate for `shop.example.com` on Caddy and a fast, read-only `/up` endpoint. The final request uses `--resolve` to reach Caddy on this host even behind a load balancer.

Save this as `Energize.rhai`. Set [`DATABASE_URL`](secrets.md) for the production destination. For optional notifications, supply `NRG_SECRET_DEPLOY_WEBHOOK` in the controller environment.

```rhai
import "std/deploy" as deploy;

fn ship(tag) {
    deploy::deploy(["web1", "web2", "web3"], "ghcr.io/acme/shop:" + tag, "shop", #{
        skip_build: true, skip_push: true, pin_digest: true,
        domain: "shop.example.com", container_port: 3000,
        envs: #{ DATABASE_URL: secret("DATABASE_URL") },
        health_path: "/up", health_consecutive: 2,
        canary: 1, batch_size: 2, parallelism: 2,
        metric: #{
            command: "curl -fsS --max-time 3 http://127.0.0.1:9100/shop_error_rate",
            min: 0, max: 0.02, samples: 3, interval: 5, failures: 2
        },
        verification: #{
            command: "curl -fsS --max-time 3 --resolve shop.example.com:443:127.0.0.1 https://shop.example.com/up",
            duration: 180, interval: 30, failures: 2
        }
    });
}
```

Preview the exact task. Resolve any probe warnings before the live run.

```sh
nrg validate ship v42 --dest production
nrg run ship v42 --dest production --dry-run --json
```

The controller pins the tag to the digest reported by the first host during the live run. In each batch, two consecutive readings outside the inclusive 0–2% range on one host trigger rollback. A missing or invalid reading fails immediately. After both batches pass, [final verification](deploy.md#final-verification) runs six rounds over three minutes. Two consecutive nonzero exits on the same host trigger rollback. Lost SSH or a missed deadline fails immediately. Verification ends at commit.

```sh
nrg run ship v42 --dest production
nrg status shop --check --dest production
nrg history shop --dest production
```

Once two snapshots exist, compare them with `nrg diff shop --dest production`. To investigate a failure, open `nrg dashboard shop --alerts --dest production` and follow [Recovery](recovery.md). Preview a return to the previous release with `nrg rollback shop --dest production --dry-run`.

If you need to keep completed batches, use the [resumable variant](deploy.md#resumable-batches). Pass a digest directly or use an immutable tag, remove `pin_digest` and choose a unique `resume_id`. The three-minute window then runs once per batch.

## Rails in containers

```bash
nrg init --template rails
```

The file is long because of comments. This is the working part, with the running example filled in (`nrg init` writes `myapp` names and `deploy@...` hosts, which you replace):

```rhai
import "std/recipe" as recipe;

let SERVICE = "shop";
let DB_HOST = "db1";

recipe::standard_deploy(#{
    service:           SERVICE,
    image_repo:        "ghcr.io/acme/shop",
    registry:          "ghcr.io",
    registry_user:     env_or("REGISTRY_USER", "deploy"),
    registry_password: secret("REGISTRY_PASSWORD"),
    web_hosts:         ["web1", "web2"],
    db_host:           DB_HOST,
    domain:            "shop.example.com",
    port:              3000,
    health_path:       "/up",
    envs: #{
        "RAILS_ENV":       "production",
        "DATABASE_URL":    secret("DATABASE_URL"),
        "SECRET_KEY_BASE": secret("SECRET_KEY_BASE"),
    },
    pre_deploy: "bin/rails db:migrate",
    accessories: [
        #{ name: SERVICE + "-db", image: "postgres:16",
           ports: #{ "10.0.0.3:5432": "5432" },
           envs: #{ "POSTGRES_DB": SERVICE + "_production", "POSTGRES_USER": SERVICE,
                    "POSTGRES_PASSWORD": reveal(secret("DB_PASSWORD")) },
           volumes: #{ "shop-db-data": "/var/lib/postgresql/data" } },
    ],
});
```

`pre_deploy` runs once, in a throwaway container started from the new image on the first web host. It runs before any traffic moves, and if it fails the deploy stops.

Set `DATABASE_URL` to the database you provisioned, using the same user, password and database name. Starting the database container does not guarantee it is ready for migrations. The full template also adds `RAILS_LOG_TO_STDOUT`, `RAILS_SERVE_STATIC_FILES`, `REDIS_URL` and a Redis accessory.

What the file expects:

| Name | Kind | Used for |
| --- | --- | --- |
| `REGISTRY_PASSWORD` | secret | Logging in to the registry |
| `DATABASE_URL` | secret | Rails database connection |
| `SECRET_KEY_BASE` | secret | Rails session signing |
| `DB_PASSWORD` | secret | The Postgres accessory |
| `DEPLOY_TAG` | environment variable | The image tag to deploy, for example a git SHA |

Secrets come from `NRG_SECRET_<NAME>` environment variables or from `.energize/secrets`. See [Secrets](secrets.md). Every secret must be at least 6 characters long, or nrg stops with `secret 'REGISTRY_PASSWORD' is too short`. `REGISTRY_USER` is optional and defaults to `deploy`. `DEPLOY_TAG` defaults to `latest`.

By default nrg builds `ghcr.io/acme/shop:<DEPLOY_TAG>` from `./Dockerfile` on your machine and pushes it. If your CI already builds and pushes the image, add `skip_build: true, skip_push: true,` to the settings.

Preview the deploy. The file has no functions, so you run it with `nrg exec`:

```bash
DEPLOY_TAG=v42 nrg exec --dry-run
```

```text
[nrg] container runtime: docker (docker)
==> Deploying shop v42

--- Registry Login ---

--- Accessories ---
  starting accessory shop-db on db1
==> Deploying shop v42 to 2 host(s)
...
--- Build ---

--- Push ---

--- Pull ---

--- Pre-deploy (new-image release task) on web1 ---
    bin/rails db:migrate

--- Proxy ---

--- Deploy (fleet-atomic) ---

  [web1]
    starting shop-web-v42-<auto> on port <auto>
    waiting for health...
  health check passed on web1 (1/30, 1/1 consecutive)
    switching traffic -> localhost:<auto>
...
shop v42 is live.
```

A dry run still reads from your hosts. It does not change anything. See [Dry run](dry-run.md) and [Deploying containers](deploy.md).

The other container templates differ in these ways:

- Django: port 8000, health path `/health/`. Secrets: `REGISTRY_PASSWORD`, `DATABASE_URL`, `DJANGO_SECRET_KEY`, `DB_PASSWORD`. Run `collectstatic` in the image build or write to shared storage. Files written only to a migration container disappear when it exits.
- Next.js: port 3000, health path `/api/health`. The only secret is `REGISTRY_PASSWORD`. If the `DATABASE_URL` environment variable is set, the template also starts a Postgres accessory (and needs `DB_PASSWORD`). The Prisma `pre_deploy` line is commented out; turn it on if you use Prisma.
- Phoenix: port 4000, health path `/health`. Secrets: `REGISTRY_PASSWORD`, `DATABASE_URL`, `SECRET_KEY_BASE`, `DB_PASSWORD`. `pre_deploy` is `bin/migrate`. It has no Redis accessory.
- [Onrush](#onrush-in-containers) checks `/health` on port 4321 and uses `REGISTRY_PASSWORD` and `SECRET_KEY_BASE`. It keeps SQLite on one host.
- Laravel: port 8000, health path `/up`. Secrets: `REGISTRY_PASSWORD`, `APP_KEY`, `DATABASE_URL`, `DB_PASSWORD`, `DB_ROOT_PASSWORD`. The database is MySQL. Use an HTTP server such as Octane for the health check. PHP-FPM alone speaks FastCGI. Build caches in the web container with its runtime environment, since the migration container is temporary.

Check the environment variables your app reads before deploying. For Django, set `ALLOWED_HOSTS = os.environ["ALLOWED_HOSTS"].split(",")` in your production settings after importing `os`. Supply the app domain and `localhost` for the health check. For [Laravel's default database configuration](https://github.com/laravel/laravel/blob/12.x/config/database.php), set `DB_CONNECTION` to `mysql` and pass the `DATABASE_URL` secret as `DB_URL`. If you generated either starter with 0.4.0, update its `envs` map accordingly.

## Onrush in containers

Use this starter from the root of an app created with `rush new`. It uses the generated Dockerfile. For a service running directly on the host, see [Onrush with systemd](directory-releases.md#onrush-with-systemd). Both options require [nrg 0.6.1](releases/v0.6.1.md) or newer.

```sh
nrg init --template onrush
```

1. Build the app once if needed and commit `Cargo.lock`. The Dockerfile uses a locked release build. Add `.nrg-key` to `.gitignore` before creating secrets. Add both `.nrg-key` and `.energize/` to `.dockerignore` to keep them out of the build context.
2. In `Energize.rhai`, replace `SERVICE`, `DOMAIN`, `image_repo` and `web_hosts`. Use a bare domain such as `shop.example.com`. The starter derives the public origin `RUSH_HOST=https://shop.example.com` from it. Follow the [host setup guide](deploy.md#before-the-first-deploy).
3. Set `REGISTRY_USER` and supply [secrets](secrets.md) named `REGISTRY_PASSWORD` and `SECRET_KEY_BASE`. Reuse an existing app’s signing key. For a new app, after `nrg secrets init`, run `rush gen secret | nrg secrets encrypt SECRET_KEY_BASE` once.

Choose a unique image tag. Preview the plan before running the live command.

```sh
export DEPLOY_TAG=v42
nrg exec --dry-run
nrg exec
nrg status myapp --check
```

Use your service name in the last command. The container runs with `RUSH_ENV=production` and listens on `0.0.0.0:4321` inside the container. nrg publishes a loopback port on the host and waits for HTTP 200 on `/health` before switching Caddy.

**SQLite** uses `sqlite:/data/myapp.db` on the named volume `myapp-data`. Both names follow `SERVICE`. Keep the service name and host stable. Moving to a different host or changing the volume name can start an empty database. Back up existing data and keep schema changes compatible with overlapping old and new processes. A container rollback leaves the database in place.

**PostgreSQL** requires an image built with PostgreSQL support and a database reachable from the container. Remove the SQLite volume and set the application’s `"DATABASE_URL"` entry to `secret("DATABASE_URL")`. For managed migrations, include the migration files in the runtime image. With the generated app entrypoint, `pre_deploy: "db migrate"` runs the [migration](deploy.md#database-migrations) once against PostgreSQL. The temporary migration container does not mount the SQLite volume.

## Small recipes

Put these in an `Energize.rhai` and run them with `nrg run <function>`. Inside a function, write `global::HOSTS` to read a top-level constant.

```rhai
import "std/notify" as notify;
import "std/registry" as registry;
import "std/caddy" as caddy;

const HOSTS = ["web1", "web2"];
```

**Run a command on every host.** `ssh_exec_all` runs on all hosts at once and returns one result per host.

```rhai
fn uptime() {
    for r in ssh_exec_all(global::HOSTS, "uptime") {
        let out = r.stdout;
        out.trim();
        print(r.host + ": " + out);
    }
}
```

```bash
nrg run uptime
```

A dry run does not run `ssh_exec_all`, so `nrg run uptime --dry-run` prints `web1: ` and `web2: ` with nothing after them. Run it without `--dry-run` to see the real output, for example `web1: 10:00:00 up 5 days, ...`.

In Rhai, `trim()` changes the string in place, so the recipe copies `r.stdout` to `out` first and prints `out`.

**Restart a service on web1, then web2.** A plain loop goes one host at a time. `wait_healthy_on_host` asks the host itself for `/up`, retries (30 tries, 2 seconds apart by default) and throws if it never answers, so the loop stops before web2 is touched.

```rhai
import "std/healthcheck" as health;

fn restart() {
    for host in global::HOSTS {
        ssh_step(host, "Restart shop", "sudo -n systemctl restart shop");
        health::wait_healthy_on_host(host, 3000, #{ path: "/up" });
    }
}
```

`ssh_step` throws if the restart fails. If you use `ssh_exec` instead, check the returned `.ok` yourself.

**Tell Slack after a deploy.** The webhook URL is a secret, so nrg hides it in the plan.

```rhai
fn announce() {
    notify::slack(secret("SLACK_WEBHOOK_URL"), "shop is live on " + global::HOSTS.len() + " hosts");
}
```

```text
PLAN (dry run — no changes made):
  check   -    [assumed ok] POST *** [planned; execution-unverified]
```

A dry run never sends the message. In a container deploy you can call it from a `hook_post_deploy(service, image, hosts)` function in the same file.

**Log in to a registry on every host.** The password goes to `docker login` through stdin, not on the command line.

```rhai
fn login() {
    registry::registry_login_all(global::HOSTS, "ghcr.io", "deploy", secret("REGISTRY_PASSWORD"));
}
```

**Turn maintenance mode on and off.** This changes the Caddy route for `shop` on web1 to a fixed 503 page. The route must already exist from a container deploy. To turn it off, you must say where traffic goes back to. A container deploy saves that address as `shop.target.<host>`, so read it back with `state_get`.

```rhai
fn maintenance_on() {
    if !has_state("shop.target.web1") { throw "deploy shop first"; }
    caddy::proxy_maintenance("web1", "shop", true, #{ message: "Back soon." });
}
fn maintenance_off() {
    if !has_state("shop.target.web1") { throw "deploy shop first"; }
    caddy::proxy_maintenance("web1", "shop", false, #{
        target: state_get("shop.target.web1"),
        health_path: "/up",
    });
}
```

Run `maintenance_off` after a real deploy; without saved state there is no address to restore, so the guard stops with `deploy shop first`. `health_path` puts back the health check the deploy set up.

**Staging and production from one file.** `--dest` gives each environment its own state and its own secrets file (`.energize/secrets.staging`). Inside the script, `nrg_dest()` tells you which one is active.

```rhai
fn domain() {
    let name = if nrg_dest() == "staging" { "staging.shop.example.com" } else { "shop.example.com" };
    print("deploying to " + name);
}
```

```bash
nrg run domain --dest staging
```

```text
[nrg] destination: staging
deploying to staging.shop.example.com
```

For `nrg rollback`, use the same `--dest` as the deploy you are undoing.

## Next

- [Deploying containers](deploy.md)
- [Directory releases](directory-releases.md)
- [Standard library](stdlib.md)
