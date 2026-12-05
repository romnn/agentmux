#!/usr/bin/env bash
# Keep one issue per leg of the weekly latest-CLI check up to date.
#
# Usage: report-latest-cli.sh <result.json>
#
# The result names the leg, the release it tested and the tests' outcome, `success` or `failure`.
# A failure opens an issue for the leg, or adds the release to the one already open when it is a
# new one; a success closes the open issue. RUN_URL names the run, and GH_TOKEN and GH_REPO let
# `gh` reach the repository's issues.
set -euo pipefail

leg="$(jq -r .leg "$1")"
version="$(jq -r .version "$1")"
outcome="$(jq -r .outcome "$1")"
# Which leg an issue is for, kept in its body, which a maintainer is less likely to edit than
# its title; only an issue this workflow opened is matched.
export MARKER="<!-- latest-cli: $leg -->"
export VERSION="$version"

open="$(gh issue list --state open --author 'github-actions[bot]' --json number,body \
  --jq 'map(select(.body | contains(env.MARKER))) | first | .number // empty')"

case "$outcome" in
  failure)
    if [[ -z "$open" ]]; then
      gh issue create --title "Latest release fails the scripted-model tests: $leg" --label bug \
        --body "$(
          cat <<BODY
$MARKER
The weekly check of the newest vendor releases (\`.github/workflows/latest-clis.yaml\`) failed for $leg with $version: $RUN_URL

The pinned release in \`test.yaml\` still gates pull requests. Before moving the pin, find out whether the release changed something agentmux relies on, or whether the check itself broke. The \`real-cli-testing\` skill describes running the scripted-model tests against a given release.
BODY
        )"
    else
      # Assigned on its own, so a failed query stops the script rather than skipping the update.
      reported="$(gh issue view "$open" --json body,comments \
        --jq '[.body, .comments[].body] | any(contains("with " + env.VERSION + ":"))')"
      if [[ "$reported" == false ]]; then
        gh issue comment "$open" --body "Still failing with $version: $RUN_URL"
      fi
    fi
    ;;
  success)
    if [[ -n "$open" ]]; then
      gh issue close "$open" --comment "Passes with $version: $RUN_URL"
    fi
    ;;
  *)
    echo "unknown outcome: $outcome" >&2
    exit 2
    ;;
esac
