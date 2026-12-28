#!/usr/bin/env bash
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "$0")/.." && pwd)"
export PATH="$HOME/.cargo/bin:$HOME/.local/bin:$PATH"
cd "$ROOT_DIR"

echo "=== [Step 3] Running release-mode host quantitative benchmarks ==="
cargo run --release --example benchmark --all-features

echo ""
echo "=== [Step 3] Generated CSV files ==="
ls -lh docs/results/exp*.csv

echo ">>> Step 3 PASS!"
