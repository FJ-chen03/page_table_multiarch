# 基线测试结果评价与改进思路

本阶段在不改动 `src/` 的前提下，补充了宿主机单元测试和 ArceOS QEMU RISC-V64 系统测试，定量摸清了原版实现的功能边界和缺陷，并确定了三项改进的具体设计。

## 1. 补充测试与实测结果

### 1.1 宿主机单元测试（`page_table_multiarch/tests/baseline_tests.rs`）

原仓库在 x86_64 宿主机上只运行 `alloc_tests.rs` 里的 `test_dealloc_x86` 一个用例。为了在宿主机上同时验证 3 级和 4 级页表以及不同硬件的 PTE 编码，新增了 `baseline_tests.rs`（共 15 个用例，`cargo test --all-features` 全部通过），内部实现了模拟的 3 级 Sv39 / 4 级元数据、RISC-V / AArch64 风格 PTE，以及可统计页表帧数和注入内存不足（`NoMemory`）错误的 `StatPagingHandler`。

测试覆盖和暴露出的问题如下：

- **基本功能与错误路径**：4K/2M/1G 完整页的映射、查询（含页内非对齐偏移）、改权限、重映射、解映射、`walk` 遍历，以及启用 `copy-from` 时的借用表项释放保护均表现正常；`AlreadyMapped`、`NotMapped`、`MappedToHugePage`、`map_region` 的 `NotAligned` 和 `NoMemory` 错误返回也符合预期。
- **大页子区间操作直接 panic**：先用 `map_region(..., allow_huge = true)` 映射一个 2M 大页，再对其内部单个 4K 页调用 `unmap_region` 或 `protect_region`，会分别在 `bits64.rs:521`（`page_size <= size`）和 `bits64.rs:567`（`page_size.is_aligned`）触发断言崩溃。
- **AArch64 风格空表项误判**：AArch64 的 PTE 用 `!NON_BLOCK`（bit 1 为 0）表示大页，因此未映射的全 0 表项也会让 `is_huge()` 返回 `true`。在 `MockA64Pte` 下，对未映射的 4K 区域调用 `protect_region` 时，`get_entry_mut` 没有先判 `is_present()` 就返回了 `Size1G`，虽然跳过了修改权限，但随后仍执行 `assert!(page_size <= size)` 导致 panic。
- **空中间页表不回收**：在 4 级页表上循环映射并立即解映射 64 个分布在不同 2M 槽位的 4K 页。循环结束后所有映射均已清空，但活跃页表帧仍有 67 个（1 个 p4 + 1 个 p3 + 1 个 p2 + 64 个已经全空的 p1），中途 `dealloc_frame` 调用次数为 0，直到整个 `PageTable64` 被 `Drop` 才全部释放。

### 1.2 ArceOS QEMU RISC-V64 系统测试（`kernel/`）

通过 Cargo `[patch.crates-io]` 将本地 `page_table_multiarch` 接入 ArceOS（commit `8d2e6f97ef`），编写内核测试程序 `arceos-ptlab`，在 QEMU `riscv64-virt`（OpenSBI v1.9，Sv39 三级硬件分页）上运行，完整串口输出保存在 `kernel/logs/baseline.log`。

实测包含三部分：

1. **真实 Sv39 硬件访存与 `sfence.vma` 验证（`test_hw_sv39_mmu`）**  
   新建测试页表并通过 `copy_from` 共享内核高半区（保证切页表后内核代码和栈仍可访问），在低半区映射 4K 页和 2M 大页后切换 `satp`。向 4K 虚拟地址写入数据可在对应物理页直映地址读回；随后将该虚拟地址 `remap` 到另一物理页（`Cursor` 析构时触发 `sfence.vma`）再写入新值，新物理页收到新值而旧物理页保持原值，说明硬件 TLB 刷新确实生效；2M 大页头、中、尾偏移读写也均正确。
2. **空中间表滞留实测（`test_empty_pt_retention`）**  
   在 Sv39 三级页表下做 64 轮稀疏 4K `map`/`unmap`，结束后 `live_after_unmap = 66`（1 个根表 p3 + 1 个 p2 + 64 个空 p1），`deallocs_before_drop = 0`，复现了宿主机测试中的泄漏现象。
3. **裸机 `TlbFlusher` 行为统计（`test_tlb_flusher_metrics`）**  
   在裸机目标下 `bits64.rs` 的 `#[cfg(target_os = "none")]` 生效，利用自定义的 `CountingSv39Meta` 统计实际执行的单页 `sfence.vma`（`single`）与全量 `sfence.vma_all`（`full`）次数：
   - 对**同一个** 4K 页在单个 `Cursor` 内连续 `protect` 40 次：结果是 `single = 0, full = 1`。实际只需要刷 1 次该页，但基线实现不去重，超过 32 次就退化成了全量刷新，白白清空了无关页面的热 TLB。
   - 连续 `map_region`/`unmap_region`：16 页与 32 页分别触发 16 次和 32 次 `single`；到 33 页和 64 页时均退化为 `full = 1`。从单次调用耗时看，33 页发 1 次 `full`（363 us）确实快于 32 页发 32 次 `single`（586 us），但全刷的真正代价在于后续访存的集中 TLB Miss，因此需要合理的去重、合并和阈值控制。

## 2. 基线评价

原版 `page_table_multiarch` 的分层抽象很清晰：三个泛型隔离了架构和 OS 依赖，`PageTable64Cursor` 用 RAII 避免漏刷 TLB，`borrowed_entries` 干净地处理了用户页表借用内核高半区的生命周期问题。

