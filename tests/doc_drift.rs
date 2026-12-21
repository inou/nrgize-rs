//! Doc-drift regression test: docs must not silently fall behind the code.
//!
//! Checks for missing reference entries and broken examples:
//!   a. every Rhai builtin registered in `src/engine/**` is documented in `docs/builtins.md`;
//!   b. every public `lib/*.rhai` fn / embedded module is documented in `docs/stdlib.md`;
//!   c. every subcommand and `--long-flag` in `nrg --help` is in `docs/cli.md`, and every flag on
//!      an `nrg ...` invocation in `README.md` or any `docs/*.md` exists in the CLI;
//!   d. relative markdown links and `#anchors` (GitHub slug rules) resolve;
//!   e. every docs page has valid just-the-docs front matter (title, nav order, real parent).
//!   f. Rhai snippets parse, starter and production rollouts produce plans and local contracts run.

use assert_cmd::Command;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

fn root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

fn read(rel: &str) -> String {
    fs::read_to_string(root().join(rel)).unwrap_or_else(|e| panic!("cannot read {rel}: {e}"))
}

fn is_ident(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

/// True if `name` occurs in `text` as a whole identifier (not as part of a longer one).
fn mentions(text: &str, name: &str) -> bool {
    let mut start = 0;
    while let Some(i) = text[start..].find(name) {
        let s = start + i;
        let e = s + name.len();
        let before = text[..s].chars().next_back();
        let after = text[e..].chars().next();
        if !before.is_some_and(is_ident) && !after.is_some_and(is_ident) {
            return true;
        }
        start = e;
    }
    false
}

fn walk(dir: &Path, ext: &str, out: &mut Vec<PathBuf>) {
    for entry in fs::read_dir(dir).unwrap().flatten() {
        let p = entry.path();
        if p.is_dir() {
            walk(&p, ext, out);
        } else if p.extension().is_some_and(|e| e == ext) {
            out.push(p);
        }
    }
}

// ---------------------------------------------------------------- a. builtins

/// Registered names that are intentionally not documented as builtins in `docs/builtins.md`.
/// - "+": operator overloads on `Secret` (secret.rs), not callable builtins.
const BUILTIN_ALLOWLIST: &[&str] = &["+"];

fn quoted_literal(s: &str) -> Option<String> {
    let s = s.trim_start();
    let rest = s.strip_prefix('"')?;
    Some(rest[..rest.find('"')?].to_string())
}

/// The part of an engine source file that is not its `#[cfg(test)] mod ...` block. File-top
/// `#[cfg(test)] use ...` lines and `#[cfg(test)]` helper items (runner.rs) are not module cuts.
fn non_test_body<'a>(rel: &str, src: &'a str) -> &'a str {
    let mut from = 0;
    while let Some(i) = src[from..].find("#[cfg(test)]") {
        let at = from + i;
        let after = at + "#[cfg(test)]".len();
        if src[after..].trim_start().starts_with("mod ") {
            let tail = &src[at..];
            // Sanity: the test module must be the last thing in the file; production items at
            // column 0 after it would be silently skipped.
            for line in tail.lines().skip(1) {
                assert!(
                    !(line.starts_with("pub fn ")
                        || line.starts_with("fn ")
                        || line.starts_with("impl ")
                        || line.starts_with("pub struct ")),
                    "{rel}: production item after the `#[cfg(test)] mod`: {line:?}"
                );
            }
            return &src[..at];
        }
        from = after;
    }
    src
}

#[test]
fn non_test_body_cuts_only_at_a_test_module() {
    let top_use = "#[cfg(test)]\nuse foo::Bar;\nfn real() {}\n";
    assert_eq!(
        non_test_body("x.rs", top_use),
        top_use,
        "file-top cfg(test) use must not cut"
    );

    let with_mod = "fn real() {}\n#[cfg(test)]\nmod tests {\n    fn t() {}\n}\n";
    assert_eq!(non_test_body("x.rs", with_mod), "fn real() {}\n");

    let both = "#[cfg(test)]\nuse foo::Bar;\nfn real() {}\n#[cfg(test)]\nmod tests {}\n";
    assert_eq!(
        non_test_body("x.rs", both),
        "#[cfg(test)]\nuse foo::Bar;\nfn real() {}\n"
    );
}

