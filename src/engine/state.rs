//! Project-anchored, lock-serialized, atomically-written deployment state.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

/// Markers that identify a project root, searched upward from CWD. `.git` is intentionally
/// NOT a marker (spec §8): we never want to plant state at an unrelated VCS root.
const ROOT_MARKERS: &[&str] = &[".energize", "energize.toml", ".nrg-key"];

/// Current on-disk schema version.
const STATE_VERSION: u32 = 1;

/// Env var holding the canonical path of the state lock the current process tree owns. A
/// nested `nrg` invocation (e.g. from a pre-deploy hook) reads this to AVOID self-deadlock.
pub const LOCK_ENV: &str = "NRG_STATE_LOCK";

/// The project-root marker `dir` directly contains, if any.
fn marker_in(dir: &Path) -> Option<&'static str> {
    ROOT_MARKERS.iter().copied().find(|m| dir.join(m).exists())
}

/// True if `dir` directly contains a project-root marker.
fn has_marker(dir: &Path) -> bool {
    marker_in(dir).is_some()
}

/// Find the project root by walking up from CWD looking for a marker, never searching above
/// `$HOME`. If no marker is found, default to CWD (safe first-run behavior — we never plant
/// `.energize` above where the user invoked us). As a guard, we REFUSE to use `$HOME` itself
/// as a markerless root (so a throwaway script never scaffolds `$HOME/.energize`).
pub fn find_project_root() -> Result<PathBuf, String> {
    let cwd = std::env::current_dir().map_err(|e| format!("cannot read CWD: {e}"))?;
    let home = dirs::home_dir();
    let root = find_root_from(&cwd, home.as_deref())?;
    if let Some(h) = &home {
        if &root == h && !has_marker(&root) {
            return Err(format!(
                "refusing to use your home directory ({}) as a project root. cd into a project \
                 directory, or create an `energize.toml` file / `.energize/` directory there to \
                 mark it as an Energize project.",
                h.display()
            ));
        }
    }
    Ok(root)
}

/// Core upward-search loop, parameterized on start dir + home boundary so it is testable
/// without touching process CWD / real `$HOME`.
///
/// The `$HOME` bound only fires when `$HOME` really is an ancestor: started from `/tmp/...`,
/// `/srv`, `/opt`, a CI workspace or a container `WORKDIR`, this walk pops all the way to `/`.
/// So the directory a marker is ACCEPTED in must also be one the invoking user controls
/// (`crate::trust`) — everything the root supplies is trusted afterwards: the `Energize.rhai`
/// `nrg exec`/`run` evaluates as this user, `<root>/.energize/secrets[.dest]` we read, and the
/// state/audit files.
/// A marker directory that fails the check is a HARD error naming it and the reason, never a
/// silent fall-through to some other candidate root — quietly running somebody else's script is
/// the whole vulnerability.
///
/// Only the ACCEPTED directory is checked, not every ancestor merely walked THROUGH (a `0755`
/// checkout under a `1777` parent is an ordinary, working setup), and not the markerless `start`
/// fallback (which is just "where you invoked nrg" — no marker, nothing planted, and refusing it
/// would break first runs from a shared directory).
fn find_root_from(start: &Path, home: Option<&Path>) -> Result<PathBuf, String> {
    let mut dir = start.to_path_buf();
    loop {
        if let Some(marker) = marker_in(&dir) {
            if let Some(reason) = crate::trust::untrusted_reason(&dir) {
                return Err(format!(
                    "refusing to use {} as the project root: {reason}. It is what the upward \
                     search found, because it holds the project marker `{marker}`, and a project \
                     root supplies the Energize.rhai nrg would run as you, the secrets it would \
                     read, and the state it would write. Run nrg from inside a project directory \
                     you own, or fix that directory's ownership/permissions.",
                    dir.display()
                ));
            }
            return Ok(dir);
        }
        if let Some(h) = home {
            if dir == h {
                break; // do not search above $HOME
            }
        }
        if !dir.pop() {
            break; // reached filesystem root
        }
    }
    Ok(start.to_path_buf())
}

/// On-disk representation: a versioned wrapper around the key/value map.
#[derive(Debug, Serialize, Deserialize)]
struct StateFile {
    version: u32,
    data: BTreeMap<String, String>,
}