不过面对更完整的虚拟内存使用场景时，现有实现还有三块明显短板：
- **功能缺失**：大页映射后无法对内部子区间做 `unmap_region` 或 `protect_region`，会直接 panic；
- **内存泄漏**：`unmap` 不回收已变空的中间页表帧，长生命周期进程反复稀疏映射会持续消耗物理页帧；
- **TLB 刷新策略粗糙**：`TlbFlusher` 仅用固定 32 项未去重数组，容易误触发全量刷新，且无法调优阈值或做宿主机观测。

## 3. 改进思路与设计

下一阶段分三个独立里程碑逐步实现并补充测试。反向的“4K → 2M 自动合并”要求 512 个 4K 物理页恰好连续且 2M 对齐、权限完全一致，在 `map` 热路径中实时扫描代价过高，因此不在本次范围内（后续写入报告的局限性分析）；多核 IPI TLB Shootdown 同理。

### 3.1 里程碑 M3.1：大页按需分裂

- **分裂原语 `split_huge_page`**：
  - 支持 `1G → 512 × 2M`（新子表是 p2，表项依然是大页，所以 `GenericPTE::new_page` 的 `is_huge` 传 `true`）和 `2M → 512 × 4K`（新子表是 p1，表项是普通 4K 页，`is_huge` 传 `false`）。
  - 执行顺序严格保证异常安全和 MMU 一致性：先 `alloc_table()` 分配并清零新子表 → 填满 512 个连续物理地址、继承原 `flags` 的子 PTE → 最后用 `GenericPTE::new_table(child_paddr)` 覆盖父级大页 PTE 并向 `flusher` 记录刷新原大页地址。如果 `alloc_table()` 返回 `PagingError::NoMemory`，父级大页 PTE 尚未改动，原映射自动保持完整。
- **改造 `unmap_region` 与 `protect_region`**：
  - 入口统一检查 `vaddr` 和 `size` 是否 4K 对齐，不对齐直接返回 `Err(PagingError::NotAligned)`（不再留给后面断言崩溃）。
  - 遍历区间时，如果当前查到的大页没有完整落在待操作区间内（即 `!page_size.is_aligned(vaddr) || page_size > size`），就按需分裂并继续向下查表（若 1G 大页内操作 4K 子区间，会自动级联分裂 `1G → 2M → 4K`），直到命中的页完整落在区间内再执行解除映射或修改权限。
- **顺手修复的边界问题**：
  - 将 `get_entry`/`get_entry_mut` 中判断大页的条件改为 `entry.is_present() && entry.is_huge()`，消除 AArch64 风格空表项误判。
  - 在 `copy-from` 特性开启时，如果待操作的大页位于 `borrowed_entries` 标记的根级借用槽位上，禁止就地修改共享根项（避免破坏内核共享页表）。

### 3.2 里程碑 M3.2：空中间页表逐级回收

- **路径回溯回收**：
  - 在 `unmap` 查表时顺带记录从根表到叶子表每一级经过的 `(table_paddr, entry_index)`（最多 3 级中间表，用定长栈数组存放，无需堆分配）。
  - 清除叶子 PTE 后，从最底层中间表自底向上回溯：扫描该表 512 项是否全部 `is_unused()`。若全空，就清空父表对应槽位并调用 `H::dealloc_frame` 释放这张中间表，再继续检查上一级；只要遇到某张表仍有其他有效项，或已经回溯到根表，就立刻停止（根表本身由 `PageTable64::drop` 释放）。
- **`copy-from` 借用保护**：
  - 启用 `copy-from` 时，如果路径对应的根表槽位满足 `self.borrowed_entries.get(root_idx) == true`，说明整棵子树是借用自内核页表的共享结构，回溯时绝不清空该根槽位、也不释放借用子树中的物理帧。

### 3.3 里程碑 M3.3：`TlbFlusher` 优化

- **零堆分配的区间合并结构**：
  - `page_table_multiarch` 是 `no_std` 底层库，不能引入动态堆分配，因此仍使用定长 `ArrayVec`，但把原来的 `ArrayVec<VirtAddr, 32>` 改为 `ArrayVec<TlbFlushRange, MAX_RANGES>`，每项记录 `(start, page_size, count)`，其中 `start` 按 `page_size` 向下对齐。
  - `push(vaddr, page_size)` 时依次处理：
    1. **去重/包含**：若该页已落在已有区间内（包括重复刷同一页，或落在已记录的大页范围内），直接跳过；
    2. **相邻合并**：若与已有同 `page_size` 区间前接或后接，直接扩展区间（如果恰好把两段连起来，则合并为一段释放一个槽位）；
    3. **大页吸收小页**：若推入的是 2M/1G 大页，移除被它完全覆盖的较小页区间，避免重复刷新；
    4. **阈值退化**：单独维护本次预计发射的单页刷新总数 `total_pages`（各区间 `count` 之和）。只有当 `total_pages > threshold`（单页刷新过多）或离散区间数超出 `MAX_RANGES` 时，才退化为 `TlbFlusher::Full`。
- **可配置阈值与测试可观测性**：
  - 默认阈值保持 32，保证原有 `pt.cursor()` 调用方式完全兼容；同时新增可指定阈值的接口（如 `pt.cursor_with_threshold(n)`），方便在 QEMU 中对照测量 8/16/32/64/128 等不同阈值的表现。
  - 将“刷新计划的合并与决策”和 `#[cfg(target_os = "none")]` 的硬件指令发射拆开，提供刷新计划统计查询接口，使宿主机单测也能在不执行特权指令的情况下完整验证去重、合并和阈值退化逻辑。
