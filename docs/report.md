# `page_table_multiarch` 综合实验报告

本实验针对 ArceOS 生态中的多架构硬件页表组件 `arceos-org/page_table_multiarch` v0.6.2（基线 commit `4571425`）展开复现、分析、测试补全和改进。实验代码存放在 `FJ-chen03/page_table_multiarch`，测试环境为 Linux x86_64（`rustc 1.103.0-nightly`）以及 QEMU 4.2.1 `riscv64-virt`（配合 OpenSBI v1.9 与 ArceOS commit `8d2e6f97ef`，运行在 Sv39 三级硬件分页模式下）。

## 1. 源码结构与基线问题

仓库分为两个 `no_std` crate：`page_table_entry` 定义了通用权限标志 `MappingFlags` 和页表项接口 `GenericPTE`，并实现了 x86_64、RISC-V、AArch64、ARM32 和 LoongArch64 的硬件 PTE 编码；`page_table_multiarch` 则在此之上实现了架构无关的多级页表 `PageTable64<M, PTE, H>`。三个泛型把硬件级数与 TLB 刷新（`PagingMetaData`）、页表项位格式（`GenericPTE`）以及物理帧分配（`PagingHandler`）拆分开，使一套查表和区间操作代码可以复用到所有 64 位平台。

修改页表必须先通过 `pt.cursor()` 获取 `PageTable64Cursor`。Cursor 内部挂着一个 `TlbFlusher`，调用 `map`、`remap`、`protect`、`unmap` 时先把待刷新的虚拟地址攒起来，等 Cursor 离开作用域触发 `Drop`（或者手动调 `flush()`）再一次性刷 TLB。开启 `copy-from` 特性后，`PageTable64` 还会维护一个 512 位的 `borrowed_entries` 位图，用于在进程浅拷贝内核高半区根表项后，避免退出释放页表时误删内核的共享子树。

先按仓库原有的 CI 流程复现基线时，虽然编译、clippy 和文档检查都能过，但宿主机 `cargo test` 实际上只执行了 `tests/alloc_tests.rs` 里的 `test_dealloc_x86` 一个用例（按 `target_arch` 条件编译），大页、区间操作、异常路径、`copy-from` 和 TLB 刷新都没有覆盖。

为了摸清原有实现的真实行为，先在不修改 `src/` 的前提下补了两套基线测试：一套是宿主机多架构集成测试 `tests/baseline_tests.rs`（15 个用例，覆盖 3 级 Sv39、4 级 Sv48/x86_64、模拟 AArch64 PTE 和可注入 OOM 的帧统计分配器）；另一套是接入 ArceOS 的 QEMU RISC-V64 Sv39 系统测试 `arceos-ptlab`（源码补丁和脚本放在 `kernel/`，基线日志保存在 `kernel/logs/baseline.log`）。跑下来暴露出四个具体问题：

1. 大页子区间操作会直接 panic。`map_region(..., allow_huge = true)` 能建立 2M/1G 大页映射，但 `unmap_region` 和 `protect_region` 直接断言当前查到的页必须与操作起点对齐且尺寸不超过剩余长度。只要对 2M 大页内部某几个 4K 页改权限或解除映射，程序就会触发断言崩溃；而且这两个函数入口也没有返回 `PagingError::NotAligned`。
2. AArch64 风格的空表项会被误判成大页。AArch64 用 `!NON_BLOCK`（bit 1 为 0）表示块映射，全 0 的未映射项调 `is_huge()` 也会返回 `true`。原版的 `get_entry` 和 `get_entry_mut` 在判 `is_huge()` 前漏了 `is_present()`，导致对未映射区域执行 `protect_region` 时错误返回 `Size1G` 并触发后续断言崩溃。
3. 解除映射后不回收变空的中间页表。`unmap` 只把叶子 PTE 清零，不检查并释放已经全空的中间表。宿主机 4 级页表做 64 轮稀疏 4K 映射加解映射后，所有映射都已清空，却还残留 67 个页表帧；QEMU Sv39 三级页表同样残留 66 个页表帧，中途 `dealloc_frame` 调用次数为 0，直到整个 `PageTable64` 被 `Drop` 才释放。
4. `TlbFlusher` 策略过于简单（`lib.rs` 里原本就留了 `TODO`）。它直接用一个固定 32 项的 `ArrayVec<VirtAddr, 32>` 存地址，既不按页对齐也不去重、不合并区间。在 QEMU 中对同一个 4K 页连续做 40 次 `protect`，本来只需刷 1 次该页，结果第 33 次就溢出退化成了全量 `sfence.vma_all`。此外阈值写死为 32，且 `flush()` 被 `#[cfg(target_os = "none")]` 包住，宿主机测试无法检查刷新计划。