/// Names registered with `engine.register_fn(` in non-test engine code. Handles the name on the
/// following line and the `for (name, _) in [("a", ..), ("b", ..)]` loop in `builtins/transfer.rs`.
fn registered_builtins() -> BTreeMap<String, String> {
    let mut files = Vec::new();
    walk(&root().join("src/engine"), "rs", &mut files);
    let mut out = BTreeMap::new();
    for f in files {
        let rel_path = f.strip_prefix(root()).unwrap();
        // Test-only source (e.g. src/engine/eval/tests/*.rs) is not product code.
        if rel_path.components().any(|c| c.as_os_str() == "tests") {
            continue;
        }
        let rel = rel_path.display().to_string();
        let src = fs::read_to_string(&f).unwrap();
        let body = non_test_body(&rel, &src);
        let mut search = 0;
        while let Some(i) = body[search..].find("register_fn(") {
            let after = search + i + "register_fn(".len();
            search = after;
            let arg = body[after..].trim_start();
            if let Some(n) = quoted_literal(arg) {
                out.insert(n, rel.clone());
            } else if arg.starts_with("name,") {
                // Loop registration: find the nearest preceding `for (name, ...) in [ ... ]`.
                let head = &body[..after];
                let f_idx = head.rfind("for (name,").unwrap_or_else(|| {
                    panic!("{rel}: `register_fn(name, ..)` without a `for (name, ..)` loop")
                });
                let list = &body[f_idx..after];
                let list = &list[list.find('[').unwrap()..];
                let list = &list[..list.find(']').unwrap()];
                for chunk in list.split("(\"").skip(1) {
                    let n = &chunk[..chunk.find('"').unwrap()];
                    out.insert(n.to_string(), rel.clone());
                }
            } else {
                panic!(
                    "{rel}: cannot determine registered name near `{}`",
                    &arg[..arg.len().min(40)]
                );
            }
        }
    }
    out
}

#[test]
fn every_registered_builtin_is_documented_in_builtins_md() {
    let doc = read("docs/builtins.md");
    let names = registered_builtins();
    assert!(
        names.len() > 40,
        "parser found only {} builtins; it is broken",
        names.len()
    );
    for (name, file) in &names {
        if BUILTIN_ALLOWLIST.contains(&name.as_str()) {
            continue;
        }
        assert!(
            mentions(&doc, name),
            "builtin `{name}` (registered in {file}) is not mentioned in docs/builtins.md; \
             document it there (or add it to BUILTIN_ALLOWLIST in tests/doc_drift.rs with a reason)"
        );
    }
}

// ---------------------------------------------------------------- b. stdlib

/// Public (non-`private`) top-level fn names in a `.rhai` source.
fn public_fns(src: &str) -> Vec<String> {
    src.lines()
        .filter_map(|l| {
            let rest = l.strip_prefix("fn ")?;
            let end = rest.find('(')?;
            Some(rest[..end].trim().to_string())
        })
        .collect()
}

/// The stdlib reference: it alone must name every public fn.
const STDLIB_DOCS: &[&str] = &["docs/stdlib.md"];

#[test]
fn every_public_stdlib_fn_is_documented() {
    let docs: Vec<(String, String)> = STDLIB_DOCS
        .iter()
        .map(|d| (d.to_string(), read(d)))
        .collect();
    let mut files = Vec::new();
    walk(&root().join("lib"), "rhai", &mut files);
    // top-level lib/*.rhai only (lib/examples are sample projects, not modules)
    files.retain(|f| f.parent() == Some(root().join("lib").as_path()));
    assert!(files.len() >= 13, "found only {} lib modules", files.len());
    for f in files {
        let module = f.file_stem().unwrap().to_string_lossy().to_string();
        let src = fs::read_to_string(&f).unwrap();
        for name in public_fns(&src) {
            assert!(
                docs.iter().any(|(_, t)| mentions(t, &name)),
                "public fn `{name}` in lib/{module}.rhai is not mentioned in any of {STDLIB_DOCS:?}; \
                 document it in docs/stdlib.md (or make it `private fn`)"
            );
        }
    }
}

