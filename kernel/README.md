# ArceOS QEMU RISC-V64 系统测试说明

使用 ArceOS commit `8d2e6f97ef`，通过 `[patch.crates-io]` 将 `page_table_multiarch` 和 `page_table_entry` 指向本仓库，在 QEMU `riscv64-virt`（Sv39 三级页表）中运行真实硬件分页系统测试 `arceos-ptlab`。

## 复现步骤

```bash
# 1. 准备相邻目录的 arceos-lab（首次运行）
git clone https://github.com/arceos-org/arceos.git ../arceos-lab
git -C ../arceos-lab checkout --detach 8d2e6f97efc4a67359b99db5e519a55b7067b524
git -C ../arceos-lab apply ../page_table_multiarch/kernel/arceos.patch

# 2. 构建并运行（若 QEMU 内置 OpenSBI < v1.3 缺少 DBCN 扩展，可通过 OPENSBI_FW 指定较新的 fw_jump.bin）
bash kernel/build.sh
bash kernel/run.sh kernel/logs/improved.log
```

`kernel/logs/` 目录归档了各里程碑的实测串口日志：`baseline.log`（基线）、`m31.log`（大页分裂）、`m32.log`（空表回收）、`m33.log`（TLB 刷新优化）以及 `improved.log`（最终版本）。