## 2. 改进设计与实现

针对上述问题，整个改造分成三个里程碑逐步完成，每个阶段都补齐对应单测并在 QEMU 下重新验证。

### 2.1 大页按需分裂（M3.1，`src/bits64.rs`）

动手写分裂之前，先把 `get_entry` 和 `get_entry_mut` 中判断大页的条件改成 `entry.is_present() && entry.is_huge()`。这个改法既消除了 AArch64 全 0 空表项的误判，又不会影响 LoongArch64 的中间目录项（其 `new_table` 不置 `V` 位，但 `is_huge()` 为 `false`）。

随后在 `PageTable64` 里实现了内部方法 `split_huge_page(vaddr, from_size, target_size)`，处理 `1G → 2M`、`2M → 4K` 以及级联的 `1G → 2M → 4K`。实现上重点把控了三件事：

- 子表大页标志：`1G` 拆成 512 个 `2M` 时，新表是 `p2`，子项本身依然是大页，所以调用 `GenericPTE::new_page` 时 `is_huge` 必须传 `true`；`2M` 拆成 512 个 `4K` 时 `is_huge` 传 `false`。
- 写入顺序与 OOM 回滚：必须先 `alloc_table()` 分配并清零新子表，填满 512 个连续物理地址和原 `flags` 的子项，最后再把父级大页 PTE 替换成 `GenericPTE::new_table(child_paddr)`。这样如果内存分配失败返回 `NoMemory`，父级大页还没动过，原映射丝毫无损。做 `1G → 2M → 4K` 级联分裂时，先依次把 `p2` 和 `p1` 两张表都分配并填好再改 `p3`；万一第二张表 `p1` 分配失败，就立刻释放已经分配的 `p2` 再返回 `NoMemory`，不会漏帧。
- 区间入口与共享保护：`unmap_region` 和 `protect_region` 入口统一校验 4K 对齐，不对齐返回 `Err(PagingError::NotAligned)`。遍历区间时根据 `target_split_size` 按需分裂，每次分裂后把原大页地址推入 `TlbFlusher`。在 `protect_region` 中，如果遇到的整块大页权限已经和目标一致，直接跳过不再白白分裂。如果启用了 `copy-from` 且大页落在 `borrowed_entries` 标记的根级共享槽位上，则直接返回 `Err(PagingError::MappedToHugePage)`，防止修改内核共享页表。

### 2.2 空中间页表逐级回收（M3.2，`src/bits64.rs`）

为了在 `unmap` 时把变空的中间表立即还给物理帧分配器，新增了 `unmap_entry` 和 `is_table_empty`，让 `PageTable64Cursor::unmap`（以及内部调用它的 `unmap_region`）直接复用。

查表下行时，用栈上定长数组 `[(PhysAddr, usize, PhysAddr); 3]` 记录经过的每一级 `(父表地址, 父槽位索引, 子表地址)`，全程不需要堆分配。清掉叶子 PTE 后，如果对应根槽位不属于 `copy-from` 的借用项，就按路径逆序自底向上回溯：只要子表 512 项全空，就先清空父表对应槽位、再调用 `H::dealloc_frame` 释放子表物理帧；遇到任意一张还有兄弟项的表，或者退到根表本身，就立刻停止。