#[test]
fn every_embedded_module_is_mentioned_in_stdlib_md() {
    let doc = read("docs/stdlib.md");
    let src = read("src/engine/stdlib.rs");
    let start = src.find("const EMBEDDED").expect("EMBEDDED not found");
    let block = &src[start..src[start..].find("];").unwrap() + start];
    let mut found = 0;
    for chunk in block.split("include_str!(\"../../lib/").skip(1) {
        let m = &chunk[..chunk.find(".rhai").unwrap()];
        found += 1;
        assert!(
            doc.contains(&format!("std/{m}")),
            "embedded module `std/{m}` (src/engine/stdlib.rs) is not mentioned in docs/stdlib.md; add it"
        );
    }
    assert!(found >= 13, "parsed only {found} embedded modules");
}

// ---------------------------------------------------------------- c. CLI

fn help(args: &[&str]) -> String {
    let out = Command::cargo_bin("nrg")
        .unwrap()
        .args(args)
        .arg("--help")
        .output()
        .unwrap();
    assert!(out.status.success(), "nrg {args:?} --help failed");
    String::from_utf8_lossy(&out.stdout).into_owned()
}

/// (subcommand paths, long flags) discovered by walking `--help` recursively.
fn cli_surface() -> (BTreeSet<Vec<String>>, BTreeSet<String>) {
    let mut cmds = BTreeSet::new();
    let mut flags = BTreeSet::new();
    let mut stack: Vec<Vec<String>> = vec![vec![]];
    while let Some(path) = stack.pop() {
        let args: Vec<&str> = path.iter().map(String::as_str).collect();
        let text = help(&args);
        let mut section = "";
        for line in text.lines() {
            if !line.starts_with(' ') && line.ends_with(':') {
                section = if line.starts_with("Commands") {
                    "cmds"
                } else if line.starts_with("Options") {
                    "opts"
                } else {
                    ""
                };
                continue;
            }
            match section {
                "cmds" if line.starts_with("  ") && !line.starts_with("   ") => {
                    let name = line.split_whitespace().next().unwrap();
                    if name != "help" {
                        let mut p = path.clone();
                        p.push(name.to_string());
                        cmds.insert(p.clone());
                        stack.push(p);
                    }
                }
                "opts" => {
                    if let Some(i) = line.find("--") {
                        let tok: String = line[i..]
                            .chars()
                            .take_while(|c| c.is_alphanumeric() || *c == '-' || *c == '_')
                            .collect();
                        // option lines look like `  -y, --yes` or `      --host <HOST>`;
                        // prose continuation lines never start with `-`.
                        if tok.len() > 2 && line.trim_start().starts_with('-') {
                            flags.insert(tok);
                        }
                    }
                }
                _ => {}
            }
        }
    }
    (cmds, flags)
}

/// Flags of other tools that legitimately appear next to `nrg` in cli.md examples.
/// - "--path": `mise ... --path` style invocations.
const CLI_DOC_FLAG_ALLOWLIST: &[&str] = &["--path"];

#[test]
fn every_cli_subcommand_and_flag_is_documented_in_cli_md() {
    let doc = read("docs/cli.md");
    let (cmds, flags) = cli_surface();
    assert!(
        cmds.len() >= 15,
        "found only {} subcommands; parser broken",
        cmds.len()
    );
    for c in &cmds {
        let full = format!("nrg {}", c.join(" "));
        assert!(
            doc.contains(&full),
            "subcommand `{full}` is not documented in docs/cli.md; add a section for it"
        );
    }
    for f in flags.iter().filter(|f| *f != "--help") {
        assert!(
            mentions_flag(&doc, f),
            "flag `{f}` (from `nrg ... --help`) is not documented in docs/cli.md; add it"
        );
    }
}