/// True if `s` is safe to use as a `--dest` destination name: non-empty, and only ASCII
/// letters/digits/`-`/`_`. A destination also names a `.energize/secrets.<dest>` FILENAME
/// SUFFIX (see `secret.rs`'s `lookup_secret`), so this rules out `/` (escaping the `.energize`
/// directory) and `..` (path traversal) by construction, not just by convention — checked once
/// at the CLI boundary (`--dest` parsing), before a destination name ever reaches `StateStore`
/// or a secrets file path.
pub fn is_valid_dest_name(s: &str) -> bool {
    !s.is_empty()
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

/// In-memory deployment state. `root == None` is an ephemeral store (no disk I/O), used by
/// unit tests and any non-state command path.
#[derive(Debug)]
pub struct StateStore {
    root: Option<PathBuf>,
    persistent: bool,
    encrypted: bool,
    data: BTreeMap<String, String>,
    /// The active destination namespace, `None` for the default/unnamespaced one.
    /// Every `get`/`set`/`del` is transparently prefixed with `"<dest>/"` before touching `data`;
    /// `services()`/`hosts_for()`/`all()` only ever see (and un-prefix) keys in THIS namespace,
    /// so one shared `state.json` holds every destination's data without them ever reading or
    /// clobbering each other's keys. `None` behaves IDENTICALLY to before this field existed —
    /// full backward compatibility for existing single-destination projects.
    dest: Option<String>,
}

impl StateStore {
    /// An in-memory store that never touches disk. Used by tests.
    #[allow(dead_code)] // currently used only by tests
    pub fn ephemeral() -> Self {
        StateStore {
            root: None,
            persistent: false,
            encrypted: false,
            data: BTreeMap::new(),
            dest: None,
        }
    }

    /// Load state from `<root>/.energize/state.json`. A MISSING file is an empty store
    /// (legitimate first run). A PRESENT but unparseable file is FATAL — we refuse to run
    /// rather than silently resetting deploy history (the old `unwrap_or_default()` bug).
    pub fn load(root: &Path) -> Result<Self, String> {
        validate_state_dir()?;
        Self::read_path(root, &state_path(root), true)
    }

    fn read_path(root: &Path, path: &Path, missing_ok: bool) -> Result<Self, String> {
        let encrypted = match std::env::var("NRG_STATE_ENCRYPT") {
            Ok(v) if v == "1" => true,
            Err(std::env::VarError::NotPresent) => false,
            _ => return Err("NRG_STATE_ENCRYPT must be 1 or unset".into()),
        };
        match fs::read_to_string(path) {
            Err(e) if missing_ok && e.kind() == io::ErrorKind::NotFound => Ok(StateStore {
                root: Some(root.to_path_buf()),
                persistent: true,
                encrypted,
                data: BTreeMap::new(),
                dest: None,
            }),
            Err(e) => Err(format!("cannot read state file {}: {e}", path.display())),
            Ok(content) => {
                let wrapped = content.starts_with("ENC[");
                let content = if wrapped {
                    crate::secrets::decrypt_value(content.trim(), &identity()?)?
                } else {
                    content
                };
                let encrypted = wrapped || encrypted;
                let file: StateFile = serde_json::from_str(&content).map_err(|e| {
                    // Only point at the backup if it actually exists — the `.bak` write is
                    // best-effort, so advertising a file that may never have been written
                    // (and is at most "one flush ago", not a pre-run snapshot) misleads (#28).
                    let bak = backup_path(root);
                    let hint = if missing_ok && bak.exists() {
                        format!(
                            " A backup from the previous write may exist at {}.",
                            bak.display()
                        )
                    } else {
                        String::new()
                    };
                    format!(
                        "CORRUPT state file {} ({e}). Refusing to run to avoid losing deploy \
                         history — inspect or restore it.{hint} Once fixed, re-run.",
                        path.display()
                    )
                })?;
                if file.version > STATE_VERSION {
                    return Err(format!(
                        "state file {} is version {}, but this nrg understands up to version {}. \
                         Upgrade nrg to read it (refusing to downgrade-rewrite it).",
                        path.display(),
                        file.version,
                        STATE_VERSION
                    ));
                }
                Ok(StateStore {
                    root: Some(root.to_path_buf()),
                    persistent: true,
                    encrypted,
                    data: file.data,
                    dest: None,
                })
            }
        }
    }

    /// Load the on-disk data into an in-memory OVERLAY (persistent = false ⇒ flush is a no-op). Used
    /// by dry-run so `state_set`/`state_del` stay consistent for subsequent `state_get`s
    /// without ever touching disk.
    pub fn load_overlay(root: &Path) -> Result<Self, String> {
        let loaded = Self::load(root)?;
        Ok(StateStore {
            root: Some(root.to_path_buf()),
            persistent: false,
            encrypted: false,
            data: loaded.data,
            dest: None,
        })
    }

    /// Verify the key pair before an operation can change the fleet.
    pub fn check_writable(&self) -> Result<(), String> {
        if self.encrypted && self.persistent {
            seal("nrg state key check")?;
        }
        Ok(())
    }

    /// Scope this store to `dest` — every subsequent `get`/`set`/`del` is
    /// transparently namespaced under it. `None` or `Some("default")` is IDENTICAL to no
    /// destination at all, so `nrg exec`/`nrg run` without `--dest` behave exactly as before
    /// this feature existed. Does NOT validate `dest` — the CLI boundary (`--dest` parsing) is
    /// the one place a destination name is checked via `is_valid_dest_name`, since that's the
    /// only place an attacker-controlled or malformed name could otherwise reach a
    /// `.energize/secrets.<dest>` file path.
    pub fn with_dest(mut self, dest: Option<String>) -> Self {
        self.dest = dest.filter(|d| d != "default");
        self
    }

    /// The active destination namespace (`None` = default/unnamespaced), for `nrg_dest()` and
    /// the per-destination secrets file convention.
    pub fn dest(&self) -> Option<String> {
        self.dest.clone()
    }

    /// This store's namespace prefix: `""` for the default destination, `"<dest>/"` otherwise —
    /// the literal `staging/<service>.version` convention.
    fn ns_prefix(&self) -> String {
        match &self.dest {
            Some(d) => format!("{d}/"),
            None => String::new(),
        }
    }

    fn ns_key(&self, key: &str) -> String {
        format!("{}{key}", self.ns_prefix())
    }

    /// Strip this store's namespace prefix from a RAW on-disk key, returning `None` if `key`
    /// belongs to a DIFFERENT namespace — so `services()`/`hosts_for()`/`all()` never leak
    /// another destination's keys into this one. Service/host identifiers never contain `/`, so
    /// for the default (unprefixed) namespace, any raw key that DOES contain one is unambiguously
    /// a named destination's key, not this store's. For a NAMED destination, the remainder after
    /// stripping the `<dest>/` prefix must ALSO be slash-free, for the same reason — otherwise a
    /// hand-edited/legacy raw key like `staging/a/b` would surface (as `a/b`) in `services()`/
    /// `all()` even though `get`/`set`/`del` (via `key_is_namespace_safe`) refuse to ever resolve
    /// or write it, an asymmetry that would be defense-in-depth debt.
    fn strip_ns<'a>(&self, key: &'a str) -> Option<&'a str> {
        let stripped = match &self.dest {
            Some(d) => key.strip_prefix(&format!("{d}/"))?,
            None => key,
        };
        (!stripped.contains('/')).then_some(stripped)
    }

    /// `/` is reserved for destination namespacing (it's what separates `<dest>` from `<key>` in
    /// the on-disk `<dest>/<key>` convention) — a caller-supplied key containing one would
    /// otherwise let the DEFAULT namespace read/write a NAMED destination's raw on-disk key
    /// directly (e.g. `get("staging/app.version")` from the default namespace would resolve to
    /// the exact key `--dest staging` legitimately writes), defeating isolation entirely. `get` treats such a key as simply absent rather than erroring, since a
    /// read has no side effect to refuse loudly; `set`/`del` (below) refuse outright.
    fn key_is_namespace_safe(key: &str) -> bool {
        !key.contains('/')
    }

    pub fn get(&self, key: &str) -> Option<String> {
        if !Self::key_is_namespace_safe(key) {
            return None;
        }
        self.data.get(&self.ns_key(key)).cloned()
    }

    /// The project root this store is anchored at (`None` for an ephemeral store). Used to resolve
    /// project-relative paths (secrets) against the SAME root as state, so running `nrg`
    /// from a subdirectory doesn't read different secrets than the state it writes (issue #19).
    pub fn root(&self) -> Option<PathBuf> {
        self.root.clone()
    }

    /// Every key/value pair in THIS store's namespace, with the namespace prefix stripped (so
    /// the returned keys are usable directly with `state_get`/`state_set`, and a destination's
    /// `state_all()` never leaks another destination's data).
    pub fn all(&self) -> BTreeMap<String, String> {
        self.data
            .iter()
            .filter_map(|(k, v)| self.strip_ns(k).map(|sk| (sk.to_string(), v.clone())))
            .collect()
    }

    /// Every service with a `<svc>.version` key (set by `lib/deploy.rhai`'s `deploy()`), sorted
    /// for stable output. Lets `nrg status`/`nrg logs`/`nrg app exec` discover what's deployed
    /// without the caller needing to know service names up front.
    pub fn services(&self) -> Vec<String> {
        self.data
            .keys()
            .filter_map(|k| self.strip_ns(k))
            .filter_map(|k| k.strip_suffix(".version").map(str::to_string))
            .collect::<std::collections::BTreeSet<_>>()
            .into_iter()
            .collect()
    }

    /// Hosts with a persisted proxy target for `service`: `<service>.target.<host>` -> host.
    /// Matched by PREFIX (not split on '.') because a host commonly contains dots itself
    /// (`deploy@web1.example.com`), so a naive split would fragment it.
    pub fn hosts_for(&self, service: &str) -> Vec<String> {
        let prefix = format!("{service}.target.");
        let mut hosts: Vec<String> = self
            .data
            .keys()
            .filter_map(|k| self.strip_ns(k))
            .filter_map(|k| k.strip_prefix(prefix.as_str()).map(str::to_string))
            .collect();
        hosts.sort();
        hosts
    }

    /// Set a key and atomically persist. No-op persistence for an ephemeral store. Refuses a key
    /// containing `/` (see `key_is_namespace_safe`) — allowing one through would let this
    /// namespace WRITE a different destination's raw on-disk key directly, defeating isolation.
    pub fn set(&mut self, key: &str, value: &str) -> Result<(), String> {
        if !Self::key_is_namespace_safe(key) {
            return Err(format!(
                "state key {key:?} cannot contain '/' — that character is reserved for \
                 destination namespacing"
            ));
        }
        self.with_write_lock(|s| {
            s.reload_from_disk()?;
            let k = s.ns_key(key);
            s.data.insert(k, value.to_string());
            s.flush()
        })
    }

    pub fn update(
        &mut self,
        values: BTreeMap<String, String>,
        deleted: &[String],
    ) -> Result<(), String> {
        self.with_write_lock(|s| s.update_locked(values, deleted))
    }

    fn update_locked(
        &mut self,
        values: BTreeMap<String, String>,
        deleted: &[String],
    ) -> Result<(), String> {
        if values
            .keys()
            .chain(deleted.iter())
            .any(|k| !Self::key_is_namespace_safe(k))
        {
            return Err("state keys cannot contain '/'".into());
        }
        self.reload_from_disk()?;
        let previous = self.data.clone();
        for key in deleted {
            self.data.remove(&self.ns_key(key));
        }
        for (key, value) in values {
            self.data.insert(self.ns_key(&key), value);
        }
        if let Err(e) = self.flush() {
            self.data = previous;
            return Err(e);
        }
        Ok(())
    }

    /// Purge also replaces the automatic backup so deleted credentials are not retained there.
    pub fn purge(
        &mut self,
        values: BTreeMap<String, String>,
        deleted: &[String],
    ) -> Result<(), String> {
        self.with_write_lock(|s| {
            s.update_locked(values, deleted)?;
            if s.persistent {
                if let Some(root) = &s.root {
                    let temp = tempfile::NamedTempFile::new_in(state_dir(root))
                        .map_err(|e| e.to_string())?;
                    fs::copy(state_path(root), temp.path())
                        .map_err(|e| format!("state purged but backup sanitization failed: {e}"))?;
                    temp.as_file().sync_all().map_err(|e| e.to_string())?;
                    temp.persist(backup_path(root))
                        .map_err(|e| format!("state purged but backup publication failed: {e}"))?;
                }
            }
            Ok(())
        })
    }

    /// Delete a key and atomically persist. Same `/`-rejection as `set`, for the same reason.
    pub fn del(&mut self, key: &str) -> Result<(), String> {
        if !Self::key_is_namespace_safe(key) {
            return Err(format!(
                "state key {key:?} cannot contain '/' — that character is reserved for \
                 destination namespacing"
            ));
        }
        self.with_write_lock(|s| {
            s.reload_from_disk()?;
            let k = s.ns_key(key);
            s.data.remove(&k);
            s.flush()
        })
    }

    /// Run one reload -> mutate -> flush critical section under a short-lived exclusive lock on
    /// `.energize/state.write.lock` (issue #28). It is a different file from the run-long
    /// `state.lock` on purpose: a re-entrant nested `nrg` skips that one (its ancestor holds it),
    /// so without this lock two nested processes could each reload, mutate and rename a full map
    /// over the other's keys. Held only for the duration of `f`, so a parent holding `state.lock`
    /// can never deadlock a child. No-op for an ephemeral store.
    fn with_write_lock<T>(
        &mut self,
        f: impl FnOnce(&mut Self) -> Result<T, String>,
    ) -> Result<T, String> {
        let root = match (&self.root, self.persistent) {
            (Some(root), true) => root.clone(),
            _ => return f(self),
        };
        let dir = state_dir(&root);
        fs::create_dir_all(&dir).map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
        let file = fs::OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(dir.join("state.write.lock"))
            .map_err(|e| format!("cannot open state write lock: {e}"))?;
        let mut lock = fd_lock::RwLock::new(file);
        let _guard = lock
            .write()
            .map_err(|e| format!("cannot take state write lock: {e}"))?;
        f(self)
    }

    /// Re-read the on-disk map before a mutation so a stale in-memory copy (e.g. after a
    /// nested `nrg` invocation wrote concurrently between our load and this write) does not
    /// clobber another writer's keys when we flush the whole map. No-op for an ephemeral
    /// store. Missing file = empty; corrupt = error (fail loud, same as `load`).
    fn reload_from_disk(&mut self) -> Result<(), String> {
        if !self.persistent {
            return Ok(());
        }
        if let Some(root) = self.root.clone() {
            let loaded = StateStore::load(&root)?;
            self.encrypted |= loaded.encrypted;
            self.data = loaded.data;
        }
        Ok(())
    }

    /// Atomically write the current map: backup current → write a UNIQUE temp file in the same
    /// dir → fsync → atomic rename. `rename` is atomic on POSIX, so a crash mid-write never
    /// publishes a torn file (no separate checksum needed — a partial write stays in the temp).
    ///
    /// The temp file is a `NamedTempFile` with a UNIQUE name (not a fixed `state.json.tmp`), so two
    /// interleaved writers can't truncate each other's temp and rename a half-written file into
    /// place (issue #28). It is created 0600 by `tempfile`, and the final `state.json` inherits
    /// those perms via the rename — so state (which may hold `state_set`'d secrets) is never
    /// world-readable (issue #12). The `.bak` is `chmod 0600` after the copy for the same reason.
    fn flush(&self) -> Result<(), String> {
        if !self.persistent {
            return Ok(());
        }
        let Some(root) = &self.root else {
            return Ok(()); // ephemeral: nothing to persist
        };
        let dir = state_dir(root);
        fs::create_dir_all(&dir).map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
        let path = state_path(root);
        let bak = backup_path(root);

        let file = StateFile {
            version: STATE_VERSION,
            data: self.data.clone(),
        };
        let json = serde_json::to_string_pretty(&file)
            .map_err(|e| format!("cannot serialize state: {e}"))?;

        let json = if self.encrypted { seal(&json)? } else { json };
        if path.exists() {
            // On opt-in, migrate the previous cleartext snapshot as well. Never
            // open the published backup for writing or inherit a loose file mode.
            let old = fs::read_to_string(&path).map_err(|e| e.to_string())?;
            let old = if self.encrypted && !old.starts_with("ENC[") {
                seal(&old)?
            } else {
                old
            };
            let mut backup = tempfile::NamedTempFile::new_in(&dir).map_err(|e| e.to_string())?;
            std::io::Write::write_all(&mut backup, old.as_bytes()).map_err(|e| e.to_string())?;
            backup.as_file().sync_all().map_err(|e| e.to_string())?;
            backup
                .persist(&bak)
                .map_err(|e| format!("cannot save state backup: {e}"))?;
        }

        publish_state(&dir, &path, &json)
    }

    /// Restore the previous write without rotating the damaged primary into the backup.
    /// The scope spans every destination, exactly like the file and its two locks.
    pub fn restore(root: &Path, apply: bool) -> Result<String, String> {
        validate_state_dir()?;
        let read_backup = || -> Result<Self, String> {
            let mut store = Self::read_path(root, &backup_path(root), false)?;
            // Validate typed history in each namespace before publishing.
            let histories: Vec<_> = store
                .data
                .keys()
                .filter_map(|k| k.strip_suffix(".history").map(str::to_owned))
                .collect();
            for key in histories {
                let (dest, service) = match key.split_once('/') {
                    Some((d, s)) => (Some(d.to_owned()), s),
                    None => (None, key.as_str()),
                };
                store.dest = dest;
                if store.get(&format!("{service}.version")).is_some() {
                    super::releases::History::load(&store, service)?;
                }
            }
            store.dest = None;
            Ok(store)
        };
        let describe = |backup: &Self| {
            format!(
                "{} state keys across all destinations, {} pending transitions",
                backup.data.len(),
                backup
                    .data
                    .keys()
                    .filter(|k| k.contains(".transition."))
                    .count()
            )
        };
        if !apply {
            return Ok(format!(
                "Backup verified ({})\nPreview only. Use --apply to replace the entire state file.",
                describe(&read_backup()?)
            ));
        }
        let mut lock = open_lock(root).map_err(|e| e.to_string())?;
        let _guard = lock
            .try_write()
            .map_err(|e| format!("State is locked: {e}"))?;
        let mut writer = Self::ephemeral();
        writer.root = Some(root.to_owned());
        writer.persistent = true;
        writer.with_write_lock(|_| {
            let mut backup = read_backup()?;
            let dir = state_dir(root);
            let path = state_path(root);
            let current = match fs::read(&path) {
                Ok(bytes) => Some(bytes),
                Err(e) if e.kind() == io::ErrorKind::NotFound => None,
                Err(e) => return Err(e.to_string()),
            };
            let mut saved = String::new();
            if let Some(bytes) = current {
                let wrapped = bytes.starts_with(b"ENC[");
                backup.encrypted |= wrapped;
                // Refuse to overwrite state from a newer writer even if the backup is older.
                let decoded = if wrapped {
                    std::str::from_utf8(&bytes).ok().and_then(|v| {
                        identity()
                            .and_then(|id| crate::secrets::decrypt_value(v.trim(), &id))
                            .ok()
                    })
                } else {
                    String::from_utf8(bytes.clone()).ok()
                };
                if let Some(raw) =
                    decoded.and_then(|t| serde_json::from_str::<serde_json::Value>(&t).ok())
                {
                    if raw["version"]
                        .as_u64()
                        .is_some_and(|v| v > u64::from(STATE_VERSION))
                    {
                        return Err("Cannot overwrite a newer state version".into());
                    }
                }
                let previous = if backup.encrypted && !wrapped {
                    seal(
                        std::str::from_utf8(&bytes)
                            .map_err(|_| "Cannot encrypt a non-UTF-8 recovery copy")?,
                    )?
                    .into_bytes()
                } else {
                    bytes
                };
                let mut temp = tempfile::Builder::new()
                    .prefix("state.json.pre-restore-")
                    .tempfile_in(&dir)
                    .map_err(|e| e.to_string())?;
                std::io::Write::write_all(&mut temp, &previous).map_err(|e| e.to_string())?;
                temp.as_file().sync_all().map_err(|e| e.to_string())?;
                let (_, saved_path) = temp.keep().map_err(|e| e.to_string())?;
                saved = format!(
                    "\nPrevious file saved privately at {}",
                    saved_path.display()
                );
            }
            let json = serde_json::to_string_pretty(&StateFile {
                version: STATE_VERSION,
                data: backup.data.clone(),
            })
            .map_err(|e| e.to_string())?;
            let payload = if backup.encrypted { seal(&json)? } else { json };
            publish_state(&dir, &path, &payload)?;
            Ok(format!(
                "Restored {}.{}\nVerify live hosts with nrg status --check before deploying.",
                describe(&backup),
                saved
            ))
        })
    }
}

