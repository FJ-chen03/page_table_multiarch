#!/usr/bin/env bash
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "$0")/.." && pwd)"
export PATH="$HOME/.cargo/bin:$HOME/.local/bin:$PATH"
cd "$ROOT_DIR"

TARGETS=(
  x86_64-unknown-none
  riscv64gc-unknown-none-elf
  aarch64-unknown-none-softfloat
  loongarch64-unknown-none-softfloat
  armv7a-none-eabi
)

echo "=== [Step 2] Multi-architecture bare-metal clippy & build ==="
for t in "${TARGETS[@]}"; do
  echo ">>> Target: $t"
  cargo clippy --target "$t" --all-features --quiet -- -A clippy::new_without_default
  cargo build --target "$t" --all-features --quiet
done

echo "=== [Step 2] Strict docsrs documentation build (-D missing-docs) ==="
RUSTFLAGS="--cfg docsrs" \
RUSTDOCFLAGS="-Zunstable-options --enable-index-page --cfg docsrs -D rustdoc::broken_intra_doc_links -D missing-docs" \
  cargo doc --no-deps --all-features --quiet

echo ">>> Step 2 PASS!"
