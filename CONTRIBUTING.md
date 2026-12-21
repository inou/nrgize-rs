# Contributing to Energize (`nrg`)

Thanks for considering a contribution. This project favors small, well-tested slices over
large speculative changes — see [`docs/safety.md`](docs/safety.md#known-limits) for the known limits, and
[`docs/safety.md`](docs/safety.md) for the guarantees and limits to preserve when
touching `lib/deploy.rhai` or anything in `src/engine/`.

## Before you start

Read [`docs/architecture.md`](docs/architecture.md) for engine internals (the `RunCtx`,
builtin registration, the dry-run recording, the transaction stack) and
[`docs/authoring.md`](docs/authoring.md) for the Rhai-specific gotchas (`trim()` mutates in
place, `state_get` of an absent key is `()` not `""`, imports are per-file, etc.) that show up
repeatedly in both the stdlib and its tests.

## The gate

Every change should pass, locally, before you open a PR:

```bash
cargo build --all-targets --locked
cargo clippy --all-targets --locked -- -D warnings
cargo fmt --all -- --check
CI=true cargo test --all-targets --locked --no-fail-fast
python3 tests/audit_regressions.py "$PWD"
python3 tests/audit_external_regressions.py "$PWD" "$(dirname "$(command -v age)")"
cargo audit
```

`cargo audit` needs `cargo install cargo-audit --locked`; CI runs it after the tests.

`CI=true` matters — some tests behave differently (fail loud instead of skipping) when a
required external tool like Docker or `age` isn't available, to keep CI from silently losing
coverage. If you're touching `scripts/install.sh`, also run `shellcheck -s sh scripts/install.sh`.

## Linux integration tests

Run `python3 tests/dashboard_pty.py` against the debug binary with Python 3.11 or newer. It checks filtering, live logs and terminal restoration through a private SSH fixture. The shared GitHub Actions gate runs both Linux integration tests on pushes, pull requests and release tags.

For changes to traffic switching or recovery, run `python3 tests/fleet_e2e.py` after `cargo build --locked` on an isolated Linux test machine. Use a private checkout with Docker, a static BusyBox including httpd, Caddy, OpenSSH client and server, netcat, curl and Python 3. Run as a user able to launch sshd in inetd mode and manage disposable local containers. The test uses private pipes for SSH, loopback HTTP listeners, two independently configured Caddy instances and a shared Docker daemon. Its adapter isolates container names and ports, uses local images and shortens the stop timeout. It checks both HTTP responses after failed metric and final verification gates, a cleanup interruption, reconciliation, rollback and a resumed deployment. The hosted runner uses `NRG_TEST_SSHD_SUDO=1` for the private sshd process. Local runs default to the current account.

## Tests

- New behavior needs a new test — this codebase leans heavily on `assert_cmd` integration
  tests (see `tests/*.rs`) that actually invoke the compiled `nrg` binary end-to-end, rather
  than only unit-testing internals.
- `tests/doc_drift.rs` fails when docs fall behind the code: every new Rhai builtin, public
  stdlib fn or embedded module, and CLI subcommand or `--flag` needs a matching entry in
  `docs/builtins.md`, the stdlib docs or `docs/cli.md` in the same change, and relative links and
  anchors throughout `docs/` must resolve. Run `cargo test --locked --test doc_drift` to parse examples, preview the
  starter and [production rollout](docs/examples.md#production-rollout) with stubbed SSH, check
  plan redaction and run both rehearsal contracts. Keep the examples self-contained and local.
- Dry-run mode with a `FakeRunner` lets `lib/*.rhai` logic be tested without a real Docker
  daemon or SSH target — prefer testing through it over mocking at a lower level.
- **Mutation-verify anything that changes conditional logic**: temporarily break the new
  guard/check (comment it out, invert the condition, etc.), confirm the relevant test fails
  *for the right reason*, then restore the original code and confirm it passes again. This
  catches tests that would pass even if the fix were reverted — a real, still-common failure
  mode.

## Style

- No unnecessary abstractions, comments that restate the code, or speculative
  generality: three similar lines beat a premature helper, and comments explain the
  non-obvious *why*, not the *what*.
- Keep `docs/*.md` in sync with behavior changes — several docs pages (`cli.md`, `deploy.md`,
  `stdlib.md`) are treated as living references, not one-time snapshots.

## Security-sensitive areas

`scripts/install.sh` (a `curl | sh` installer that prefers the static musl archives and falls
back to gnu only on HTTP 404) and `.github/workflows/release.yml` (a CI/CD release pipeline
with `contents: write`, which also builds the musl archives and opens the Homebrew formula bump
PR via `scripts/bump-formula.py`) deserve extra scrutiny — any change to secret
handling, checksum verification, command construction, or the release matrix should be
reviewed with that in mind.
