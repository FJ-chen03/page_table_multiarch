#!/usr/bin/env bash
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "$0")" && pwd)"

bash "$SCRIPT_DIR/01_check_and_test.sh"
bash "$SCRIPT_DIR/02_cross_build_and_doc.sh"
bash "$SCRIPT_DIR/03_run_host_benchmarks.sh"
bash "$SCRIPT_DIR/04_run_qemu_sv39.sh"

echo ""
echo "=========================================="
echo "ALL 4 REPRODUCTION STEPS PASSED!"
echo "=========================================="
