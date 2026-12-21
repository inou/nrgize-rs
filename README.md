# Energize (nrg)

[![CI](https://github.com/inou/nrgize-rs/actions/workflows/ci.yml/badge.svg)](https://github.com/inou/nrgize-rs/actions/workflows/ci.yml)
[![License: MIT](https://img.shields.io/badge/License-MIT-blue.svg)](LICENSE)

You write your deploy script in Rhai (a small scripting language), on your machine. Each function in `Energize.rhai` is a task, and you run one with `nrg run <task>`.
`nrg` connects over SSH without an agent. [Choose a deployment mode](docs/guides.md#choosing-a-deployment-mode) for rolling container updates behind Caddy, resumable batches, or directory releases with optional systemd restarts.

```mermaid
flowchart LR
    A["Energize.rhai"] --> B["nrg run ship<br/>(your machine)"]
    B -- "docker push" --> R["Registry<br/>ghcr.io"]
    B -- ssh --> C["web1<br/>Docker + Caddy"]
    B -- ssh --> D["web2<br/>Docker + Caddy"]
    R -- pull --> C
    R -- pull --> D
```

See the [Bunny volume checks](docs/stdlib.md#protecting-a-persistent-volume) and [SQLite backup and restore tasks](docs/stdlib.md#stdsqlite) for stateful deployments.

## Installation

With Rust 1.95 or newer, install the `nrgize` crate from crates.io. It provides the `nrg` command.

```bash
cargo install nrgize --locked
```

Or download a prebuilt binary with the install script:

```bash
curl -fsSL https://raw.githubusercontent.com/inou/nrgize-rs/main/scripts/install.sh | sh
```

Or use Homebrew:

```bash
if brew help trust >/dev/null 2>&1; then brew trust --formula inou/nrg/nrg; fi
brew tap inou/nrg https://github.com/inou/nrgize-rs.git
brew install inou/nrg/nrg
```

Or pin it per project with [mise](https://mise.jdx.dev):

```bash
mise use --pin github:inou/nrgize-rs@0.6.1
```

Check it worked with `nrg --version`. For checksums, pinning a version and the optional tools, see [Getting started](docs/getting-started.md#install).

## Your first deploy

For a framework starter, see [Recipes](docs/examples.md#starter-templates). Onrush apps can use [`nrg init --template onrush`](docs/examples.md#onrush-in-containers) for containers or [`recipes::onrush`](docs/directory-releases.md#onrush-with-systemd) for directory releases. Both options are available from [0.6.1](docs/releases/v0.6.1.md).

Before you start, you need:

- A `Dockerfile` in the current directory. `nrg` builds the image on your machine.
- Docker on your machine, logged in to `ghcr.io` so it can push.
- Two Linux servers, `web1` and `web2`, that you can reach over SSH and that have Docker installed. They must be able to pull `ghcr.io/acme/shop` (the image is public, or each host is logged in), and you must have connected to each host once so its key is in `known_hosts`.
- The SSH user needs access to Docker and permission to create or update `/etc/caddy` on first boot. Install `curl` and netcat with `nc -z` on each host for HTTP checks and port selection.
- The name `shop.example.com` must point at both servers, and ports 80 and 443 must be free on them, so Caddy can get HTTPS certificates. See [Getting started](docs/getting-started.md) to prepare the servers.

If CI has already pushed the image, add `skip_build: true, skip_push: true,` to the map inside `ship`. The hosts will pull the specified tag directly.

Replace the example host aliases, image repository and domain with your own. The app must listen on port 3000 inside the container and return HTTP 200 at `/up`.

Put this in a file called `Energize.rhai`. It deploys the image `ghcr.io/acme/shop` to two servers, `web1` and `web2`, and serves it on `shop.example.com`:

```rhai
import "std/deploy" as deploy;

fn ship(tag) {
    deploy::deploy(["web1", "web2"], "ghcr.io/acme/shop:" + tag, "shop", #{
        container_port: 3000,
        health_path:    "/up",
        domain:         "shop.example.com",
    });
}
```

List the tasks in the file. `ship` takes one argument:

```console
$ nrg tasks
Functions:
  ship (1 arg)
```

Preview the deploy before you run it:

```console
$ nrg run ship v1 --dry-run
...
PLAN (dry run — no changes made):
  lock    web1   mkdir /tmp/nrg-deploy-lock-shop (owned deploy lock) ...
  lock    web2   mkdir /tmp/nrg-deploy-lock-shop (owned deploy lock) ...
  local   -      docker build -t 'ghcr.io/acme/shop:v1' -f 'Dockerfile'  '.' ...
  local   -      docker push 'ghcr.io/acme/shop:v1' ...
  ssh-all web1   docker pull 'ghcr.io/acme/shop:v1' ...
  ssh-all web2   docker pull 'ghcr.io/acme/shop:v1' ...
  ssh     web1   docker run -d --name caddy --restart unless-stopped --network host ... ...
  ...
  ssh     web1   docker run -d --restart unless-stopped --name 'shop-web-v1-<auto>' ... ...
  ...
```

Every row in the real output ends with `[planned; execution-unverified]`. The `...` above also hides that text and the middle of long commands.

A preview evaluates trusted code and reads live hosts. If a probe fails, check SSH access before relying on the plan. See [Dry run](docs/dry-run.md).

When the plan looks right, deploy and check the result.

```bash
nrg run ship v1
nrg status shop --check
```

The task builds and pushes the image, pulls it on each host and starts Caddy if needed. Caddy switches traffic on each host once the new container answers HTTP 200 on `/up`. By default, a failed rollout check makes nrg try to restore all switched hosts. With [resumable batches](docs/deploy.md#resumable-batches), earlier successful batches stay live.

## Checking a rollout and recovering a release

The [0.6.0 upgrade guide](docs/releases/v0.6.0.md) covers state compatibility and new rollout options. The [production example](docs/examples.md#production-rollout) combines a canary, parallel switches, numeric thresholds and a fixed [verification window](docs/deploy.md#final-verification). Checks stop at commit.

```bash
nrg status shop --check --json
nrg dashboard shop --alerts
nrg history shop
nrg diff shop                     # needs two retained snapshots
nrg rollback shop --dry-run       # preview each host’s previous release
```

Press **l** in the live dashboard for the selected container’s logs. After an interruption, inspect pending transitions with `nrg reconcile shop`. See [Recovery](docs/recovery.md) before clearing a record, retrying a task or restoring a backup.

## Documentation

Read it online at <https://inou.github.io/nrgize-rs/>.

| Page | What it covers |
|---|---|
| [Getting started](docs/getting-started.md) | Install, prepare a server, and make your first deploy. |
| [Guides](docs/guides.md) | Compare container, directory and systemd deployments, then prepare and test a task. |
| [Recovery](docs/recovery.md) | Resolve interrupted switches, mixed releases and damaged state. |
| [CLI](docs/cli.md) | Every `nrg` command and flag. |
| [Builtins](docs/builtins.md) | The functions available in every script, such as `ssh_exec` and `http_get`. |
| [Standard library](docs/stdlib.md) | The `std/...` modules you import, such as `std/deploy`. |
| [Safety and limits](docs/safety.md) | What `nrg` guarantees, and what it does not. |

## Contributing

Read [CONTRIBUTING.md](CONTRIBUTING.md) first. For how the code is laid out, see [docs/architecture.md](docs/architecture.md).

## License

MIT. See [LICENSE](LICENSE).
