---
title: Directory releases
parent: Guides
nav_order: 3
---

# Directory releases

Deploy a build directory, binary or tarball to one host at a time. Switch a symlink and run your own activation command, or [restart a systemd unit](#systemd). The link changes atomically. The application may need time to restart and become ready.

See [Choosing a deployment mode](guides.md#choosing-a-deployment-mode) if you need to keep an old container serving traffic during startup.

## A first deploy

Create a script from the `release` template:

```sh
nrg init --template release
```

Edit the generated `Energize.rhai` so it points at your app. This version deploys `shop` to `/srv/shop` on `deploy@web1`:

```rhai
import "std/release" as release;

fn config() {
    #{
        prepare: "cp -R /srv/staged/shop/. .",
        activate: "sudo -n systemctl restart shop",
        health: "curl --fail --silent --show-error http://127.0.0.1:8080/health",
        deactivate: "sudo -n systemctl stop shop",
        timeout_secs: 120
    }
}
fn deploy(version) {
    release::deploy("deploy@web1", "/srv/shop", version, config());
}
fn rollback(version) {
    release::rollback("deploy@web1", "/srv/shop", version, config());
}
```

Before a live run, place your build in `/srv/staged/shop` on the host. Give the deploy user write access to `/srv/shop` and permission to restart and stop the service with `sudo -n`. Configure the service to run from `/srv/shop/current` and expose `/health` on port 8080. The sample health command checks once, so add retries if your app takes time to start.

Look at the plan first:

```sh
nrg run deploy v1 --dry-run
```

```text
PLAN (dry run — no changes made):
  ssh     deploy@web1  Prepare release root: mkdir -p '/srv/shop/releases' ...
  lock    deploy@web1  mkdir /srv/shop/.nrg-release-lock (owned deploy lock) ...
  ssh     deploy@web1  Create immutable release directory: mkdir '/srv/shop/releases/v1' ...
  ssh     deploy@web1  Prepare release: cp -R /srv/staged/shop/. . ...
  rollback -           register compensation ...
  ssh     deploy@web1  Switch current release: ... ln -s ... mv -fT ...
  ssh     deploy@web1  Activate release: sudo -n systemctl restart shop ...
  ssh     deploy@web1  Check release: curl --fail --silent --show-error http://127.0.0.1:8080/health ...
  lock    deploy@web1  rmdir /srv/shop/.nrg-release-lock (owned deploy lock) ...
9 action(s), 1 host(s). 0 executed.
...
```

The `rollback - register compensation` line is where nrg records how to undo the switch if a later step fails. It is not a command that runs on the host.

In a dry run, `std/release` does not read anything from the host. It cannot see the current release, so it cannot tell whether `v1` already exists or whether `current` is a symlink. Run `nrg run deploy v1` without the flag to deploy for real.

## How it works

Every deploy creates a new directory, `releases/<version>`. nrg runs your `prepare` command inside it, then points the `current` symlink at it. Your service always runs from `/srv/shop/current`.

```mermaid
flowchart LR
    root["/srv/shop"] --> releases["releases/"]
    root --> current["current (symlink)"]
    releases --> v1["releases/v1"]
    releases --> v2["releases/v2"]
    current -->|points to| v2
    current -.->|rollback points back| v1
```

- A release directory is created once and never rebuilt. Deploying a version that already exists fails.
- `current` is replaced in one atomic step, so nothing ever sees a half-switched link.
- While a deploy or rollback runs, the lock directory `.nrg-release-lock` blocks a second one on the same host. If a crash leaves it behind, see [release lock recovery](safety.md#release-lock). `nrg lock` only manages container deploy locks.
- Use a nonempty version containing ASCII letters, digits, `.`, `_` and `-`. The names `.` and `..` are reserved. The root must be an absolute path without a trailing slash, such as `/srv/shop`.
- An existing `/srv/shop/current` must be a symlink to an absolute path of the form `/srv/shop/releases/<version>`.

The steps run in this order:

```mermaid
flowchart TD
    folder["create releases/ folder"] --> lock["take lock"] --> create["create releases/version"] --> prepare --> build --> migrate --> switch["switch current"] --> activate --> health
    health -->|ok| prune["remove old releases (if keep)"] --> unlock["release lock"]
    health -->|fails| back["switch back to previous"]:::fail
    activate -->|fails| back
```

`build` and `migrate` run only if you set them. On a first release there is no previous release to switch back to: nrg removes `current` and runs `deactivate` if you set it (see below).

## The hooks

Each hook is a shell command that runs on the host. Pass them as keys of the config map.

`prepare`, `build` and `migrate` run inside `releases/<version>`. `activate`, `health` and `deactivate` run in the root (`/srv/shop`), so use `NRG_RELEASE_DIR` or `/srv/shop/current` to reach the release.

| Key | Required | What it does |
|---|---|---|
| `prepare` | yes | Fills the new directory: copy files, unpack a tarball, download a binary. |
| `build` | no | Builds the app inside the new directory. |
| `migrate` | no | Runs database migrations. Set it yourself; nrg never guesses. |
| `activate` | yes | Starts or restarts your service after `current` is switched. |
| `health` | yes | Must exit 0 when the new release is healthy. |
| `deactivate` | no | Stops the service. Runs only if `activate` or `health` fails on the very first release. |
| `keep` | no | Whole number, at least 2. Number of release directories to keep after a successful deploy. |
| `env` | no | Map of environment variables for every hook. |
| `timeout_secs` | no | Seconds each hook may run. Default 600. |

Every hook can read these variables:

| Variable | Value |
|---|---|
| `NRG_RELEASE_DIR` | The release being deployed, such as `/srv/shop/releases/v2`. |
| `NRG_CURRENT_LINK` | `/srv/shop/current`. |
| `NRG_PREVIOUS_RELEASE` | The release `current` pointed to before, or empty on a first release. |

With `keep: 3`, nrg keeps the new release, the one it replaced and the newest others, up to that count. It deletes the rest.

## When a step fails

- If `prepare`, `build` or `migrate` fails, `current` stays unchanged and the lock is released. Changes made by hooks, including database migrations, can persist. The half-built directory stays, so use a new version name for the next try.
- If `activate` or `health` fails after the switch, nrg points `current` back at the previous release, runs `activate` again, then runs `health` to check it.
- If it was the first release, there is nothing to go back to. nrg removes `current` and runs `deactivate` if you set it.

When a deploy fails after the switch, `activate` runs again for the previous release, so make it safe to repeat. A restart command is.

## Rolling back

Name the release you want back:

```sh
nrg run rollback v1
```

This checks that `releases/v1` exists, switches `current`, then runs `activate` and `health`. It does not rebuild or migrate. Choose a known good release. A failed build can leave an incomplete directory that also passes the existence check. nrg never guesses which release is safe, so you always give the version.

## Systemd

Point an existing Linux service at the stable symlink, for example with `WorkingDirectory=/srv/shop/current` and `ExecStart=/srv/shop/current/bin/shop`. Give the SSH account permission to write the release root and manage that unit. Use a dedicated unit, as a failed first activation stops it.

```rhai
import "std/systemd" as sd;

fn ship(version) {
    sd::deploy("web1", "/srv/shop", version, "shop.service", #{
        prepare: "cp -R /srv/staged/shop/. .",
        sudo: true,
        health: "curl -fsS --retry 5 --retry-connrefused --max-time 3 http://127.0.0.1:8080/up",
        keep: 3
    });
}

fn back(version) {
    sd::rollback("web1", "/srv/shop", version, "shop.service", #{
        sudo: true, health: "curl -fsS --retry 5 --retry-connrefused --max-time 3 http://127.0.0.1:8080/up"
    });
}
```

By default the SSH account runs `systemctl` on the system manager. Choose `user: true` for the user manager or `sudo: true` for noninteractive `sudo -n` on the system manager. You can pass `prepare`, `build`, `migrate`, `keep`, `env` and `timeout_secs` as for directory releases. Configure the service process environment in the unit. The hook environment only applies to the deployment commands.

Each switch restarts the unit and requires `systemctl is-active` to succeed. Add a readiness check with retries if the app needs time to start. A failure switches back, restarts and checks the previous release when one exists. A restart can briefly interrupt traffic. Unit provisioning, enablement and migration reversal remain operator responsibilities.

With the release contents staged in `/srv/staged/shop`, preview and ship a new version.

```sh
nrg run ship v42 --dry-run
nrg run ship v42
```

To switch back to a known good version still present in `releases/`, run `nrg run back v41`. These are tasks defined above. For a failed restart, [inspect the unit and current link](recovery.md#directory-and-systemd-releases).

## Several hosts

Loop over a host list in your own function:

```rhai
import "std/release" as release;

const HOSTS = ["deploy@web1", "deploy@web2"];

fn config() {
    #{
        prepare: "cp -R /srv/staged/shop/. .",
        activate: "sudo -n systemctl restart shop",
        health: "curl --fail --silent --show-error http://127.0.0.1:8080/health"
    }
}
fn deploy(version) {
    for host in global::HOSTS {
        release::deploy(host, "/srv/shop", version, config());
    }
}
fn rollback(version) {
    for host in global::HOSTS {
        release::rollback(host, "/srv/shop", version, config());
    }
}
```

Hosts deploy one after another. If activation on web2 fails, nrg tries to restore its previous release. Web1 stays on the new one. There is no all-or-nothing switch across hosts. If you need web1 back too, run `nrg run rollback <previous>`. It switches every host in the list.

## Framework defaults

`std/release_recipes` has `rails`, `django`, `nextjs`, `phoenix`, `laravel` and `onrush`. Each takes your config and fills in a `build` command and, except for `django`, an environment variable. Your own keys win.

| Recipe | Environment variable |
|---|---|
| `rails` | `RAILS_ENV=production` |
| `nextjs` | `NODE_ENV=production` |
| `phoenix` | `MIX_ENV=prod` |
| `laravel` | `APP_ENV=production` |
| `django` | none |
| [`onrush`](#onrush-with-systemd) | `RUSH_ENV=production` |

```rhai
import "std/release" as release;
import "std/release_recipes" as recipes;

const HOSTS = ["deploy@web1", "deploy@web2"];

fn config() {
    recipes::rails(#{
        prepare: "cp -R /srv/staged/shop/. .",
        activate: "sudo -n systemctl restart shop",
        health: "curl --fail --silent http://127.0.0.1:3000/up",
        keep: 3
    })
}
fn deploy(version) {
    for host in global::HOSTS {
        release::deploy(host, "/srv/shop", version, config());
    }
}
fn rollback(version) {
    for host in global::HOSTS {
        release::rollback(host, "/srv/shop", version, config());
    }
}
```

The dry run shows the added step `Release build: bundle install && bundle exec rails assets:precompile`. The recipe also sets `RAILS_ENV=production` for every hook, but the plan does not print environment variables.

Set up the build tools, database access and service on each host. You still provide `prepare`, `activate` and `health`. See the [Standard library](stdlib.md) for what each recipe adds.

## Onrush with systemd

In the Onrush app, run `rush gen deployment` and stage the source, `Cargo.lock` and generated `deploy/` scripts in `/srv/staged/myapp` on the host. Install Rust and the matching `rush` CLI there. The recipe runs `sh deploy/build.sh` inside the new release. The generated script builds the app binary with Cargo and digests static assets. Override `build` if your project builds differently.

Configure an existing [systemd unit](#systemd) with `WorkingDirectory=/srv/myapp/current` and `ExecStart=/bin/sh deploy/start.sh`. Supply `RUSH_ENV=production`, the public HTTPS origin in `RUSH_HOST`, `SECRET_KEY_BASE` and `DATABASE_URL` through the service manager. Use an absolute SQLite path outside `releases/` or a shared database. The recipe’s `env` applies to release hooks only.

```rhai
import "std/release_recipes" as recipes;
import "std/systemd" as sd;

fn config() {
    recipes::onrush(#{
        prepare: "cp -R /srv/staged/myapp/. .",
        sudo: true,
        health: "curl -fsS --retry 5 --retry-connrefused --max-time 3 http://127.0.0.1:4321/health",
        keep: 3
    })
}

fn ship(version) {
    sd::deploy("web1", "/srv/myapp", version, "myapp.service", config());
}

fn back(version) {
    sd::rollback("web1", "/srv/myapp", version, "myapp.service", config());
}
```

Preview with `nrg run ship v42 --dry-run`. Check the [backup and migration plan](stdlib.md#stdsqlite) for SQLite before deploying. The recipe leaves migrations to the application. Use `nrg run back v41` to restart a retained, schema-compatible version. See [Onrush in containers](examples.md#onrush-in-containers) for the Docker alternative.

## Next

- [Recipes](examples.md)
- [Testing a deploy](rehearsal.md)
