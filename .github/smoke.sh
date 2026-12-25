#!/usr/bin/env bash
# Smoke test of a built binary, run by ci.yml from the root of the repo:
#   .github/smoke.sh target/debug/wshm
set -euo pipefail

wshm=$(realpath "$1")
export HOME
HOME=$(mktemp -d)
summary=${GITHUB_STEP_SUMMARY:-/dev/stdout}

"$wshm" --version
"$wshm" --help > /dev/null

# A page can build and still fail in the browser: load one for real.
"$wshm" --offline daemon --bind 127.0.0.1:3999 > "$HOME/daemon.log" 2>&1 &
daemon=$!
trap 'kill "$daemon"' EXIT
curl -s --retry 20 --retry-delay 1 --retry-connrefused -o /dev/null http://127.0.0.1:3999/health
google-chrome --headless=new --no-sandbox --virtual-time-budget=10000 \
  --dump-dom http://127.0.0.1:3999/login > "$HOME/page.html"
grep -q 'Sign in to continue' "$HOME/page.html" || { cat "$HOME/daemon.log" "$HOME/page.html"; exit 1; }

"$wshm" config init
test -f .wshm/config.toml

{
  echo "## Smoke test results"
  echo "- Binary starts and responds to commands"
  echo "- The web UI renders in a browser"
  echo "- config init creates .wshm/config.toml"
} >> "$summary"
