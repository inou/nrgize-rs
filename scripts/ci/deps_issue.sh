#!/usr/bin/env bash
# Keeps one open `deps-ai` issue in step with the daily scan report.
# Usage: deps_issue.sh REPORT_JSON ISSUE_BODY
# Needs GH_TOKEN with issues: write. The daily Claude task reads only
# issues that github-actions opened, so this script is the only writer.
set -euo pipefail

report=$1
body=$2
label=deps-ai

gh label create "$label" --color B60205 \
  --description "Daily dependency scan report for the AI fix task" --force >/dev/null

# Warnings (unmaintained crates, retired packages) ride along in the body.
# They alone do not keep an issue open.
count=$(jq '(.findings | length) + (.errors | length)' "$report")
fingerprint=$(jq -r .fingerprint "$report")
number=$(gh issue list --label "$label" --state open --author app/github-actions \
  --json number --jq '.[0].number // empty')

if [ "$count" -eq 0 ]; then
  if [ -n "$number" ]; then
    gh issue close "$number" --comment "The daily scan found no open advisories."
  fi
  exit 0
fi

if [ -z "$number" ]; then
  gh issue create --title "Dependency advisories (daily scan)" \
    --label "$label" --body-file "$body"
  exit 0
fi

# Edit only on a change, so the issue history shows real changes.
current=$(gh issue view "$number" --json body --jq '.body | split("\n")[0]')
if [ "$current" != "<!-- deps-report fingerprint=$fingerprint -->" ]; then
  gh issue edit "$number" --body-file "$body"
fi