fn mentions_flag(text: &str, flag: &str) -> bool {
    let mut start = 0;
    while let Some(i) = text[start..].find(flag) {
        let e = start + i + flag.len();
        if !text[e..]
            .chars()
            .next()
            .is_some_and(|c| is_ident(c) || c == '-')
        {
            return true;
        }
        start = e;
    }
    false
}

/// Code lines (fenced blocks and inline spans) of a markdown document.
fn code_lines(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut fenced = false;
    for line in text.lines() {
        if line.trim_start().starts_with("```") {
            fenced = !fenced;
            continue;
        }
        if fenced {
            out.push(line.to_string());
        } else {
            for (i, span) in line.split('`').enumerate() {
                if i % 2 == 1 {
                    out.push(span.to_string());
                }
            }
        }
    }
    out
}

#[test]
fn every_flag_on_an_nrg_invocation_in_docs_exists() {
    let (_, flags) = cli_surface();
    let mut known: BTreeSet<String> = flags;
    known.insert("--help".into());
    known.insert("--version".into());
    for (name, doc) in markdown_files() {
        check_nrg_flags(&name, &doc, &known);
    }
}

/// Check current flags only. Historical release notes document removed options too.
fn markdown_files() -> Vec<(String, String)> {
    let mut paths = vec![root().join("README.md")];
    for e in fs::read_dir(root().join("docs")).unwrap().flatten() {
        if e.path().extension().is_some_and(|x| x == "md") {
            paths.push(e.path());
        }
    }
    paths.sort();
    paths
        .into_iter()
        .map(|p| {
            let rel = p.strip_prefix(root()).unwrap().display().to_string();
            let text = fs::read_to_string(&p).unwrap();
            (rel, text)
        })
        .collect()
}

fn check_nrg_flags(name: &str, doc: &str, known: &BTreeSet<String>) {
    for line in code_lines(doc) {
        let words: Vec<&str> = line.split_whitespace().collect();
        let Some(pos) = words.iter().position(|w| *w == "nrg") else {
            continue;
        };
        for w in &words[pos..] {
            if let Some(rest) = w.strip_prefix("--") {
                let tok: String = std::iter::once("--".to_string())
                    .chain(std::iter::once(
                        rest.chars()
                            .take_while(|c| c.is_alphanumeric() || *c == '-' || *c == '_')
                            .collect::<String>(),
                    ))
                    .collect();
                if tok.len() > 2
                    && !known.contains(&tok)
                    && !CLI_DOC_FLAG_ALLOWLIST.contains(&tok.as_str())
                {
                    panic!(
                        "{name} shows `{tok}` on an `nrg` invocation (`{}`) but no such flag exists in \
                         `nrg --help`; fix {name} (or add to CLI_DOC_FLAG_ALLOWLIST in tests/doc_drift.rs)",
                        line.trim()
                    );
                }
            }
        }
    }
}

// ---------------------------------------------------------------- d. links

/// GitHub heading slug: lowercase, drop everything except alphanumerics/space/hyphen/underscore,
/// spaces to hyphens. Inline markup (backticks, emphasis, link syntax) is stripped first.
fn slug(heading: &str) -> String {
    let mut h = String::new();
    let mut chars = heading.trim().chars().peekable();
    // [text](url) -> text
    while let Some(c) = chars.next() {
        if c == '[' {
            let mut t = String::new();
            for c2 in chars.by_ref() {
                if c2 == ']' {
                    break;
                }
                t.push(c2);
            }
            if chars.peek() == Some(&'(') {
                for c2 in chars.by_ref() {
                    if c2 == ')' {
                        break;
                    }
                }
            }
            h.push_str(&t);
        } else {
            h.push(c);
        }
    }
    h.chars()
        .filter(|c| *c != '`' && *c != '*')
        .flat_map(|c| c.to_lowercase())
        .filter(|c| c.is_alphanumeric() || *c == ' ' || *c == '-' || *c == '_')
        .map(|c| if c == ' ' { '-' } else { c })
        .collect()
}

