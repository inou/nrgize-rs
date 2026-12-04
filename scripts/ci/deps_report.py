#!/usr/bin/env python3
"""Merge dependency audit output into one report for the daily scan.

The daily Claude task reads the report from the rolling `deps-ai` issue.
Each input names the audit kind, the output file and the lockfile:

    deps_report.py --input cargo:out/agent.json:local-agent/Cargo.lock ...

Kinds: `mix` (mix deps.audit --format json), `npm` (npm audit --json),
`cargo` (cargo audit --json) and `hex` (mix hex.audit --format sarif).
A missing or unreadable file is an error in the report, not a pass.
The script uses the standard library only.
"""

import argparse
import hashlib
import json
import os
import re
import sys
from datetime import datetime, timezone

SCHEMA = 1


def load_json(path):
    with open(path, encoding="utf-8") as f:
        return json.load(f)


def finding(ecosystem, lockfile, package, version, advisory_id, **extra):
    item = {
        "ecosystem": ecosystem,
        "lockfile": lockfile,
        "package": package,
        "version": version,
        "id": advisory_id,
        "aliases": [],
        "severity": None,
        "title": None,
        "url": None,
        "patched": [],
    }
    item.update(extra)
    return item


def parse_mix(path, lockfile):
    # Mix can print compile lines before the report. Read from the first
    # line that starts the JSON object.
    with open(path, encoding="utf-8") as f:
        lines = f.read().splitlines()
    start = next((i for i, line in enumerate(lines) if line.startswith("{")),
                 None)
    if start is None:
        raise ValueError("no JSON report in the mix deps.audit output")
    data = json.loads("\n".join(lines[start:]))
    out = []
    for vuln in data.get("vulnerabilities", []):
        dep = vuln.get("dependency") or {}
        adv = vuln.get("advisory") or {}
        out.append(finding(
            "hex", lockfile, dep.get("package") or adv.get("package"),
            dep.get("version"), adv.get("id"),
            severity=adv.get("severity"), title=adv.get("title"),
            url=adv.get("url"),
            patched=adv.get("first_patched_versions") or [],
        ))
    return out, []


def npm_installed_versions(lockfile):
    try:
        lock = load_json(lockfile)
    except (OSError, ValueError):
        return {}
    versions = {}
    for key, meta in (lock.get("packages") or {}).items():
        if "node_modules/" in key and isinstance(meta, dict):
            name = key.rsplit("node_modules/", 1)[1]
            versions.setdefault(name, set()).add(meta.get("version"))
    return {k: sorted(v for v in vs if v) for k, vs in versions.items()}


def parse_npm(path, lockfile):
    data = load_json(path)
    if "error" in data and "vulnerabilities" not in data:
        raise ValueError(f"npm audit error: {data['error']}")
    installed = npm_installed_versions(lockfile)
    out, seen = [], set()
    for name, vuln in (data.get("vulnerabilities") or {}).items():
        fix = vuln.get("fixAvailable")
        for via in vuln.get("via", []):
            # A string names another vulnerable package. Its own entry
            # carries the advisory.
            if not isinstance(via, dict):
                continue
            url = via.get("url") or ""
            ghsa = url.rsplit("/", 1)[-1] if "GHSA-" in url else None
            advisory_id = ghsa or f"npm-{via.get('source')}"
            key = (via.get("name"), advisory_id)
            if key in seen:
                continue
            seen.add(key)
            pkg = via.get("name") or name
            out.append(finding(
                "npm", lockfile, pkg,
                ", ".join(installed.get(pkg, [])) or None, advisory_id,
                severity=via.get("severity"), title=via.get("title"),
                url=url or None, vulnerable_range=via.get("range"),
                direct=bool(vuln.get("isDirect")) if pkg == name else None,
                fix_available=fix if isinstance(fix, bool) else
                {"package": fix.get("name"), "version": fix.get("version"),
                 "major": fix.get("isSemVerMajor")} if isinstance(fix, dict)
                else None,
            ))
    return out, []


