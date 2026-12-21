---
title: Recovery
parent: Guides
nav_order: 8
---

# Recovery

Pause automatic retries. Use the same project, state directory and destination as the original run. The commands below assume the default destination. If you deployed with `--dest production`, pass it to the service commands too. [Restoring a backup](#damaged-state) affects every destination.

## Start with the evidence

```sh
nrg audit --incomplete
nrg status shop --offline
nrg status shop --check --json
nrg history shop --json
nrg dashboard shop --alerts
```

The audit journal belongs to the controller that ran the task. Compare saved state with live probes. Read each host’s expected, previous and actual image, published port and route. The service header describes the last commit, which may cover just one batch. Press **a** to show all hosts, **l** for the selected container’s logs and **q** to quit.

| Symptom | Next step |
| --- | --- |
| A deploy lock is held | [Check the owner](#held-lock) before releasing it. |
| `PENDING TRANSITION` or a cleanup warning | [Verify the switch](#interrupted-switch) before another deploy. |
| Mixed releases without pending transitions | [Resume or roll back](#mixed-releases) after checking which hosts committed. |
| `DRIFT`, unreachable host or failed probe | Check SSH, runtime access, the published port and Caddy route. Fix the cause and repeat the live check. |
| State is unreadable or unexpectedly empty | Check the project root, `NRG_STATE_DIR`, destination and age identity, then [inspect the backup](#damaged-state). |
| Directory or systemd activation failed | [Inspect the release on the host](#directory-and-systemd-releases). |

## Held lock

Run `nrg lock status shop --host web1`. A token can belong to a live deployment on another machine. Check the original controller and CI job. Only after confirming the owner stopped and blocking concurrent runs, release a stale lock with `nrg lock release shop --host web1 --yes`. Repeat for other affected hosts. Releasing a lock leaves the traffic route and transition record unchanged.

## Interrupted switch

```sh
nrg reconcile shop --host web1
```

This preview checks whether the live host agrees with the committed release or the restored previous target. A pending switch needs all of the following.

- The canonical container (`shop-web`) runs the recorded image and publishes the expected port. Caddy routes to that single target.
- The candidate and `shop-web-old` are gone. After a runtime change, both engines must answer and the inactive engine must also have no `shop-web`.
- The saved health path returns HTTP 200.

If a check fails, identify the backend serving traffic before changing anything. Inspect the runtime and Caddy configuration directly. Preserve any backend that might still receive requests. Restore a known good route and resolve leftover containers with the operator responsible for that host, then repeat the preview.

Once the preview confirms the host is consistent, clear the record and check the whole fleet.

```sh
nrg reconcile shop --host web1 --apply
nrg status shop --check
```

`--apply` takes locks and repeats the checks. If any selected host is uncertain, it leaves all selected records in place. Reconciliation only clears verified journal entries. It never rewrites routes or removes containers. Reserve `nrg remove` for decommissioning.

## Mixed releases

Suppose `web1` committed v42 as a [resumable canary](deploy.md#resumable-batches) and the next batch failed. `web2` and `web3` still serve v41. A mixed fleet fails `status --check` even when each container is healthy.

**To finish v42**, fix the failed check and rerun the original task with the same arguments, destination, host order, configuration and `resume_id`. For the [resumable example](deploy.md#resumable-batches), run `nrg run ship v42`. nrg verifies retained checkpoints against live containers, routes and HTTP health before skipping hosts. A changed image, configuration or rotated secret needs a new rollout ID. A normal deployment without `resume_id` starts over.

**To return to v41**, choose only hosts that moved. Check history for the exact ID, especially when several batches share a version. If snapshot 7 contains the known good configuration for `web1`, preview it first.

```sh
nrg history shop
nrg diff shop '#7' '#8'
nrg rollback shop --host web1 --to '#7' --dry-run
```

Review the image, hosts and saved options. Omit `--dry-run` to proceed. Selecting a snapshot does not restrict the host list. Without `--host` the command targets all recorded hosts, including those still on v41. Check [migration compatibility](deploy.md#undoing-the-migration) separately.

After either path, run `nrg status shop --check` and test an application request through the public endpoint. A running container without a runtime health check can pass the status check.

## Damaged state

1. Stop all writers, including controllers sharing `NRG_STATE_DIR`. Preserve private copies of the primary file and backup.
2. Run `nrg restore` to validate `state.json.bak`. It represents the previous **write**, which can be a journal update partway through a rollout. Compare the available records with live hosts. If the backup is unusable, recover a trusted private copy before proceeding.
3. If the backup is the right one, run `nrg restore --apply`. This replaces the primary across **all destinations** and saves an existing primary as `state.json.pre-restore-*`. Both commands reject `--dest`.
4. Check live hosts in every destination, including hosts absent from the restored file. Inspect any interrupted switches manually. A restored file can predate their journals. Restoring state leaves running services and routes untouched.

See [state protection](safety.md#state-file) for encryption and backup precautions.

## Directory and systemd releases

Check the target of `current`, the release contents and application readiness on each affected host. For the [systemd example](directory-releases.md#systemd), inspect `systemctl status shop.service` and the unit journal. After a failed first activation there may be no `current` link.

Resolve a stale [release lock](safety.md#release-lock) separately. Choose a complete release still on disk and run the task defined by your script, such as `nrg run back v41` for the systemd example. Check the unit and readiness again. The container commands `status`, `reconcile` and `rollback` do not manage these directories.
