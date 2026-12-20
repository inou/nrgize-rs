import "std/docker" as docker;
import "std/retention" as retention;
// check_schema_version_for_undo — rollback's pre-flight for a release that saved a schema-version
// probe: the database must still be at the version that release left it at. THROWS (a refusal,
// nothing changed) if it moved or cannot be read. Runs one throwaway container on `host`.
fn check_schema_version_for_undo(service, host, undo_image, probe_cmd, expected, undo_envs, undo_network) {
    print("\n--- Schema version check before rolling back ---");
    print("    expecting version " + expected + " (left by " + retention::extract_version(undo_image) + ")");
    let now = "";
    try {
        now = probe_schema_version(host, undo_image, probe_cmd, undo_envs, undo_network);
    } catch (perr) {
        throw "Refusing to undo the migration of " + service + ": the current schema version could not be " +
              "read (" + perr + "). Nothing was changed. Run the rollback without undo_pre_deploy to " +
              "roll back the containers only.";
    }
    if !is_dry_run() && now != expected {
        throw "Refusing to undo the migration of " + service + ": the database is at version " + now +
              ", but " + retention::extract_version(undo_image) + " left it at " + expected + ", so the database " +
              "has moved since that release was deployed and its saved undo may not fit. Nothing was " +
              "changed. Run the rollback without undo_pre_deploy to roll back the containers only.";
    }
}

// probe_schema_version — run the schema-version command once on `host` in a throwaway container
// of `image` and return the version token ("" in a dry run). THROWS if the command fails or its
// output has no usable token. The token ends up inside a shell command (`{before}`), so the
// character check in parse_version_token is a security boundary.
fn probe_schema_version(host, image, cmd, envs, network) {
    let r = docker::docker_run_once(host, image, cmd, #{ envs: envs, network: network });
    if !r.ok {
        throw "The schema-version command failed on " + host + ":\n" + r.stderr;
    }
    if is_dry_run() { return ""; }
    parse_version_token(r.stdout, host)
}

// parse_version_token — the last whitespace-separated word of the last non-empty line, which must
// match ^[A-Za-z0-9._:+-]{1,128}$.
private fn parse_version_token(out, host) {
    let last = "";
    for line in out.split("\n") {
        let t = line;
        t.trim();
        if t != "" { last = t; }
    }
    if last == "" {
        throw "The schema-version command printed nothing on " + host + ".";
    }
    let words = last.split();
    let tok = words[words.len() - 1];
    let allowed = "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789._:+-";
    let alnum = "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789";
    let digits = "0123456789";
    let good = tok.len() >= 1 && tok.len() <= 128;
    let has_digit = false;
    if good {
        let first = true;
        for c in tok.chars() {
            if !allowed.contains(c) { good = false; }
            if first && !alnum.contains(c) { good = false; }
            if digits.contains(c) { has_digit = true; }
            first = false;
        }
    }
    // Must start with a letter or digit (so it can never be read as an option like -rf) and
    // contain a digit (rejects noise words such as `done` or `deprecated`).
    if !has_digit { good = false; }
    if !good {
        // Never echo the raw output: control bytes would reach the terminal.
        let shown = "";
        let n = 0;
        for c in tok.chars() {
            if n >= 40 { shown += "..."; break; }
            let code = c.to_int();
            shown += if code >= 32 && code < 127 { c.to_string() } else { "?" };
            n += 1;
        }
        throw "The schema-version command on " + host + " did not end in a usable version (last word: " +
              tok.len() + " characters, shown as `" + shown + "`). The version is the last word of the last " +
              "output line; it must start with a letter or digit, contain a digit, and only use letters, " +
              "digits and . _ : + - (1 to 128 characters).";
    }
    tok
}

// run_saved_undo — rollback()'s opt-in undo. ONE throwaway container from the rolled-back
// release's image on `host`, with that release's saved envs/network, via the same
// docker_run_once pre_deploy uses. Never throws: returns "" on success, otherwise a short error
// (and has already printed the details).
fn run_saved_undo(host, undo_image, undo_cmd, undo_envs, undo_network) {
    // The command is deliberately NOT printed here: the saved config can hold a revealed secret,
    // and the redaction list is built from it. A label stands in for it.
    let label = "the pre_deploy_undo saved with " + retention::extract_version(undo_image);
    print("\n--- Undo pre-deploy of " + retention::extract_version(undo_image) + " (" + undo_image + ") on " + host + " ---");
    print("    running " + label);
    print("    If this step is interrupted, the migration may be half-undone: check the database by hand.");
    let ok = false;
    let err = "";
    try {
        let r = docker::docker_run_once(host, undo_image, undo_cmd, #{ envs: undo_envs, network: undo_network });
        ok = r.ok;
        err = r.stderr;
    } catch (e) {
        err = "" + e;
    }
    if ok { return ""; }
    print("  [ERROR] " + label + " FAILED on " + host + ":");
    print("    " + err);
    print("    The database may STILL HAVE THE NEW SCHEMA. Check it and undo the migration by hand.");
    label + " failed on " + host + ": " + err + " The database may still have the new schema; undo it by hand."
}
