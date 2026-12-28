#!/bin/bash
# Fails a bug fix that adds or changes no test. A fix is a pull request from a `fix/` branch or with
# a title that starts with "Fix". One that no test can cover says why in its description, on a line
# that starts with "No test:".
# Usage: BRANCH=... TITLE=... BODY=... scripts/bug-fix-has-test.sh <base commit>
set -euo pipefail
base=$1
shopt -s nocasematch
if [[ $BRANCH != fix/* && $TITLE != fix* ]]; then echo "not a bug fix"; exit 0; fi
changed=$(git diff --name-only "$base"...HEAD)
if ! grep -qE '^(core|app)/src/|^extension/' <<<"$changed"; then echo "changes no product code"; exit 0; fi
if grep -qE '^(core|app)/tests/|^scripts/.*test' <<<"$changed"; then echo "has a test"; exit 0; fi
# A unit test sits in the file it tests. Every changed line in one counts.
if git diff "$base"...HEAD -- core/src app/src | grep -qE '^\+.*(#\[([a-z_]+::)?test|assert(_eq|_ne)?!)'; then echo "has a test"; exit 0; fi
if grep -qE '^No test: *[^ ]' <<<"$BODY"; then echo "says why it has no test"; exit 0; fi
echo "This fixes a bug and has no test that fails without the fix." >&2
echo "Add one, or say why none can exist in the description: \"No test: <reason>\"." >&2
exit 1
