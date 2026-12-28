#!/usr/bin/env bash
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
ARCEOS="${ARCEOS_DIR:-$ROOT/../arceos-lab}"

cd "$ARCEOS"
export PATH="$HOME/.cargo/bin:$HOME/.local/bin:$PATH"
export RUSTUP_TOOLCHAIN="${RUSTUP_TOOLCHAIN:-nightly-2025-05-20}"
export AX_TARGET=riscv64gc-unknown-none-elf
export AX_ARCH=riscv64
export AX_PLATFORM=riscv64-qemu-virt
export AX_MODE=release
export AX_LOG=info
export AX_CONFIG_PATH="$PWD/.axconfig.toml"

cargo update -p page_table_multiarch -p page_table_entry
plat=("${CARGO_HOME:-$HOME/.cargo}"/registry/src/*/axplat-riscv64-qemu-virt-0.4.1/axconfig.toml)
cat configs/defconfig.toml "${plat[0]}" > "$AX_CONFIG_PATH"

out="$PWD/target/$AX_TARGET/release"
export RUSTFLAGS="-A unsafe_op_in_unsafe_fn -C link-arg=-T$out/linker_$AX_PLATFORM.lds -C link-arg=-no-pie -C link-arg=-znostart-stop-gc"

cargo build -p arceos-ptlab --release --target "$AX_TARGET"
objcopy="$(rustc --print sysroot)/lib/rustlib/$(rustc -vV | awk '/^host:/ {print $2}')/bin/llvm-objcopy"
"$objcopy" "$out/arceos-ptlab" --strip-all -O binary "target/ptlab.bin"
echo "Built $PWD/target/ptlab.bin"