这里有两个细节比较关键。第一是“先清父表项、再释放子帧”的顺序：如果先释放子帧，物理帧马上被别处复用而父表还指着它，MMU 就会读到脏数据；反过来先断链再释放，既避免悬空指针，也保证后续 `PageTable64::drop` 里的 `dealloc_tree` 遇到空项直接跳过，绝不会出现 double-free。第二是顺手给 `is_table_empty` 加了个小优化：在扫完整张 512 项表之前，先看刚清空位置 `hint_idx` 左右相邻的两个槽位 `(hint_idx ± 1) & 511`。在 `unmap_region` 顺序解除一大片连续页时，前 511 次都在 \(O(1)\) 命中非空邻居直接返回，只有删完第 512 项时才扫描全表，避免了 \(O(512^2)\) 的无谓开销。

### 2.3 `TlbFlusher` 重构（M3.3，`src/lib.rs`、`src/bits64.rs`、`src/bits32.rs`）

`page_table_multiarch` 是底层 `no_std` 库，不能引入动态堆分配，所以重构后的 `TlbFlusher` 依然使用 `ArrayVec`，但把存裸地址改成存有序区间 `TlbFlushRange { start, page_size, count }`（最多 32 个区间），同时单独记录预计要发的单页刷新总数 `total_pages` 和退化阈值 `threshold`。

每次 `push(vaddr, page_size)` 的流程分为几步：先把 `vaddr` 向下对齐到 `page_size`；如果 `threshold == 0` 直接转 `Full`；接着用不产生整数溢出的 `contains_flush_addr` 检查该地址是否已经被已有区间覆盖——这个去重必须在检查 `total_pages >= threshold` 之前完成，否则对同一页重复操作还是会把计数器顶爆。对于 `map_region`/`unmap_region` 最常见的单区间顺序追加，直接走 \(O(1)\) 快路径把 `count` 加 1；一般情况则按 `(page_size, start)` 二分定位插入点，根据左右同粒度邻居是否相接分别做左扩、右扩、填洞合并或者插入新区间。只要总页数超过 `threshold` 或者不相邻的碎片区间超过 32 个，就退化为 `Full`。

实现这一步时，修正了前期设计里的一个隐患。最初曾打算让 2M 大页区间顺便把落在其内部的 4K 子页刷新也吸收掉，但对照 RISC-V 和 x86_64 手册后发现这不安全：`sfence.vma(base)` 和 `invlpg(base)` 只会使包含 `base` 的 TLB 项失效，清不掉地址在 `base + 4K` 处的 4K TLB 项（例如大页分裂后乱序 CPU 投机预取了 `base + 4K`，或者先改 4K 再映射 2M）。因此最终实现只在刷新地址完全重合（比如分裂 2M 后紧接着改 `base` 处的 4K 页）或同粒度区间包含时才去重，跨粒度的不同地址一律保留。

在接口方面，给 `PagingMetaData` 加了默认值为 `32` 的关联常量 `FLUSH_TLB_THRESHOLD`，原有架构实现和 ArceOS 无需改动就能直接编译；同时在 `PageTable64` 和 `PageTable32` 上增加了 `cursor_with_flush_threshold` 和 `set_flush_threshold` 供按次调优。为了解决宿主机无法测 TLB 刷新的问题，把刷新逻辑拆成无条件执行回调的 `flush_with(f)` 和保留 `#[cfg(target_os = "none")]` 守卫的 `flush()`，并提供只读视图 `cursor.flush_plan()`，这样宿主机单测既不会执行特权指令导致崩溃，又能精确校验每一次刷新计划。

## 3. 实验验证与量化结果

