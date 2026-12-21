#!/usr/bin/env bash
# The checks to run before committing: formatting, clippy over the tests, the tests.
set -euo pipefail
cd "$(dirname "$0")/.."

cargo fmt --all -- --check
cargo clippy --all-targets --locked -- -D warnings
cargo test --locked