fn anchors(text: &str) -> BTreeSet<String> {
    let mut seen: BTreeMap<String, usize> = BTreeMap::new();
    let mut out = BTreeSet::new();
    let mut fenced = false;
    for line in text.lines() {
        if line.trim_start().starts_with("```") {
            fenced = !fenced;
            continue;
        }
        if fenced {
            continue;
        }
        let t = line.trim_end();
        let hashes = t.chars().take_while(|c| *c == '#').count();
        if (1..=6).contains(&hashes) && t[hashes..].starts_with(' ') {
            let s = slug(t[hashes..].trim().trim_end_matches('#').trim_end());
            let n = seen.entry(s.clone()).or_insert(0);
            out.insert(if *n == 0 { s } else { format!("{s}-{n}") });
            *n += 1;
        }
    }
    out
}

/// Inline link targets `](target)` outside code fences and code spans.
fn link_targets(text: &str) -> Vec<(usize, String)> {
    let mut out = Vec::new();
    let mut fenced = false;
    for (ln, line) in text.lines().enumerate() {
        if line.trim_start().starts_with("```") {
            fenced = !fenced;
            continue;
        }
        if fenced {
            continue;
        }
        // blank out code spans
        let clean: String = line
            .split('`')
            .enumerate()
            .map(|(i, s)| if i % 2 == 1 { "" } else { s })
            .collect::<Vec<_>>()
            .join("`");
        let mut rest = clean.as_str();
        while let Some(i) = rest.find("](") {
            let after = &rest[i + 2..];
            let Some(end) = after.find(')') else { break };
            let target = after[..end]
                .split_whitespace()
                .next()
                .unwrap_or("")
                .to_string();
            out.push((ln + 1, target));
            rest = &after[end..];
        }
    }
    out
}

#[test]
fn relative_markdown_links_and_anchors_resolve() {
    let mut files: Vec<PathBuf> = ["README.md", "CONTRIBUTING.md", "CHANGELOG.md"]
        .iter()
        .map(|f| root().join(f))
        .collect();
    walk(&root().join("docs"), "md", &mut files);
    let mut cache: BTreeMap<PathBuf, BTreeSet<String>> = BTreeMap::new();
    let mut checked = 0;
    for f in &files {
        let rel = f.strip_prefix(root()).unwrap().display().to_string();
        let text = fs::read_to_string(f).unwrap();
        for (ln, target) in link_targets(&text) {
            if target.is_empty() || target.contains("://") || target.starts_with("mailto:") {
                continue;
            }
            let (path_part, anchor) = match target.split_once('#') {
                Some((p, a)) => (p, Some(a)),
                None => (target.as_str(), None),
            };
            let dest = if path_part.is_empty() {
                f.clone()
            } else {
                f.parent().unwrap().join(path_part)
            };
            checked += 1;
            assert!(
                dest.exists(),
                "{rel}:{ln}: link target `{target}` does not exist; fix the link in {rel}"
            );
            if let Some(a) = anchor {
                if dest.extension().is_some_and(|e| e == "md") {
                    let set = cache
                        .entry(dest.clone())
                        .or_insert_with(|| anchors(&fs::read_to_string(&dest).unwrap()));
                    assert!(
                        set.contains(a),
                        "{rel}:{ln}: anchor `#{a}` not found in {}; fix the link in {rel} \
                         (or the heading it points at)",
                        dest.strip_prefix(root()).unwrap().display()
                    );
                }
            }
        }
    }
    assert!(
        checked > 50,
        "only {checked} links checked; extractor broken"
    );
}