完成三项改进后，宿主机集成测试扩展到了 5 个测试文件（`alloc_tests`、`baseline_tests`、`huge_split_tests`、`reclaim_tests`、`tlb_flusher_tests`），`cargo test --all-features` 共 33 个单测和 2 个 doctest 全部通过，x86_64、RISC-V64、AArch64、LoongArch64、ARMv7a 五个裸机目标的 `clippy`/`build` 以及严格 `docsrs` 文档检查均无错误。

### 3.1 宿主机量化对照

在 release 模式下运行 `page_table_multiarch/examples/benchmark.rs`，结果保存在 `docs/results/` 的三个 CSV 文件中。

第一组实验（`exp1_sparse_reclaim.csv`）在 4 级页表上循环执行单页 `map` 后立刻 `unmap`，分别以 2M 和 1G 为步长推进，最多跑到 8192 轮：

| 访问步长 | 轮次 | 基线残留帧数（内存） | 改进后残留帧数 | 改进后峰值帧数 | 帧数下降 | 耗时 (us) |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| 2M (`stride_2m`) | 64 | 67 (268 KiB) | 1 | 4 | 98.51% | 239 |
| 2M (`stride_2m`) | 1024 | 1029 (4.0 MiB) | 1 | 4 | 99.90% | 1334 |
| 2M (`stride_2m`) | 8192 | 8211 (32.1 MiB) | 1 | 4 | 99.99% | 8586 |
| 1G (`stride_1g`) | 64 | 130 (520 KiB) | 1 | 4 | 99.23% | 68 |
| 1G (`stride_1g`) | 1024 | 2052 (8.0 MiB) | 1 | 4 | 99.95% | 1075 |
| 1G (`stride_1g`) | 8192 | 16402 (64.1 MiB) | 1 | 4 | 99.99% | 8489 |

可以看到，原版不回收时页表内存随稀疏映射次数线性增长，8192 轮跨 1G 映射会滞留 64.1 MiB 的空表；加上逐级回收后，无论跑多少轮，结束后都只剩根表这 1 帧，运行过程中的峰值也恒定在 4 帧（一条完整的 4 级路径）。

第二组实验（`exp2_huge_split_vs_4k.csv`）对比了大块区域中需要局部修改 16 个 4K 页权限的场景。原版因为不支持分裂，调用方只能被迫全程关闭大页（`pure_4k`）；改进后可以先用大页映射，修改局部权限时再按需分裂（`huge_plus_split`）。在 16 MiB 到 4 GiB 之间测了页表帧数、映射/改权限/解映射耗时，以及 10 万次伪随机 `query` 的耗时：

| 区域大小 | 模式 | map 后帧数 | protect 后帧数 | unmap 后帧数 | map (us) | protect (us) | 随机 query 100k 次 (us) | unmap (us) |
| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| 16 MiB | `pure_4k` | 11 | 11 | 1 | 38 | 0 | 576 | 52 |
| 16 MiB | `huge_plus_split` | 3 | 4 | 1 | <1 | 1 | 514 | 7 |
| 64 MiB | `pure_4k` | 35 | 35 | 1 | 148 | 0 | 583 | 208 |
| 64 MiB | `huge_plus_split` | 3 | 4 | 1 | 1 | 1 | 527 | 7 |
| 256 MiB | `pure_4k` | 131 | 131 | 1 | 877 | 0 | 740 | 891 |
| 256 MiB | `huge_plus_split` | 3 | 4 | 1 | 1 | 1 | 497 | 8 |
| 1024 MiB | `pure_4k` | 515 | 515 | 1 | 3573 | 0 | 1593 | 3573 |
| 1024 MiB | `huge_plus_split` | 2 | 4 | 1 | <1 | 1 | 486 | 13 |
| 4096 MiB | `pure_4k` | 2054 | 2054 | 1 | 16121 | 0 | 5038 | 22089 |
| 4096 MiB | `huge_plus_split` | 2 | 4 | 1 | <1 | 4 | 938 | 25 |