fn publish_state(dir: &Path, path: &Path, json: &str) -> Result<(), String> {
    // A uniquely-named temp file IN THE SAME DIR (so the rename stays on one filesystem and is
    // atomic). tempfile creates it 0600.
    let mut tmp = tempfile::Builder::new()
        .prefix("state.json.")
        .suffix(".tmp")
        .tempfile_in(dir)
        .map_err(|e| format!("cannot create temp state file in {}: {e}", dir.display()))?;
    {
        use std::io::Write;
        tmp.write_all(json.as_bytes())
            .map_err(|e| format!("cannot write temp state file: {e}"))?;
        tmp.as_file()
            .sync_all()
            .map_err(|e| format!("cannot fsync temp state file: {e}"))?;
    }
    // persist() does the atomic rename onto `path`, preserving the 0600 perms.
    tmp.persist(path)
        .map_err(|e| format!("cannot publish state file {}: {e}", path.display()))?;
    // fsync the directory so the rename itself is durable across a hard crash. Unix only;
    // best-effort.
    #[cfg(unix)]
    if let Ok(dirf) = fs::File::open(dir) {
        let _ = dirf.sync_all();
    }
    Ok(())
}

fn identity() -> Result<PathBuf, String> {
    crate::secrets::find_key_file_checked()?
        .ok_or_else(|| "Encrypted state requires .nrg-key".to_string())
}

