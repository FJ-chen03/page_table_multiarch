#!/usr/bin/env bash
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "$0")/.." && pwd)"
export PATH="$HOME/.cargo/bin:$HOME/.local/bin:$PATH"
cd "$ROOT_DIR"

LOG_OUT="${1:-kernel/logs/improved.log}"

echo "=== [Step 4] Building ArceOS RISC-V64 Sv39 test kernel (arceos-ptlab) ==="
bash kernel/build.sh

echo "=== [Step 4] Running arceos-ptlab on QEMU riscv64-virt (Sv39 MMU) ==="
bash kernel/run.sh "$LOG_OUT" >/dev/null

echo ""
echo "=== [Step 4] Baseline QEMU results (kernel/logs/baseline.log) ==="
grep '\[PTLAB\]' kernel/logs/baseline.log

echo ""
echo "=== [Step 4] Improved QEMU results ($LOG_OUT) ==="
grep '\[PTLAB\]' "$LOG_OUT"

echo ">>> Step 4 PASS!"
