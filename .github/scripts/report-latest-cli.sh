#!/usr/bin/env bash
# Keep one issue per leg of the weekly latest-CLI check up to date.
#
# Usage: report-latest-cli.sh <leg> <version> <success|failure>
#
# A failing leg opens an issue, or comments on the one it opened before; a passing leg closes its
# open issue with a comment naming the release that passes. RUN_URL names the run, and GH_TOKEN
# and GH_REPO let `gh` reach the repository's issues.
set -euo pipefail

leg="$1"
version="${2:-unknown}"
status="$3"
title="Latest release fails the scripted-model tests: $leg"

# The open issue with exactly this title, if any; the search matches words, not the whole title.
open="$(gh issue list --state open --label bug --search "in:title \"$title\"" --json number,title \
  --jq "map(select(.title == \"$title\")) | first | .number // empty")"

case "$status" in
  failure)
    if [[ -n "$open" ]]; then
      gh issue comment "$open" --body "Still failing with $version: $RUN_URL"
    else
      gh issue create --title "$title" --label bug --body "$(
        cat <<BODY
The weekly check of the newest vendor releases (\`.github/workflows/latest-clis.yaml\`) failed for $leg with $version: $RUN_URL

The pinned release in \`test.yaml\` still gates pull requests. Before moving the pin, find out whether the release changed something agentmux relies on, or whether the check itself broke. Runs of the scripted-model tests against that release are described in the \`real-cli-testing\` skill.
BODY
      )"
    fi
    ;;
  success)
    if [[ -n "$open" ]]; then
      gh issue close "$open" --comment "Passes with $version: $RUN_URL"
    fi
    ;;
  *)
    echo "unknown status: $status" >&2
    exit 2
    ;;
esac
