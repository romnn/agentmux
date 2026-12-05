#!/usr/bin/env bash
# Install the latest release of one vendor CLI for the scripted-model tests.
#
# Usage: install-latest-cli.sh <claude|codex|pi|opencode|agy>
#
# Each CLI is fetched from where its releases are published, and an archive is checked against
# the digest its release names. The executable's path goes to $GITHUB_ENV as the tests'
# AGENTMUX_TEST_<VENDOR>, and the release to $GITHUB_OUTPUT as `version` and to the job summary.
set -euo pipefail

vendor="$1"
dir="$RUNNER_TEMP/latest-$vendor"
mkdir -p "$dir"

# Report the release $1 as the one under test.
installed() {
  echo "version=$1" >>"$GITHUB_OUTPUT"
  echo "Testing $vendor $1." >>"${GITHUB_STEP_SUMMARY:-/dev/null}"
}

# Install the newest release of the npm package $1, whose executable $2 the tests take from $3.
npm_latest() {
  local package="$1" bin="$2" variable="$3" version
  version="$(npm view "$package" version)"
  npm install --global --prefix "$dir" "$package@$version"
  echo "$variable=$dir/bin/$bin" >>"$GITHUB_ENV"
  installed "$version"
}

# Download $1 to $dir/archive.tar.gz and check that its sha256 is $2.
fetch_checked() {
  local actual
  curl -fsSL --retry 5 -o "$dir/archive.tar.gz" "$1"
  actual="$(shasum -a 256 "$dir/archive.tar.gz" | cut -d ' ' -f 1)"
  if [[ "$actual" != "$2" ]]; then
    echo "$1 has sha256 $actual, not $2" >&2
    exit 1
  fi
}

case "$vendor" in
  claude) npm_latest @anthropic-ai/claude-code claude AGENTMUX_TEST_CLAUDE ;;
  codex) npm_latest @openai/codex codex AGENTMUX_TEST_CODEX ;;
  pi) npm_latest @earendil-works/pi-coding-agent pi AGENTMUX_TEST_PI ;;
  opencode)
    # The newest GitHub release, whose assets carry their digests.
    release="$(gh release view --repo anomalyco/opencode --json tagName,assets)"
    tag="$(jq -r .tagName <<<"$release")"
    asset="$(jq '.assets[] | select(.name == "opencode-linux-x64.tar.gz")' <<<"$release")"
    digest="$(jq -r .digest <<<"$asset")"
    fetch_checked "$(jq -r .url <<<"$asset")" "${digest#sha256:}"
    tar -xzf "$dir/archive.tar.gz" -C "$dir" opencode
    echo "AGENTMUX_TEST_OPENCODE=$dir/opencode" >>"$GITHUB_ENV"
    installed "$tag"
    ;;
  agy)
    # Google publishes no index of agy releases; Homebrew's cask tracks them, with each
    # platform's archive and digest.
    cask="$(curl -fsSL --retry 5 https://formulae.brew.sh/api/cask/antigravity-cli.json)"
    case "$(uname -s)-$(uname -m)" in
      Linux-x86_64) select='.variations.x86_64_linux' ;;
      Darwin-arm64) select='' ;;
      *) echo "no agy archive for $(uname -s)-$(uname -m)" >&2; exit 1 ;;
    esac
    url="$(jq -r "$select.url" <<<"$cask")"
    digest="$(jq -r "$select.sha256" <<<"$cask")"
    fetch_checked "$url" "$digest"
    tar -xzf "$dir/archive.tar.gz" -C "$dir"
    echo "AGENTMUX_TEST_AGY=$dir/antigravity" >>"$GITHUB_ENV"
    installed "$(jq -r .version <<<"$cask")"
    ;;
  *)
    echo "unknown vendor: $vendor" >&2
    exit 2
    ;;
esac
