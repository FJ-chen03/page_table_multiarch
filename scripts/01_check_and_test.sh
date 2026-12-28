#!/usr/bin/env bash
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "$0")/.." && pwd)"
export PATH="$HOME/.cargo/bin:$HOME/.local/bin:$PATH"
cd "$ROOT_DIR"

echo "=== [Step 1] Format check (rustfmt) ==="
cargo fmt --all -- --check

echo "=== [Step 1] Static lint check (clippy --all-targets --all-features) ==="
cargo clippy --all-targets --all-features -- -A clippy::new_without_default

echo "=== [Step 1] Host unit & integration tests (default features) ==="
cargo test -- --nocapture

echo "=== [Step 1] Host unit & integration tests (--all-features, incl. copy-from) ==="
cargo test --all-features -- --nocapture

echo ">>> Step 1 PASS!"
