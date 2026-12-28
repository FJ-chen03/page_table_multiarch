# 已有工作复现与源码分析

分析对象：`arceos-org/page_table_multiarch` v0.6.2（基线 commit `4571425`）。

## 1. 仓库结构

整个 workspace 分为两个 `no_std` crate：

- `page_table_entry`：定义通用权限标志 `MappingFlags` 和页表项接口 `GenericPTE`，并在 `src/arch/` 下分别实现了 x86_64、RISC-V、AArch64、ARM32、LoongArch64 的具体 PTE 类型。
- `page_table_multiarch`：提供架构无关的多级页表实现，核心代码在 `src/lib.rs`（`PagingMetaData`、`PagingHandler`、`PageSize`、`TlbFlusher`）和 `src/bits64.rs`（`PageTable64`、`PageTable64Cursor`）。32 位实现在 `src/bits32.rs`，本次实验聚焦 64 位多级页表。

`PageTable64<M, PTE, H>` 通过三个泛型参数把架构和操作系统依赖解耦开：
- `M: PagingMetaData` 提供页表级数 `LEVELS`、地址位宽和硬件 `flush_tlb`；
- `PTE: GenericPTE` 封装硬件页表项位编码；
- `H: PagingHandler` 负责物理页帧的分配、释放和 `phys_to_virt` 转换（宿主机测试中用堆内存模拟）。

## 2. 基线复现

实验环境为 Linux x86_64，工具链 `rustc 1.103.0-nightly (6f5af70d5 2026-12-25)`。按仓库 `.github/workflows/ci.yml` 的流程跑了一遍基线检查：

- `cargo test` 与 `cargo test --all-features`：均通过。但实际执行时发现两个 crate 内部都是 0 个单元测试，`tests/alloc_tests.rs` 因为按 `target_arch` 条件编译，在 x86_64 宿主机上只跑了 `test_dealloc_x86` 这 1 个用例（以及 2 个 README doctest）。
- `cargo fmt --all -- --check` 与 `cargo clippy --all-features -- -A clippy::new_without_default`：均无报错。
- 交叉编译 `x86_64-unknown-none`、`riscv64gc-unknown-none-elf`、`aarch64-unknown-none-softfloat`、`loongarch64-unknown-none-softfloat`（`--all-features`）：全部通过。
- `cargo doc --no-deps --all-features`（开启 `--cfg docsrs` 和 `-D missing-docs`）：通过。

总的来看，现有测试覆盖面非常窄，`test_dealloc_x86` 只测了随机 4K 页的 `map`/`unmap` 和最后 `Drop` 时的页表帧回收，大页、区间操作、`copy-from`、错误处理和 TLB 刷新都没有测到。

## 3. 核心源码分析

### 3.1 多级页表查找（`bits64.rs`）

64 位每张页表占 1 个 4K 页，包含 512 个 8 字节 PTE，每级消耗 9 位虚拟地址（`p4_index` 到 `p1_index`）。`PageTable64` 统一处理 3 级（如 RISC-V Sv39）和 4 级（如 x86_64、Sv48）页表：3 级时 `root_paddr` 直接作为 `p3`，4 级时先查 `p4` 再进入 `p3`。

内部的查表函数有三个：
- `get_entry` / `get_entry_mut`：沿层级向下找表项，在 `p3` 或 `p2` 遇到大页直接返回 `Size1G` 或 `Size2M`，否则落到 `p1` 返回 `Size4K`。
- `get_entry_mut_or_create`：给 `map` 用，中间表项为空时调用 `alloc_table()` 分配并清零一个 4K 帧；如果半路遇到已映射的大页，返回 `PagingError::MappedToHugePage`。

阅读各架构 `GenericPTE` 实现时注意到一个细节：RISC-V 用 `R|X` 非零区分叶子表项和中间表，x86_64 用 `HUGE_PAGE` 位，而 AArch64（`page_table_entry/src/arch/aarch64.rs`）的 `is_huge()` 检查的是 `!NON_BLOCK`。全 0 未映射项在 AArch64 上也会使 `is_huge()` 返回 `true`，而 `get_entry_mut` 在判 `is_huge()` 前没有先判 `is_present()`，会导致 `protect_region` 遇到空表项时错误返回 `Size1G`。后面改 `bits64.rs` 时顺手修掉这个判断条件。

### 3.2 `PageTable64Cursor` 与延迟 TLB 刷新

`PageTable64` 本身只暴露 `query`、`walk`、`root_paddr` 等只读接口，修改页表必须通过 `pt.cursor()` 获取 `PageTable64Cursor`。

`Cursor` 内部持有一个 `TlbFlusher<M>`。每次调用 `map`、`remap`、`protect`、`unmap` 时并不立刻刷新 TLB，只是把 `vaddr` 推进 `flusher`；当 `Cursor` 离开作用域触发 `Drop`（或手动调用 `flush()`）时，再一次性把记录的地址刷掉。这样一方面能合并批量修改的刷新开销，另一方面靠 Rust 的所有权和 `Drop` 机制避免漏刷。

另外，`flush()` 里对 `M::flush_tlb` 的调用加了 `#[cfg(target_os = "none")]`，因为在 Linux 用户态跑测试时直接执行 `invlpg` / `sfence.vma` 这类特权指令会触发异常。

### 3.3 `copy-from` 与页表释放

启用 `copy-from` 特性后，`PageTable64` 会多出一个 512 位的 `borrowed_entries` 位图。`copy_from` 用于把内核页表的顶层表项浅拷贝给新进程，拷贝时把对应根槽位标为已借用（若原槽位有自有子树则先 `dealloc_tree` 释放），并将 `flusher` 设为 `Full`。

`PageTable64::drop` 释放页表树时会跳过 `borrowed_entries` 中标记为 `true` 的根槽位，防止用户进程退出时把共享的内核中间页表帧误释放。

## 4. 现有实现的不足

结合源码梳理，目前有三个比较明确的问题（也是后续改进的目标）：

1. **不支持大页分裂**：`map_region(..., allow_huge = true)` 可以映射 2M/1G 大页，但 `unmap_region`（`bits64.rs:520-521`）和 `protect_region`（`bits64.rs:567-568`）直接 `assert!(page_size.is_aligned(vaddr_usize))` 且 `assert!(page_size as usize <= size)`。只要对大页内部某个 4K 子区间解映射或改权限，程序就会直接 panic；此外这两个函数入口也没有做 4K 对齐错误返回。
2. **不回收空中间页表**：`unmap`（`bits64.rs:422-436`）只调用 `entry.clear()` 清除叶子项，不检查并回收已经全空的中间页表帧。长期反复映射/解映射不同虚拟地址时，中间页表帧会一直累积，直到整个 `PageTable64` 被 `Drop`。
3. **`TlbFlusher` 实现较朴素**：`lib.rs:163` 本身就留了 `TODO: tune threshold; employ a more advanced data structure`。目前用固定 32 项的 `ArrayVec<M::VirtAddr, 32>`，不按页对齐、不去重、不合并连续区间，超过 32 次 push 就直接退化为全量刷新，而且阈值 32 不可配置，宿主机上也无法观测刷新计划。