// ---------------------------------------------------------------- e. front matter

/// The front matter block of a page (text between the leading `---` lines), if any.
fn front_matter(text: &str) -> Option<&str> {
    let rest = text.strip_prefix("---\n")?;
    let end = rest.find("\n---")?;
    Some(&rest[..end])
}

/// Value of a top-level `key:` line in front matter.
fn fm_value(fm: &str, key: &str) -> Option<String> {
    fm.lines().find_map(|l| {
        let v = l.strip_prefix(key)?.strip_prefix(':')?;
        Some(v.trim().trim_matches('"').to_string())
    })
}

#[test]
fn docs_pages_have_front_matter_and_valid_parents() {
    let mut pages: Vec<(String, String)> = Vec::new();
    for e in fs::read_dir(root().join("docs")).unwrap().flatten() {
        let p = e.path();
        if p.extension().is_some_and(|x| x == "md") {
            let rel = format!("docs/{}", p.file_name().unwrap().to_string_lossy());
            pages.push((rel, fs::read_to_string(&p).unwrap()));
        }
    }
    assert!(pages.len() >= 16, "found only {} docs pages", pages.len());
    let mut titles: BTreeMap<String, bool> = BTreeMap::new(); // title -> has_children
    for (rel, text) in &pages {
        assert!(
            text.starts_with("---"),
            "{rel} must start with front matter (`---`)"
        );
        let fm = front_matter(text).unwrap_or_else(|| panic!("{rel}: front matter is not closed"));
        let title =
            fm_value(fm, "title").unwrap_or_else(|| panic!("{rel}: front matter needs `title:`"));
        assert!(
            fm_value(fm, "nav_order").is_some()
                || fm_value(fm, "nav_exclude").as_deref() == Some("true"),
            "{rel}: front matter needs `nav_order:` or `nav_exclude: true`"
        );
        let has_children = fm_value(fm, "has_children").as_deref() == Some("true");
        *titles.entry(title).or_insert(false) |= has_children;
    }
    for (rel, text) in &pages {
        let fm = front_matter(text).unwrap();
        if let Some(parent) = fm_value(fm, "parent") {
            assert!(
                titles.get(&parent) == Some(&true),
                "{rel}: `parent: {parent}` must name a docs page with that title and `has_children: true`"
            );
        }
    }
    let mut releases = Vec::new();
    walk(&root().join("docs/releases"), "md", &mut releases);
    assert!(!releases.is_empty(), "no docs/releases pages found");
    for f in releases {
        let text = fs::read_to_string(&f).unwrap();
        let fm = front_matter(&text).unwrap_or("");
        assert!(
            fm_value(fm, "nav_exclude").as_deref() == Some("true"),
            "{} needs `nav_exclude: true` in its front matter",
            f.display()
        );
    }
}

// ---------------------------------------------------------------- f. examples

fn rhai_examples(doc: &str) -> impl Iterator<Item = &str> {
    doc.split("```rhai\n")
        .skip(1)
        .map(|block| block.split_once("\n```").expect("unclosed Rhai block").0)
}

#[test]
fn documented_rhai_parses() {
    // Match nrg tasks. Fragments can depend on definitions in the preceding example.
    let mut engine = rhai::Engine::new();
    engine.set_max_expr_depths(0, 0);
    for (name, doc) in markdown_files() {
        for script in rhai_examples(&doc) {
            engine
                .compile(script)
                .unwrap_or_else(|e| panic!("{name}: {e}\n{script}"));
        }
    }
}

#[test]
fn documented_rehearsals_run_in_an_empty_workspace() {
    for name in ["docs/rehearsal.md", "docs/stdlib.md"] {
        let doc = read(name);
        let contract = rhai_examples(&doc)
            .find(|s| s.contains("c::service("))
            .unwrap();
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("Rehearsal.rhai"), contract).unwrap();
        Command::cargo_bin("nrg")
            .unwrap()
            .current_dir(dir.path())
            .args(["rehearse", "--execute", "--faults"])
            .assert()
            .success()
            .stdout(predicates::str::contains("repeat install / "))
            .stdout(predicates::str::contains("cleanup / "));
    }
}