fn seal(text: &str) -> Result<String, String> {
    let recipient =
        crate::secrets::find_pubkey_file()?.ok_or("Encrypted state requires .nrg-key.pub")?;
    let token = crate::secrets::encrypt_value(text, &recipient)?;
    // Refuse to publish with a mismatched public key.
    if crate::secrets::decrypt_value(&token, &identity()?)? != text {
        return Err("Cannot verify encrypted state".into());
    }
    Ok(token)
}

fn state_dir(root: &Path) -> PathBuf {
    std::env::var_os("NRG_STATE_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| root.join(".energize"))
}

fn validate_state_dir() -> Result<(), String> {
    if let Some(path) = std::env::var_os("NRG_STATE_DIR") {
        let path = PathBuf::from(path);
        if !path.is_absolute() || !path.is_dir() {
            return Err(
                "NRG_STATE_DIR must be an existing absolute directory dedicated to this project"
                    .into(),
            );
        }
        if let Some(e) = crate::trust::untrusted_reason(&path) {
            return Err(format!("Untrusted NRG_STATE_DIR: {e}"));
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            if fs::metadata(&path)
                .map_err(|e| e.to_string())?
                .permissions()
                .mode()
                & 0o077
                != 0
            {
                return Err("NRG_STATE_DIR must be private (mode 0700)".into());
            }
        }
    }
    Ok(())
}

fn state_path(root: &Path) -> PathBuf {
    state_dir(root).join("state.json")
}
fn backup_path(root: &Path) -> PathBuf {
    state_dir(root).join("state.json.bak")
}

/// Open (creating if needed) the advisory lock file for a root. The returned `RwLock<File>`
/// must be kept alive by the caller; calling `.write()` on it takes the exclusive flock,
/// released when the guard (and the `RwLock`) drop at the end of the run.
pub fn open_lock(root: &Path) -> io::Result<fd_lock::RwLock<fs::File>> {
    validate_state_dir().map_err(io::Error::other)?;
    let dir = state_dir(root);
    fs::create_dir_all(&dir)?;
    let f = fs::OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(dir.join("state.lock"))?;
    Ok(fd_lock::RwLock::new(f))
}

/// The canonical lock key for a root (resolves symlinks so aliases share one lock).
pub fn lock_key(root: &Path) -> String {
    let path = if std::env::var_os("NRG_STATE_DIR").is_some() {
        state_dir(root)
    } else {
        root.to_path_buf()
    };
    path.canonicalize()
        .unwrap_or_else(|_| root.to_path_buf())
        .to_string_lossy()
        .into_owned()
}

/// The value to store in `LOCK_ENV` when THIS process acquires the lock: the canonical root
/// `key` plus this process's own PID, so a later `lock_is_reentrant` check can verify the
/// recorded holder is still actually alive — not just that some env var happens to name the
/// right root. A bare path match is defeated by a leaked `NRG_STATE_LOCK` (e.g. a CI runner that
/// doesn't reset its environment between unrelated job steps, or a shell that exports it and
/// forgets to unset it): a genuinely concurrent, unrelated `nrg` invocation that inherits that
/// stale value would otherwise skip taking the lock entirely and mutate `state.json`
/// concurrently with another real run.
pub fn lock_env_value(key: &str) -> String {
    format!("{key}#{}", std::process::id())
}

/// True if this process tree already holds the lock for `key` — `env_val` must name the same
/// canonical root AND its embedded PID must still be a live process, so we reuse the ancestor's
/// lock instead of deadlocking. A value that names the right root but whose PID is no longer
/// running is treated as STALE (returns `false`, forcing a fresh lock attempt) rather than
/// silently skipping serialization against what might be a real, unrelated concurrent run.
pub fn lock_is_reentrant(key: &str, env_val: Option<&str>) -> bool {
    let Some(env_val) = env_val else { return false };
    let Some((env_key, pid_str)) = env_val.rsplit_once('#') else {
        return false;
    };
    if env_key != key {
        return false;
    }
    match pid_str.parse::<u32>() {
        Ok(pid) => pid_is_alive(pid),
        Err(_) => false,
    }
}

/// Best-effort liveness check for `pid`. This is NOT airtight — the OS recycles PIDs, so a very
/// stale leaked value could coincidentally name a NEW, unrelated process that has since reused
/// the same PID — but that window is far narrower than the unconditional "any env var naming
/// the right root" gap this replaces.
///
/// On Linux this checks `/proc/<pid>` existence rather than sending a signal: `kill -0` returns
/// a nonzero exit for BOTH "no such process" (ESRCH) AND "process exists but is owned by a
/// different user" (EPERM) — indistinguishable by exit code alone — so a nested `nrg` spawned
/// under a different UID than its (live) ancestor (e.g. a `pre_deploy_cmd` hook running
/// `sudo -u deploy nrg ...`) would wrongly see its live parent reported as dead and deadlock on
/// the flock the parent still holds. `/proc/<pid>` existence is
/// permission-proof under DEFAULT procfs mount options: any user can `stat` another user's
/// `/proc/<pid>` directory to learn the process exists, even without permission to signal it.
/// A host mounted with `hidepid=1`/`=2` is a narrow exception — that option hides other users'
/// `/proc/<pid>` entries, reintroducing the same false-dead gap `kill -0` has on such a host.
#[cfg(target_os = "linux")]
fn pid_is_alive(pid: u32) -> bool {
    let proc_dir = std::path::Path::new("/proc");
    if proc_dir.is_dir() {
        proc_dir.join(pid.to_string()).is_dir()
    } else {
        // No procfs mounted (unusual — some minimal chroots/containers) — fall back to the
        // kill-based check the other Unix targets use.
        kill_probe(pid)
    }
}
#[cfg(all(unix, not(target_os = "linux")))]
fn pid_is_alive(pid: u32) -> bool {
    kill_probe(pid)
}
#[cfg(not(unix))]
fn pid_is_alive(_pid: u32) -> bool {
    true
}

/// `kill -0 <pid>` (POSIX: tests for existence/permission without sending a real signal, so it
/// never disturbs the target process) — the non-Linux Unix liveness check (and the Linux
/// no-procfs fallback). Has the EPERM/ESRCH ambiguity `pid_is_alive`'s doc comment describes; a
/// live process owned by a different user is indistinguishable from a dead one here. If the
/// check itself can't run (no `kill` on the machine), conservatively reports "alive" — the same,
/// non-regressing behavior as before this fix (a bare root-key match was previously sufficient
/// on its own).
#[cfg(unix)]
fn kill_probe(pid: u32) -> bool {
    std::process::Command::new("kill")
        .arg("-0")
        .arg(pid.to_string())
        .output()
        .map(|o| o.status.success())
        .unwrap_or(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `chmod` helper for the ownership/permission tests below.
    #[cfg(unix)]
    fn chmod(path: &Path, mode: u32) {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
    }

    #[test]
    fn finds_marker_in_ancestor_dir() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("proj");
        let sub = root.join("a/b/c");
        fs::create_dir_all(&sub).unwrap();
        fs::create_dir_all(root.join(".energize")).unwrap(); // the marker
        let found = find_root_from(&sub, Some(tmp.path())).unwrap();
        assert_eq!(found, root);
    }

    #[test]
    fn defaults_to_start_dir_when_no_marker() {
        let tmp = tempfile::tempdir().unwrap();
        let start = tmp.path().join("x/y");
        fs::create_dir_all(&start).unwrap();
        let found = find_root_from(&start, Some(tmp.path())).unwrap();
        assert_eq!(found, start);
    }

    #[cfg(unix)]
    #[test]
    fn refuses_a_marker_directory_any_other_user_can_write() {
        // The vulnerability: the `$HOME` bound only fires when `$HOME` really is an ancestor, so
        // from a CWD outside it the walk ran to `/` and adopted the first marker-bearing
        // directory it met. A `.energize` (or `energize.toml`, or `.nrg-key`) planted by any
        // other local user in a world-writable ancestor then supplied the Energize.rhai we
        // execute, the secrets we read and the state we write. It must be refused outright,
        // naming the directory and the reason — never a silent fall-through to another root.
        let tmp = tempfile::tempdir().unwrap();
        let planted = tmp.path().join("shared");
        let sub = planted.join("work/here");
        fs::create_dir_all(&sub).unwrap();
        fs::create_dir_all(planted.join(".energize")).unwrap(); // the planted marker
        chmod(&planted, 0o777);

        let err = find_root_from(&sub, Some(tmp.path()))
            .expect_err("a world-writable marker directory must be refused, not adopted");
        assert!(
            err.contains(&planted.display().to_string()),
            "must name the directory: {err}"
        );
        assert!(
            err.contains("writable by other users"),
            "must give the reason: {err}"
        );
        assert!(
            err.contains(".energize"),
            "must name the marker that attracted us: {err}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_group_writable_root_under_a_world_writable_parent_still_works() {
        // Two ordinary setups that must NOT be refused:
        //  * a `0775` root (the umask-002 default on RHEL/Fedora and setgid team checkouts);
        //  * a checkout the user owns sitting under a `1777`/`0777` parent (`/tmp`, a shared
        //    build area) — only the directory the marker is ACCEPTED in is checked, not every
        //    ancestor the walk merely passes through.
        let tmp = tempfile::tempdir().unwrap();
        let shared_parent = tmp.path().join("shared");
        let root = shared_parent.join("proj");
        let sub = root.join("services/web");
        fs::create_dir_all(&sub).unwrap();
        fs::create_dir_all(root.join(".energize")).unwrap();
        chmod(&shared_parent, 0o1777); // sticky, world-writable — like /tmp
        chmod(&root, 0o775); // group-writable, ours

        assert_eq!(find_root_from(&sub, Some(tmp.path())).unwrap(), root);
    }

    #[cfg(unix)]
    #[test]
    fn a_markerless_start_directory_is_not_ownership_checked() {
        // The markerless fallback is just "where you invoked nrg" — nothing was planted to lure
        // us there, and refusing it would break a legitimate first run from a shared directory.
        let tmp = tempfile::tempdir().unwrap();
        let start = tmp.path().join("scratch");
        fs::create_dir_all(&start).unwrap();
        chmod(&start, 0o777);
        assert_eq!(find_root_from(&start, Some(tmp.path())).unwrap(), start);
    }

    #[test]
    fn load_missing_file_is_empty() {
        let tmp = tempfile::tempdir().unwrap();
        let s = StateStore::load(tmp.path()).unwrap();
        assert!(s.all().is_empty());
    }

    #[test]
    fn load_corrupt_file_is_fatal() {
        let tmp = tempfile::tempdir().unwrap();
        fs::create_dir_all(tmp.path().join(".energize")).unwrap();
        fs::write(
            tmp.path().join(".energize/state.json"),
            "{ this is not json",
        )
        .unwrap();
        let err = StateStore::load(tmp.path()).unwrap_err();
        assert!(err.contains("CORRUPT"), "got: {err}");
    }

    #[test]
    fn load_rejects_valid_json_with_the_wrong_shape() {
        // A file that PARSES as valid JSON but doesn't match the expected shape
        // (`data` must be an object/map, not e.g. a bare string). Must be rejected the same
        // CORRUPT way as unparseable JSON, not panic or silently produce a garbage store.
        let tmp = tempfile::tempdir().unwrap();
        fs::create_dir_all(tmp.path().join(".energize")).unwrap();
        fs::write(
            tmp.path().join(".energize/state.json"),
            r#"{"version": 1, "data": "not-a-map"}"#,
        )
        .unwrap();
        let err = StateStore::load(tmp.path()).unwrap_err();
        assert!(err.contains("CORRUPT"), "got: {err}");
    }

    #[test]
    fn load_ignores_unknown_top_level_fields_and_a_later_write_drops_them() {
        // `StateFile` has no
        // `#[serde(deny_unknown_fields)]`, so an unrecognized top-level field is silently
        // accepted on load — and then silently DROPPED the next time this project's state is
        // written, since `flush` only ever serializes the known `version`/`data` fields. This is
        // intentional, not a bug: forward/backward compatibility for the state schema is gated
        // by the `version` field (see `load_rejects_future_version`), not by preserving unknown
        // fields — a real schema addition bumps `STATE_VERSION`, at which point THIS nrg refuses
        // to load it at all rather than silently mangling it. This test documents the current,
        // intentional ignore-and-drop behavior for an unversioned/unbumped stray field, so a
        // future change to this contract is a deliberate, visible decision rather than an
        // accidental regression nobody notices.
        let tmp = tempfile::tempdir().unwrap();
        fs::create_dir_all(tmp.path().join(".energize")).unwrap();
        fs::write(
            tmp.path().join(".energize/state.json"),
            r#"{"version": 1, "data": {"k": "v"}, "future_field": {"nested": true}}"#,
        )
        .unwrap();

        let mut s = StateStore::load(tmp.path()).unwrap();
        assert_eq!(
            s.get("k"),
            Some("v".to_string()),
            "known data must still load correctly"
        );

        // Any write re-serializes only the known fields — `future_field` is gone afterward.
        s.set("another", "value").unwrap();
        let raw = fs::read_to_string(tmp.path().join(".energize/state.json")).unwrap();
        assert!(
            !raw.contains("future_field"),
            "an unknown field must be dropped on the next write, not silently preserved: {raw}"
        );
    }

    #[test]
    fn the_documented_bak_recovery_workflow_actually_restores_a_working_state_file() {
        // The CORRUPT-state error message
        // (see `StateStore::load` above) points the operator at `state.json.bak` and says
        // "inspect or restore it... Once fixed, re-run." This test proves that documented manual
        // recovery step — copying the backup back over the corrupted file — actually works, by
        // performing it exactly the way an operator following that message would: no code
        // change, just `fs::copy(bak, state.json)`.
        let tmp = tempfile::tempdir().unwrap();

        // Two writes: the FIRST creates state.json with no `.bak` yet (nothing to back up);
        // the SECOND is the one that snapshots the pre-write content into `.bak` (see `flush`'s
        // "if path.exists() { fs::copy(...) }"), so `.bak` ends up holding the state as it was
        // right after the first write.
        {
            let mut s = StateStore::load(tmp.path()).unwrap();
            s.set("app.version", "v1").unwrap();
            s.set("app.image", "ghcr.io/x:v2").unwrap(); // triggers the .bak snapshot of v1's state
        }
        let bak_path = tmp.path().join(".energize/state.json.bak");
        assert!(
            bak_path.exists(),
            "a .bak must exist after the second write"
        );

        // Corrupt the live file (simulating disk corruption / a bad manual edit).
        let state_path = tmp.path().join(".energize/state.json");
        fs::write(&state_path, "{ not valid json at all").unwrap();
        let err = StateStore::load(tmp.path()).unwrap_err();
        assert!(err.contains("CORRUPT"), "got: {err}");
        assert!(
            err.contains("state.json.bak"),
            "the error must point at the backup path: {err}"
        );

        // Perform the documented recovery: restore state.json FROM state.json.bak.
        fs::copy(&bak_path, &state_path).unwrap();

        // The recovered file must load cleanly and hold the state as of the backup snapshot
        // (i.e. right after the FIRST write — "app.image" was set only in the second write,
        // which is what corrupted the live file and is now lost, exactly as expected of a
        // backup that's "one flush behind").
        let recovered = StateStore::load(tmp.path())
            .expect("recovered state must load cleanly (an empty/corrupt backup would fail here)");
        assert_eq!(recovered.get("app.version"), Some("v1".to_string()));
        assert_eq!(
            recovered.get("app.image"),
            None,
            "the backup is one flush behind by design — it must NOT contain the write that \
             corrupted the live file"
        );
    }

    #[test]
    fn set_persists_and_reloads() {
        let tmp = tempfile::tempdir().unwrap();
        {
            let mut s = StateStore::load(tmp.path()).unwrap();
            s.set("app.version", "v42").unwrap();
            s.set("app.image", "ghcr.io/x:v42").unwrap();
            s.del("app.image").unwrap();
        }
        let s2 = StateStore::load(tmp.path()).unwrap();
        assert_eq!(s2.get("app.version"), Some("v42".to_string()));
        assert_eq!(s2.get("app.image"), None);
        // No leftover temp files (unique-named temps are renamed away on success).
        let leftover: Vec<_> = fs::read_dir(tmp.path().join(".energize"))
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().contains(".tmp"))
            .collect();
        assert!(
            leftover.is_empty(),
            "no temp state files should remain: {leftover:?}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn state_file_is_written_0600() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let mut s = StateStore::load(tmp.path()).unwrap();
        s.set("db_pw", "supersecretvalue").unwrap();
        let mode = fs::metadata(tmp.path().join(".energize/state.json"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(
            mode, 0o600,
            "state.json must be owner-only (secrets may be stored)"
        );
        // A second write (which makes a .bak) must also keep the backup owner-only.
        s.set("db_pw2", "anothersecretvalue").unwrap();
        let bmode = fs::metadata(tmp.path().join(".energize/state.json.bak"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(bmode, 0o600, "state.json.bak must be owner-only too");
    }

    #[test]
    fn ephemeral_set_does_not_touch_disk() {
        let mut s = StateStore::ephemeral();
        s.set("k", "v").unwrap();
        assert_eq!(s.get("k"), Some("v".to_string()));
    }

    #[test]
    fn services_discovered_from_version_keys() {
        let mut s = StateStore::ephemeral();
        s.set("app.version", "v1").unwrap();
        s.set("app.image", "ghcr.io/x:v1").unwrap();
        s.set("worker.version", "v2").unwrap();
        assert_eq!(s.services(), vec!["app".to_string(), "worker".to_string()]);
    }

    #[test]
    fn hosts_for_handles_dotted_and_at_sign_host_names() {
        let mut s = StateStore::ephemeral();
        s.set("app.target.deploy@web1.example.com", "localhost:13000")
            .unwrap();
        s.set("app.target.deploy@web2.example.com", "localhost:13010")
            .unwrap();
        assert_eq!(
            s.hosts_for("app"),
            vec![
                "deploy@web1.example.com".to_string(),
                "deploy@web2.example.com".to_string()
            ]
        );
    }

    #[test]
    fn is_valid_dest_name_rejects_path_traversal_and_separators() {
        assert!(is_valid_dest_name("staging"));
        assert!(is_valid_dest_name("prod-2"));
        assert!(is_valid_dest_name("prod_2"));
        assert!(!is_valid_dest_name(""));
        assert!(!is_valid_dest_name("../etc"));
        assert!(!is_valid_dest_name("a/b"));
        assert!(!is_valid_dest_name("a.b"));
        assert!(!is_valid_dest_name(" staging"));
    }

    #[test]
    fn with_dest_none_and_default_are_identical_to_no_destination() {
        // Backward compatibility: a project that never passes --dest must see EXACTLY the same
        // keys, whether or not `with_dest` was ever called.
        let mut plain = StateStore::ephemeral();
        plain.set("app.version", "v1").unwrap();

        let mut via_none = StateStore::ephemeral().with_dest(None);
        via_none.set("app.version", "v1").unwrap();
        assert_eq!(plain.all(), via_none.all());

        let mut via_default = StateStore::ephemeral().with_dest(Some("default".to_string()));
        via_default.set("app.version", "v1").unwrap();
        assert_eq!(plain.all(), via_default.all());
        assert_eq!(via_default.dest(), None);
    }

    #[test]
    fn destinations_are_isolated_under_one_shared_state_file() {
        let tmp = tempfile::tempdir().unwrap();
        {
            let mut default = StateStore::load(tmp.path()).unwrap();
            default.set("app.version", "v1-default").unwrap();
        }
        {
            let mut staging = StateStore::load(tmp.path())
                .unwrap()
                .with_dest(Some("staging".into()));
            staging.set("app.version", "v1-staging").unwrap();
        }
        // Each destination only ever sees its OWN version of "app.version".
        let default = StateStore::load(tmp.path()).unwrap();
        assert_eq!(default.get("app.version"), Some("v1-default".to_string()));
        let staging = StateStore::load(tmp.path())
            .unwrap()
            .with_dest(Some("staging".into()));
        assert_eq!(staging.get("app.version"), Some("v1-staging".to_string()));

        // Both live in the SAME state.json — the raw on-disk keys are namespaced.
        let raw = fs::read_to_string(tmp.path().join(".energize/state.json")).unwrap();
        assert!(
            raw.contains("\"app.version\": \"v1-default\""),
            "got: {raw}"
        );
        assert!(
            raw.contains("\"staging/app.version\": \"v1-staging\""),
            "got: {raw}"
        );

        // services()/hosts_for() never cross a namespace boundary.
        assert_eq!(default.services(), vec!["app".to_string()]);
        assert_eq!(staging.services(), vec!["app".to_string()]);
    }

    #[test]
    fn a_second_destination_does_not_appear_in_the_defaults_services_or_all() {
        // A named destination's keys must never leak into the default namespace's services()/
        // all() (or vice versa), even though both live in the same on-disk state.json.
        let tmp = tempfile::tempdir().unwrap();
        let mut default = StateStore::load(tmp.path()).unwrap();
        default.set("app.version", "v1").unwrap();
        let mut staging = StateStore::load(tmp.path())
            .unwrap()
            .with_dest(Some("staging".into()));
        staging.set("app.version", "v2").unwrap();
        staging.set("worker.version", "v3").unwrap();

        let default = StateStore::load(tmp.path()).unwrap();
        assert_eq!(
            default.services(),
            vec!["app".to_string()],
            "staging's worker must not leak in"
        );
        assert_eq!(default.all().get("app.version"), Some(&"v1".to_string()));
        assert_eq!(
            default.all().len(),
            1,
            "staging's keys must not appear in default's all()"
        );

        let staging = StateStore::load(tmp.path())
            .unwrap()
            .with_dest(Some("staging".into()));
        assert_eq!(
            staging.services(),
            vec!["app".to_string(), "worker".to_string()]
        );
        assert_eq!(staging.all().get("app.version"), Some(&"v2".to_string()));
    }

    #[test]
    fn set_and_del_refuse_a_key_containing_a_slash() {
        // '/' is the on-disk namespace separator. Without this refusal, a
        // DEFAULT-namespace `set("staging/app.version", ...)` would write the EXACT raw key a
        // real `--dest staging` run reads/writes, silently clobbering a named destination's data
        // from the default namespace (and vice versa for a named store writing e.g.
        // "other-dest/x"). Refusing outright at the write boundary closes this off completely,
        // rather than merely hiding it from services()/all() while still allowing the write.
        let mut s = StateStore::ephemeral();
        let err = s.set("staging/app.version", "v1").unwrap_err();
        assert!(err.contains('/'), "got: {err}");
        assert_eq!(
            s.get("staging/app.version"),
            None,
            "the rejected set must not have landed"
        );

        let mut staging = StateStore::ephemeral().with_dest(Some("staging".to_string()));
        let err = staging.del("other/key").unwrap_err();
        assert!(err.contains('/'), "got: {err}");
    }

    #[test]
    fn get_never_resolves_a_slash_key_even_if_one_exists_on_disk() {
        // Defense in depth for a slash key that reaches disk some OTHER way (e.g. a state.json
        // hand-edited before this refusal existed) — `get` must still refuse to resolve it,
        // rather than transparently reading a different namespace's raw on-disk key.
        let tmp = tempfile::tempdir().unwrap();
        fs::create_dir_all(tmp.path().join(".energize")).unwrap();
        fs::write(
            tmp.path().join(".energize/state.json"),
            r#"{"version": 1, "data": {"staging/app.version": "v-staging"}}"#,
        )
        .unwrap();
        let default = StateStore::load(tmp.path()).unwrap();
        assert_eq!(
            default.get("staging/app.version"),
            None,
            "the default namespace must never resolve another destination's raw on-disk key"
        );
    }

    #[test]
    fn all_and_services_ignore_a_legacy_slash_key_even_within_its_own_named_destination() {
        // A hand-edited/legacy raw key like "staging/a/b" would,
        // before the fix, surface as "a/b" in staging's own services()/all() even though get()/set()
        // (via key_is_namespace_safe) refuse to ever resolve or write such a key — an asymmetry
        // between "namespace membership" and "namespace-safe key" that strip_ns must close too.
        let tmp = tempfile::tempdir().unwrap();
        fs::create_dir_all(tmp.path().join(".energize")).unwrap();
        fs::write(
            tmp.path().join(".energize/state.json"),
            r#"{"version": 1, "data": {"staging/a/b.version": "legacy", "staging/app.version": "v1"}}"#,
        )
        .unwrap();
        let staging = StateStore::load(tmp.path())
            .unwrap()
            .with_dest(Some("staging".to_string()));
        assert_eq!(
            staging.services(),
            vec!["app".to_string()],
            "a legacy slash-containing remainder must not surface as a service"
        );
        assert_eq!(
            staging.all().len(),
            1,
            "the legacy slash key must not appear in all()"
        );
    }

    #[test]
    fn hosts_for_does_not_cross_services() {
        let mut s = StateStore::ephemeral();
        s.set("app.target.web1", "localhost:1").unwrap();
        s.set("worker.target.web1", "localhost:2").unwrap();
        assert_eq!(s.hosts_for("app"), vec!["web1".to_string()]);
    }

    #[test]
    fn set_merges_concurrent_external_writes() {
        // Regression for the re-entrant nested-nrg lost-update bug: a stale in-memory store
        // must reload before flushing so it doesn't clobber another writer's keys.
        let tmp = tempfile::tempdir().unwrap();
        let mut parent = StateStore::load(tmp.path()).unwrap();
        parent.set("a", "1").unwrap(); // disk {a}
        {
            // Simulate a nested `nrg` writing `b` independently between the parent's writes.
            let mut child = StateStore::load(tmp.path()).unwrap();
            child.set("b", "2").unwrap(); // disk {a,b}
        }
        // Parent's in-memory map is still {a}; setting `c` must reload {a,b} first.
        parent.set("c", "3").unwrap();
        let final_state = StateStore::load(tmp.path()).unwrap();
        assert_eq!(final_state.get("a"), Some("1".into()));
        assert_eq!(
            final_state.get("b"),
            Some("2".into()),
            "nested write must not be lost"
        );
        assert_eq!(final_state.get("c"), Some("3".into()));
    }

    #[test]
    fn overlay_seeds_from_disk_but_never_writes() {
        let tmp = tempfile::tempdir().unwrap();
        {
            let mut s = StateStore::load(tmp.path()).unwrap();
            s.set("seeded", "yes").unwrap();
        }
        let mut overlay = StateStore::load_overlay(tmp.path()).unwrap();
        assert_eq!(overlay.get("seeded"), Some("yes".into())); // seeded from disk
        overlay.set("ghost", "1").unwrap(); // mutates memory only
        assert_eq!(overlay.get("ghost"), Some("1".into()));
        // Disk is untouched: a fresh load doesn't see `ghost`.
        let disk = StateStore::load(tmp.path()).unwrap();
        assert_eq!(disk.get("ghost"), None);
    }

    #[test]
    fn load_rejects_future_version() {
        let tmp = tempfile::tempdir().unwrap();
        fs::create_dir_all(tmp.path().join(".energize")).unwrap();
        fs::write(
            tmp.path().join(".energize/state.json"),
            r#"{"version": 999, "data": {}}"#,
        )
        .unwrap();
        let err = StateStore::load(tmp.path()).unwrap_err();
        assert!(err.contains("version 999"), "got: {err}");
    }

    #[test]
    fn exclusive_lock_blocks_second_acquire() {
        let tmp = tempfile::tempdir().unwrap();
        let mut l1 = open_lock(tmp.path()).unwrap();
        let _g1 = l1.write().unwrap(); // hold exclusive
        let mut l2 = open_lock(tmp.path()).unwrap();
        assert!(
            l2.try_write().is_err(),
            "second acquire must not succeed while held"
        );
    }

    #[test]
    fn reentrancy_detected_by_matching_env_and_live_pid() {
        let tmp = tempfile::tempdir().unwrap();
        let key = lock_key(tmp.path());
        // This test process's own PID is, by definition, alive right now.
        let env_val = lock_env_value(&key);
        assert!(
            lock_is_reentrant(&key, Some(&env_val)),
            "same root + this process's own (live) PID must be reentrant"
        );
        assert!(!lock_is_reentrant(&key, None));
        assert!(!lock_is_reentrant(
            &key,
            Some(&format!("/some/other/root#{}", std::process::id()))
        ));
    }

    #[test]
    fn reentrancy_rejects_a_stale_pid_even_with_a_matching_root() {
        // A leaked env var that
        // still names the right root but whose recorded PID is long dead (e.g. a CI runner that
        // doesn't reset its environment between unrelated job steps) must NOT be treated as
        // reentrant — that would let a genuinely concurrent, unrelated run skip the lock
        // entirely. 999_999_999 is far beyond any real PID on any common OS (Linux's own hard
        // ceiling, PID_MAX_LIMIT, is 4_194_304 on 64-bit; the actual default pid_max is far
        // lower, 32_768), so `kill -0` on it always fails with ESRCH.
        let tmp = tempfile::tempdir().unwrap();
        let key = lock_key(tmp.path());
        let stale = format!("{key}#999999999");
        assert!(
            !lock_is_reentrant(&key, Some(&stale)),
            "a leaked env var naming a dead PID must not be treated as reentrant"
        );
    }

    #[test]
    fn reentrancy_rejects_malformed_env_values() {
        let tmp = tempfile::tempdir().unwrap();
        let key = lock_key(tmp.path());
        // No "#pid" suffix at all (e.g. a value from before this fix, or hand-crafted).
        assert!(!lock_is_reentrant(&key, Some(&key)));
        // A non-numeric suffix.
        assert!(!lock_is_reentrant(&key, Some(&format!("{key}#notanumber"))));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn proc_dir_existence_is_permission_proof_unlike_kill_0() {
        // `kill -0 <pid>` fails with a nonzero exit for BOTH "no such
        // process" (ESRCH) and "process exists but is owned by a different user" (EPERM) —
        // indistinguishable by exit code alone. That EPERM ambiguity is exactly why
        // `pid_is_alive` checks `/proc/<pid>` existence on Linux instead of `kill -0`: a nested
        // `nrg` spawned under a different UID than its (live) ancestor (e.g. a
        // `pre_deploy_cmd` hook running `sudo -u deploy nrg ...`) would otherwise wrongly see
        // its live parent reported as dead and deadlock on the flock the parent still holds.
        //
        // This test proves the underlying OS property the fix relies on, rather than calling
        // `pid_is_alive` directly: this test PROCESS runs as whatever UID invoked `cargo test`,
        // and root's own `kill -0`/`/proc` access bypasses ALL permission checks regardless of
        // the target's owner — so calling `pid_is_alive` from this process can never exercise
        // the EPERM branch at all, no matter which implementation is behind it. To actually
        // cross a UID boundary, the CHECK itself must run under a dropped-privilege subprocess,
        // checking a target (this test process's own PID) it does NOT own — exactly what's done
        // below. Requires CAP_SETUID (in practice, root) to drop privileges; skips
        // gracefully otherwise, matching this codebase's established pattern for
        // environment-dependent tests (see tests/secrets_age.rs).
        //
        // This repo's actual CI (`.github/workflows/ci.yml`, `ubuntu-latest`)
        // runs `cargo test` as the default non-root `runner` user — only the "Install age" step
        // escalates via `sudo`, the test step does not — so `setpriv` fails outright and this
        // test silently self-skips on EVERY real CI run. It only ever exercises the EPERM branch
        // when run as root, i.e. locally in a root-shell sandbox like this one. Treat it as
        // local/sandbox-only coverage of the underlying OS property, not as CI-verified.
        if !std::process::Command::new("setpriv")
            .args(["--reuid=65534", "--regid=65534", "--clear-groups", "true"])
            .status()
            .map(|s| s.success())
            .unwrap_or(false)
        {
            eprintln!("skipping: setpriv/CAP_SETUID not available in this environment");
            return;
        }

        let my_pid = std::process::id().to_string();

        // `kill -0` from an unprivileged, unrelated uid against THIS (definitely alive) process
        // must fail — proving the ambiguity `pid_is_alive`'s doc comment describes actually
        // exists on this system, i.e. that `kill_probe` alone would be wrong here.
        let kill_status = std::process::Command::new("setpriv")
            .args([
                "--reuid=65534",
                "--regid=65534",
                "--clear-groups",
                "kill",
                "-0",
                &my_pid,
            ])
            .status()
            .unwrap();
        assert!(
            !kill_status.success(),
            "expected `kill -0` across a uid boundary to fail (EPERM) against a live process"
        );

        // `/proc/<pid>` existence from the SAME unprivileged, unrelated uid must still succeed —
        // this is the property `pid_is_alive`'s Linux fast path relies on to avoid the EPERM gap.
        let proc_status = std::process::Command::new("setpriv")
            .args([
                "--reuid=65534",
                "--regid=65534",
                "--clear-groups",
                "test",
                "-d",
                &format!("/proc/{my_pid}"),
            ])
            .status()
            .unwrap();
        assert!(
            proc_status.success(),
            "/proc/<pid> existence must be permission-proof across a uid boundary"
        );
    }
}
