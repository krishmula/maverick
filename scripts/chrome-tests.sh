#!/bin/bash
# Fills the test pages in a real Chrome. Needs no live site, no model and no sign-in.
# Usage: scripts/chrome-tests.sh [test name]. Set MAVERICK_E2E_CHROME to a Chrome for Testing binary,
# or the newest one in Puppeteer's cache is used.
# A test that needs a live site has `live_` in its name, so that it is left out here.
set -euo pipefail
cd "$(dirname "$0")/.."

if [ -z "${MAVERICK_E2E_CHROME:-}" ]; then
  MAVERICK_E2E_CHROME=$(ls -d "$HOME"/.cache/puppeteer/chrome/*/*/"Google Chrome for Testing.app/Contents/MacOS/Google Chrome for Testing" 2>/dev/null | sort -V | tail -n 1)
fi
[ -x "$MAVERICK_E2E_CHROME" ] || { echo "no Chrome for Testing: npx @puppeteer/browsers install chrome@stable --path ~/.cache/puppeteer" >&2; exit 1; }
export MAVERICK_E2E_CHROME

# The tests run from a home without settings or a model, as on a CI machine. With the user's own
# model a test would pass or fail on what the model says that day.
binary=$(cargo test --locked -p maverick --test chrome --no-run --message-format=json |
  sed -n 's/.*"name":"chrome".*"executable":"\([^"]*\)".*/\1/p' | tail -n 1)
[ -x "$binary" ] || { echo "the Chrome tests did not build" >&2; exit 1; }
home=$(mktemp -d)
trap 'rm -rf "$home"' EXIT
cd app
HOME=$home PATH=/usr/bin:/bin "$binary" --ignored \
  --skip live_ --skip the_model_picks --skip probe "$@"
