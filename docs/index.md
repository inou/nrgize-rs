---
title: Home
nav_order: 1
permalink: /
---

<div class="nrg-intro" markdown="1">

# Energize
{: #energize-nrg }

[v0.6.0](releases/v0.6.0.md){: .nrg-version aria-label="Release notes for version 0.6.0" }

Deploy over SSH with small Rhai scripts. Run `nrg` on your machine. Your servers need no agent.
{: .nrg-lead }

[Get started](getting-started.md){: .btn .nrg-start }
[Install nrg](#install){: .nrg-install }
{: .nrg-actions }

</div>

[Choose a deployment mode](guides.md#choosing-a-deployment-mode) for rolling container updates behind Caddy, resumable batches, or directory releases with optional systemd restarts.
{: .nrg-modes }

## A complete deploy

Save this script as `Energize.rhai`. Each function is a task you can call with `nrg run <task>`. Here, `ship` deploys `ghcr.io/acme/shop` to two hosts behind `shop.example.com`.

<div class="nrg-example" markdown="1">

Energize.rhai
{: .nrg-filename }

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

</div>

Replace the example values with your hosts, image repository and domain. You need a Dockerfile, registry push access, and SSH and Docker access on each host. Check [host setup](deploy.md#before-the-first-deploy) before the first deployment.

Preview the task, then deploy and check the recorded hosts. The preview reads live hosts over SSH. Run only scripts you trust.

```sh
nrg run ship v1 --dry-run
nrg run ship v1
nrg status shop --check
```

The first command marks planned actions `[planned; execution-unverified]`. The live task builds and pushes the image. On each host, Caddy switches traffic once `/up` returns HTTP 200. If a check fails before commit, this example tries to restore every host it switched.

```mermaid
flowchart LR
    A["Energize.rhai"] --> B["nrg run ship<br/>(your machine)"]
    B -- "docker push" --> R["Registry<br/>ghcr.io"]
    B -- ssh --> C["web1<br/>Docker + Caddy"]
    B -- ssh --> D["web2<br/>Docker + Caddy"]
    R -- pull --> C
    R -- pull --> D
```

**New in [0.6.0](releases/v0.6.0.md)** — [verify live traffic](deploy.md#final-verification) for a fixed time before commit, [resume a partial rollout](deploy.md#resumable-batches), or [restart a systemd unit](directory-releases.md#systemd). Compare releases with `nrg diff shop` and investigate alerts with `nrg dashboard shop --alerts`.

## Pick your path

| I want to... | Read |
|---|---|
| Deploy something today | [Getting started](getting-started.md) |
| Choose between containers, directories and systemd | [Deployment modes](guides.md#choosing-a-deployment-mode) |
| Roll out a container image | [Deploying containers](deploy.md), [Production rollout](examples.md#production-rollout) |
| Resolve a failed or interrupted deploy | [Recovery](recovery.md) |
| Ship a build directory or a binary | [Directory releases](directory-releases.md) |
| Handle passwords and tokens | [Secrets](secrets.md) |
| See what will happen first | [Dry run](dry-run.md) |
| Look something up | [CLI](cli.md), [Builtins](builtins.md), [Standard library](stdlib.md) |
| Know what can go wrong | [Safety and limits](safety.md) |

## Install

With Cargo (Rust 1.95 or newer), install the `nrg` command from crates.io.

```bash
cargo install nrgize --locked
```

Or download a prebuilt binary.

```bash
curl -fsSL https://raw.githubusercontent.com/inou/nrgize-rs/main/scripts/install.sh | sh
```

Or with Homebrew:

```bash
if brew help trust >/dev/null 2>&1; then brew trust --formula inou/nrg/nrg; fi
brew tap inou/nrg https://github.com/inou/nrgize-rs.git
brew install inou/nrg/nrg
```

Newer Homebrew needs the trust step. Other options and Homebrew fixes are in [Getting started](getting-started.md#install).

## Next

- [Getting started](getting-started.md)
- [Guides](guides.md)
- [Reference](reference.md)