def parse_cargo(path, lockfile):
    data = load_json(path)
    out, warnings = [], []
    for vuln in (data.get("vulnerabilities") or {}).get("list", []):
        adv = vuln.get("advisory") or {}
        pkg = vuln.get("package") or {}
        out.append(finding(
            "cargo", lockfile, pkg.get("name"), pkg.get("version"),
            adv.get("id"), aliases=adv.get("aliases") or [],
            severity=cvss_severity(adv.get("cvss")), title=adv.get("title"),
            # The advisory `url` often names a commit, not the advisory.
            url=f"https://rustsec.org/advisories/{adv.get('id')}",
            patched=(vuln.get("versions") or {}).get("patched") or [],
        ))
    for kind, items in (data.get("warnings") or {}).items():
        for item in items or []:
            adv = item.get("advisory") or {}
            pkg = item.get("package") or {}
            warnings.append(finding(
                "cargo", lockfile, pkg.get("name"), pkg.get("version"),
                adv.get("id"), kind=item.get("kind") or kind,
                title=adv.get("title"), url=adv.get("url"),
            ))
    return out, warnings


def cvss_severity(vector):
    # RustSec stores a CVSS vector, not a label. The agent needs only a
    # rough order, so leave the label empty and keep the vector.
    return f"cvss:{vector}" if vector else None


def score_label(score):
    # Hex maps a severity level to one score. Map it back.
    try:
        value = float(score)
    except (TypeError, ValueError):
        return None
    for floor, label in ((9.0, "critical"), (7.0, "high"), (4.0, "moderate")):
        if value >= floor:
            return label
    return "low"


AKA = re.compile(r"\(aka ([^)]*)\)")


def parse_hex(path, lockfile):
    """Read `mix hex.audit --format sarif` (Hex 2.6 or later)."""
    data = load_json(path)
    run = data["runs"][0]
    rules = {r["id"]: r for r in run["tool"]["driver"].get("rules", [])}
    out, warnings = [], []
    for result in run.get("results", []):
        rule = rules.get(result.get("ruleId"), {})
        args = (result.get("message") or {}).get("arguments") or []
        args += [None] * (5 - len(args))
        package, version = args[0], args[1]
        if "security" in (rule.get("properties") or {}).get("tags", []) \
                and not rule["id"].startswith("HEX"):
            aka = AKA.search(args[2] or "")
            out.append(finding(
                "hex", lockfile, package, version, rule["id"],
                aliases=[a.strip() for a in aka.group(1).split(",")] if aka else [],
                severity=score_label(
                    rule["properties"].get("security-severity")),
                title=args[3], url=args[4],
            ))
        else:
            # Retired or policy-denied packages.
            warnings.append(finding(
                "hex", lockfile, package, version, rule.get("id"),
                kind=rule.get("name") or "retired", title=args[2],
            ))
    return out, warnings


def dedupe(findings):
    # mix_audit and hex.audit can report the same advisory.
    seen, out = set(), []
    for item in findings:
        ids = {item["id"], *item["aliases"]} - {None}
        keys = {(item["lockfile"], item["package"], item["version"], i)
                for i in ids}
        if keys & seen:
            continue
        seen |= keys
        out.append(item)
    return out


PARSERS = {"mix": parse_mix, "npm": parse_npm, "cargo": parse_cargo,
           "hex": parse_hex}


def fingerprint(items):
    keys = sorted(
        "|".join(str(i.get(k)) for k in
                 ("ecosystem", "lockfile", "package", "version", "id", "kind"))
        for i in items)
    return hashlib.sha256("\n".join(keys).encode()).hexdigest()[:16]


SEVERITY = {"info": 0, "low": 1, "moderate": 2, "medium": 2, "high": 3,
            "critical": 4}


def at_least(item, minimum):
    # Only npm has a severity gate (`npm audit --audit-level`). Keep every
    # other finding and an unknown label.
    if item["ecosystem"] != "npm":
        return True
    rank = SEVERITY.get((item.get("severity") or "").lower())
    return rank is None or rank >= SEVERITY[minimum]


