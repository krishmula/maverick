#!/bin/bash
# Fails unless this commit passed the macOS checks and the comparison with the version before it.
# Usage: GH_TOKEN=... scripts/may-release.sh <owner/repo> <commit>
set -euo pipefail
repo=$1 commit=$2
compared=$(gh api "repos/$repo/commits/$commit/status" \
  --jq '[.statuses[] | select(.context == "old and new version compared")][0].state // "missing"')
if [ "$compared" != success ]; then
  echo "The comparison with the released version is $compared for $commit." >&2
  echo "Check out that commit, run scripts/compare/compare.py --record, and run this job again." >&2
  exit 1
fi
# The checks on main start with the merge and may still run when the tag arrives.
for _ in $(seq 60); do
  checks=$(gh api "repos/$repo/commits/$commit/check-runs?check_name=macOS%20checks&filter=latest" \
    --jq '.check_runs | sort_by(.started_at) | last | .conclusion // .status // "missing"')
  case $checks in
    success) echo "compared and checked"; exit 0 ;;
    queued | in_progress | waiting | pending) sleep "${WAIT:-30}" ;;
    *) break ;;
  esac
done
echo "The macOS checks are $checks for $commit. Run them again on main, and then this job." >&2
exit 1
