#!/usr/bin/env bash
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
ARCEOS="${ARCEOS_DIR:-$ROOT/../arceos-lab}"
LOG_FILE="${1:-$ROOT/kernel/logs/latest.log}"
mkdir -p "$(dirname "$LOG_FILE")"

export PATH="$HOME/.local/bin:$PATH"
OPENSBI_FW="${OPENSBI_FW:-$HOME/.local/share/opensbi/usr/lib/riscv64-linux-gnu/opensbi/generic/fw_jump.bin}"
if [ -f "$OPENSBI_FW" ]; then
    BIOS_ARG="$OPENSBI_FW"
else
    BIOS_ARG="default"
fi

(timeout 5 qemu-system-riscv64 \
    -machine virt \
    -bios "$BIOS_ARG" \
    -smp 1 \
    -m 128M \
    -nographic \
    -no-reboot \
    -kernel "$ARCEOS/target/ptlab.bin" </dev/null || true) \
    | tr -d '\000\r' \
    | sed -E $'s/\033\\[[0-9;]*m//g' \
    | tee "$LOG_FILE"

grep -q '\[PTLAB\] PTLAB PASS' "$LOG_FILE"