区域越大，收益越悬殊。在 4 GiB 规模下，`huge_plus_split` 只用了 4 帧（16 KiB）页表，比纯 4K 的 2054 帧（8.0 MiB）少了 99.8%；`map` 和 `unmap` 从十几、二十几毫秒降到了几十微秒以内（`unmap` 快约 880 倍）；10 万次随机查表耗时从 5038 us 降到了 938 us（快 5.4 倍），除了大部分地址少走了 1~2 级之外，4 帧页表能完全装进 CPU L1 Cache，而 2054 帧在随机访问时会频繁触发 L1/L2 Cache Miss。最后整块 `unmap_region` 时，分裂临时建出来的 `p2`/`p1` 也被 M3.2 回收干净，活跃帧归 1。

第三组实验（`exp3_tlb_flusher.csv`）把基线 `ArrayVec<32>` 策略和改进版 `TlbFlusher` 放在不同负载和阈值下做对照：

| 负载场景 | 阈值 | 原始 push 次数 | 基线 (single / full) | 改进后 (ranges / single / full) |
| --- | ---: | ---: | --- | --- |
| 同页 1000 次 `protect`（含页内偏置） | 32 | 1000 | 0 / 1 | 1 / 1 / 0 |
| 4 页交替 1000 次 `protect` | 32 | 1000 | 0 / 1 | 1 / 4 / 0 |
| 连续 48 页 `map_region` | 32 | 48 | 0 / 1 | 0 / 0 / 1 |
| 连续 48 页 `map_region` | 64 | 48 | 0 / 1 | 1 / 48 / 0 |
| 连续 128 页 `map_region` | 128 | 128 | 0 / 1 | 1 / 128 / 0 |
| 连续 1024 页 `map_region` | 32 | 1024 | 0 / 1 | 0 / 0 / 1 |
| 2M 分裂 + 16×4K `protect` | 32 | 17 | 原版 panic | 2 / 16 / 0 |
| 64 页互不相邻离散映射 | 128 | 64 | 0 / 1 | 0 / 0 / 1 (触及 32 区间上限) |

重复修改同一页或少数几个热页时，1000 次推送被收敛成了 1 次或 4 次单页刷新，不再误触全刷；连续 128 页在阈值放宽到 128 时也只占了 1 个区间槽位，不需要为了支持更大阈值去拉大栈数组；2M 分裂后连改 16 个 4K 页时，2M 基址只刷了一次、其余 15 个 4K 子页也没漏掉；而遇到 64 个完全不连续的离散页时，超过 32 个区间上限就会退化为全刷，保证栈开销有界。

### 3.2 ArceOS QEMU RISC-V64 Sv39 真机分页验证

把改进后的库通过 `[patch.crates-io]` 接入 ArceOS，在 QEMU `riscv64-virt` 的真实 Sv39 三级硬件分页下重跑了 `arceos-ptlab`，并与基线日志对照（完整日志见 `kernel/logs/baseline.log` 与 `kernel/logs/improved.log`）：

| 测试项目 | 基线 (`baseline.log`) | 改进后 (`improved.log`) |
| --- | --- | --- |
| `test_hw_sv39_mmu` | 4K map/remap + `sfence.vma` + 2M 读写通过 | 增加 2M→4K 运行时分裂、局部改只读、挖洞重映射真实读写通过 |
| `test_empty_pt_retention` (64 轮) | `live=66, allocs=66, deallocs=0` | `live=1, allocs=129, deallocs=128` |
| `tlb_repeat_same_page(40)` | `single=0, full=1` | `single=1, full=0` |
| `tlb_contig_pages(32)` | `single=32, full=0` (586 us) | `single=32, full=0` (433 us) |
| `tlb_threshold_sweep(48 页)` | 无此功能 | `T=16/32` 走 `full=1` (351~422 us)；`T=64` 走 `single=48` (595 us) |

实测中能看出两个比较有意思的工程权衡。