def build(inputs, min_severity="low"):
    findings, warnings, errors = [], [], []
    for spec in inputs:
        kind, path, lockfile = spec.split(":", 2)
        try:
            found, warned = PARSERS[kind](path, lockfile)
            findings += found
            warnings += warned
        except (OSError, ValueError, KeyError, AttributeError) as exc:
            errors.append({"kind": kind, "lockfile": lockfile,
                           "message": f"{type(exc).__name__}: {exc}"[:300]})
    findings = dedupe([f for f in findings if at_least(f, min_severity)])
    sort_key = lambda i: (i["ecosystem"], i["lockfile"], i["package"] or "",
                          i["id"] or "")
    findings.sort(key=sort_key)
    warnings.sort(key=sort_key)
    server = os.environ.get("GITHUB_SERVER_URL", "https://github.com")
    repo = os.environ.get("GITHUB_REPOSITORY")
    run = os.environ.get("GITHUB_RUN_ID")
    return {
        "schema": SCHEMA,
        "repository": repo,
        "generated_at": datetime.now(timezone.utc).isoformat(timespec="seconds"),
        "run_url": f"{server}/{repo}/actions/runs/{run}" if repo and run else None,
        "fingerprint": fingerprint(findings + warnings + errors),
        "findings": findings,
        "warnings": warnings,
        "errors": errors,
    }


def cell(value):
    return str(value or "").replace("|", "\\|").replace("\n", " ")[:120]


def issue_body(report):
    lines = [
        f"<!-- deps-report fingerprint={report['fingerprint']} -->",
        "The daily security scan writes this issue. Do not edit it by hand.",
        "",
        f"Last change: {report['run_url'] or 'local'} at {report['generated_at']}. "
        "The workflow edits this issue only when the findings change.",
        f"Vulnerabilities: {len(report['findings'])}. "
        f"Warnings: {len(report['warnings'])}. "
        f"Audit errors: {len(report['errors'])}.",
        "",
    ]
    if report["errors"]:
        lines += ["An audit did not finish, so this report is incomplete.", ""]
    if report["findings"]:
        lines += ["| Lockfile | Package | Version | Advisory | Severity | Fixed in |",
                  "|---|---|---|---|---|---|"]
        for f in report["findings"]:
            sev = f["severity"] or ""
            sev = "" if sev.startswith("cvss:") else sev
            lines.append(
                f"| {cell(f['lockfile'])} | {cell(f['package'])} | "
                f"{cell(f['version'])} | [{cell(f['id'])}]({f['url'] or ''}) | "
                f"{cell(sev)} | {cell(', '.join(f['patched']))} |")
        lines.append("")
    lines += [
        "<details><summary>Machine-readable report</summary>",
        "",
        "```json",
        json.dumps(report, indent=1),
        "```",
        "",
        "</details>",
    ]
    body = "\n".join(lines)
    # GitHub refuses an issue body over 65536 characters.
    if len(body) > 60000:
        report = dict(report, findings=report["findings"][:50],
                      warnings=[], truncated=True)
        return issue_body(report)
    return body


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--input", action="append", default=[],
                        help="kind:path:lockfile")
    parser.add_argument("--npm-min-severity", default="low", choices=SEVERITY,
                        help="drop npm findings below this, as the CI gate does")
    parser.add_argument("--json", required=True, help="report output path")
    parser.add_argument("--body", required=True, help="issue body output path")
    args = parser.parse_args()
    report = build(args.input, args.npm_min_severity)
    with open(args.json, "w", encoding="utf-8") as f:
        json.dump(report, f, indent=1)
    with open(args.body, "w", encoding="utf-8") as f:
        f.write(issue_body(report))
    print(f"findings={len(report['findings'])} warnings={len(report['warnings'])} "
          f"errors={len(report['errors'])} fingerprint={report['fingerprint']}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