#[cfg(unix)]
fn fresh_hosts() -> tempfile::TempDir {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    // Fresh hosts: docker inspect finds no running containers. Never use real SSH.
    let ssh = dir.path().join("ssh");
    fs::write(&ssh, "#!/bin/sh\necho false\n").unwrap();
    fs::set_permissions(&ssh, fs::Permissions::from_mode(0o755)).unwrap();
    dir
}

#[cfg(unix)]
#[test]
fn production_rollout_plans_checks_without_exposing_secrets() {
    let dir = fresh_hosts();
    let doc = read("docs/examples.md");
    let script = rhai_examples(&doc)
        .find(|s| s.contains("verification:") && s.contains("metric:"))
        .expect("production rollout recipe");
    fs::write(dir.path().join("Energize.rhai"), script).unwrap();
    let output = Command::cargo_bin("nrg")
        .unwrap()
        .current_dir(dir.path())
        .env_clear()
        .env("PATH", dir.path())
        .env("HOME", dir.path().join("home"))
        .env("NRG_SECRET_DATABASE_URL", "private-db-value")
        .env(
            "NRG_SECRET_DEPLOY_WEBHOOK",
            "https://example.com/private-hook",
        )
        .args([
            "run",
            "ship",
            "v42",
            "--dest",
            "production",
            "--dry-run",
            "--json",
        ])
        .assert()
        .success();
    for stream in [&output.get_output().stdout, &output.get_output().stderr] {
        let text = String::from_utf8_lossy(stream);
        assert!(!text.contains("private-db-value") && !text.contains("private-hook"));
    }
    let plan: serde_json::Value = serde_json::from_slice(&output.get_output().stdout).unwrap();
    assert_eq!(plan["execution_verified"], false);
    let actions = plan["actions"].as_array().unwrap();
    for host in ["web1", "web2", "web3"] {
        let count = |needle: &str| {
            actions
                .iter()
                .filter(|a| a["host"] == host && a["detail"].as_str().unwrap().contains(needle))
                .count()
        };
        assert_eq!(count("shop_error_rate"), 3, "{host}");
        assert_eq!(count("--resolve shop.example.com"), 1, "{host}");
    }
}

#[cfg(unix)]
#[test]
fn first_deploy_plans_match_the_guides() {
    let dir = fresh_hosts();
    for name in [
        "README.md",
        "docs/index.md",
        "docs/getting-started.md",
        "docs/dry-run.md",
        "docs/deploy.md",
        "docs/cli.md",
    ] {
        let doc = read(name);
        let script = rhai_examples(&doc)
            .find(|s| s.contains("fn ship(tag)"))
            .unwrap();
        fs::write(dir.path().join("Energize.rhai"), script).unwrap();
        let output = Command::cargo_bin("nrg")
            .unwrap()
            .current_dir(dir.path())
            .env("PATH", dir.path())
            .env("HOME", dir.path().join("home"))
            .args(["run", "ship", "v1", "--dry-run"])
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{name}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let plan = String::from_utf8_lossy(&output.stdout);
        for expected in [
            "docker build",
            "docker push",
            "docker pull",
            "shop.example.com",
            "2 host(s). 0 executed.",
        ] {
            assert!(
                plan.contains(expected),
                "{name}: missing {expected}\n{plan}"
            );
        }
        assert!(!plan.contains("probe failed"), "{name}: {plan}");
        for summary in doc
            .split("```console\n$ nrg run ship v1 --dry-run\n")
            .skip(1)
            .flat_map(|block| block.split("```").next().unwrap().lines())
            .filter(|l| l.ends_with("action(s), 2 host(s). 0 executed."))
        {
            assert!(
                plan.contains(summary),
                "{name}: stale count {summary}\n{plan}"
            );
        }
    }
}