第一个在空表回收上：64 轮稀疏测试里，活跃帧确实从 66 降到了 1，但 `allocs` 反而从 66 涨到了 129。原因是 64 轮都在同一个 1G 区域内反复建/删单页，原版不回收，共享的 `p2` 只分配了一次；改进后每轮删完把 `p2` 也回收了，下一轮又要重新分配 `p2`。对于页表这种长期驻留内存，防止稀疏泄漏通常更重要，如果要缓解高频热点区域的页表帧抖动，更合适的做法是在帧分配器层做 per-CPU 缓存，而不是把状态复杂度留在页表库里。

第二个在 TLB 刷新阈值上：48 页测试里，`T=32` 发 1 次全刷耗时 351 us，而 `T=64` 发 48 次单页刷新耗时 595 us，看起来全刷反而更快。这是因为 QEMU TCG 软件仿真每条 `sfence.vma` 都有固定开销，而且这段测试跑完循环就结束了，后面没有紧接着访问其他热页面。在真实硬件的多任务系统里，一次 `sfence.vma_all` 会把内核和其他活跃页面的 TLB 全部清空，导致后续访存集中发生 3~4 级硬件页表遍历，这部分隐性代价远大于多发几十条单页刷新。把阈值做成可配置，正是为了让具体平台能按自己的硬件特性做取舍。

## 4. 局限性与后续思考

1. 没有做反向的 `4K → 2M` 自动合并。合并要求 512 个 4K 项的物理页恰好连续、2M 对齐且权限完全相同，在 `map` 热路径上实时扫描检查代价太高。实际内核（如 Linux THP）一般把这件事交给后台扫描线程异步完成，而不耦合进底层页表操作里。
2. 多核 SMP 下的空表帧回收顺序。现代 CPU 不仅缓存最终 VA→PA 的 TLB，还会缓存中间页表地址（Paging-Structure / Walk Cache）。在单核下 `unmap` 时直接 `dealloc_frame`、等 `Cursor::drop` 再刷 TLB 没有问题；但如果放到多核共享同一张页表的场景，必须在清完父表项并完成跨核 IPI TLB Shootdown 之后，才能真正把空表帧还给分配器（类似 Linux 的 `mmu_gather`），后续可以借 `Cursor` 的 RAII 生命周期来挂载待释放队列。
3. 首次 `map` 的 TLB 刷新。目前向原本为空的 PTE 写入新映射时仍会调用 `flusher.push`。虽然 x86_64 和 RISC-V 规范保证硬件不会缓存无效（negative）TLB 项，理论上首次映射可以省掉刷新，但并非所有架构和虚拟化环境都有同等约束，目前采取保守策略优先保证跨架构正确性。

## 5. 复现步骤

仓库按实验阶段拆分了独立的提交记录：`0f4da82`（Phase 1 复现与分析）、`79b4921`（Phase 2 基线测试与设计）、`de0e5d7`（M3.1 大页分裂）、`1babd6a`（M3.2 空表回收）、`e8024d6`（M3.3 `TlbFlusher` 重构），以及本阶段的基准脚本、日志与报告。

所有验证命令已经整理成 `scripts/` 下的四个分步脚本，可以按需单独运行，也可以直接执行 `scripts/run_all.sh` 串行跑完：

```bash
bash scripts/01_check_and_test.sh       # 格式检查、Clippy、33 个宿主机单测（含 copy-from）
bash scripts/02_cross_build_and_doc.sh  # 5 个裸机目标交叉编译/Clippy + 严格 docsrs 文档检查
bash scripts/03_run_host_benchmarks.sh  # Release 模式三组宿主机量化基准（输出 docs/results/exp*.csv）
bash scripts/04_run_qemu_sv39.sh        # 构建并运行 ArceOS QEMU Sv39 测试，打印前后结果对照

# 一键串行运行上述四步
bash scripts/run_all.sh
```
