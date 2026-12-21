---
title: Guides
nav_order: 3
has_children: true
has_toc: false
---

# Guides

## Choosing a deployment mode

| What you ship | How traffic moves | What happens if a check fails |
| --- | --- | --- |
| [Container image](deploy.md) | Caddy switches each host after the candidate answers HTTP 200. | By default, nrg tries to restore every host switched in this run. |
| [Prebuilt image in resumable batches](deploy.md#resumable-batches) | The same switch, with a separate commit per batch. | nrg tries to restore the active batch. Earlier batches stay live. |
| [Directory, binary or archive](directory-releases.md) | nrg switches the `current` symlink on one host and runs your activation command. | nrg tries to restore the previous link and reactivate that release. |
| [Directory with systemd](directory-releases.md#systemd) | nrg switches `current`, restarts an existing unit and checks it. | nrg tries to restart the previous release, or stop the unit on a failed first activation. |

Choose the default container rollout if you need to undo a canary when a later batch fails. Choose resumable batches only if old and new versions can serve traffic together across retries. Setting `batch_size` or `parallelism` alone keeps the default rollback behavior.

Directory releases suit hosts where you already manage the process and routing. A restart can interrupt traffic. Keep the release you want to roll back to on disk and specify its version explicitly.

## Plan and run a deployment

1. [Write a task](authoring.md) or start with a [recipe](examples.md).
2. [Configure secrets](secrets.md) for the destination.
3. [Rehearse](rehearsal.md) the commands locally and [preview the plan](dry-run.md) against the intended hosts.
4. [Check the result and recover from failures](recovery.md).
