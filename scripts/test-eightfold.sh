#!/bin/bash
set -euo pipefail
cd "$(dirname "$0")/.."

# A shared Cargo target can return a different checkout's Chrome test binary.
export CARGO_TARGET_DIR="${MAVERICK_EIGHTFOLD_TARGET:-$PWD/target/eightfold}"
export CARGO_PROFILE_TEST_DEBUG="${CARGO_PROFILE_TEST_DEBUG:-0}"
cargo test --locked -p maverick-core --lib eightfold
cargo test --locked -p maverick-core --test generic a_failed_answer_is_reported_beside_a_dropped_phone_extension
scripts/chrome-tests.sh eightfold a_rejected_submit_is_retried_only_after_verified_repair --test-threads=3
