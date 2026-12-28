use std::{
    alloc::{self, Layout},
    collections::HashSet,
    fs,
    path::Path,
    sync::atomic::{AtomicUsize, Ordering},
    time::Instant,
};

use memory_addr::{PAGE_SIZE_4K, PhysAddr, VirtAddr};
use page_table_entry::{GenericPTE, MappingFlags};
use page_table_multiarch::{
    DEFAULT_FLUSH_TLB_THRESHOLD, PageSize, PageTable64, PagingHandler, PagingMetaData, TlbFlushPlan,
};

struct Bench4LevelMeta;
impl PagingMetaData for Bench4LevelMeta {
    const LEVELS: usize = 4;
    const PA_MAX_BITS: usize = 52;
    const VA_MAX_BITS: usize = 48;
    type VirtAddr = VirtAddr;

    fn flush_tlb(_vaddr: Option<Self::VirtAddr>) {}
}

#[derive(Clone, Copy, Default)]
#[repr(transparent)]
struct MockRvPte(u64);

const V_BIT: u64 = 1 << 0;
const R_BIT: u64 = 1 << 1;
const W_BIT: u64 = 1 << 2;
const X_BIT: u64 = 1 << 3;
const PPN_MASK: u64 = ((1u64 << 44) - 1) << 10;

impl core::fmt::Debug for MockRvPte {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "MockRvPte({:#x})", self.0)
    }
}

impl MockRvPte {
    #[inline]
    fn encode_flags(flags: MappingFlags) -> u64 {
        let mut bits = 0u64;
        if flags.contains(MappingFlags::READ) {
            bits |= R_BIT;
        }
        if flags.contains(MappingFlags::WRITE) {
            bits |= W_BIT;
        }
        if flags.contains(MappingFlags::EXECUTE) {
            bits |= X_BIT;
        }
        if bits != 0 {
            bits |= V_BIT;
        }
        bits
    }
}

impl GenericPTE for MockRvPte {
    fn new_page(paddr: PhysAddr, flags: MappingFlags, _is_huge: bool) -> Self {
        let ppn = ((paddr.as_usize() >> 12) as u64) << 10;
        Self(ppn | Self::encode_flags(flags))
    }

    fn new_table(paddr: PhysAddr) -> Self {
        let ppn = ((paddr.as_usize() >> 12) as u64) << 10;
        Self(ppn | V_BIT)
    }

    fn paddr(&self) -> PhysAddr {
        PhysAddr::from_usize((((self.0 & PPN_MASK) >> 10) << 12) as usize)
    }

    fn flags(&self) -> MappingFlags {
        let mut flags = MappingFlags::empty();
        if (self.0 & R_BIT) != 0 {
            flags |= MappingFlags::READ;
        }
        if (self.0 & W_BIT) != 0 {
            flags |= MappingFlags::WRITE;
        }
        if (self.0 & X_BIT) != 0 {
            flags |= MappingFlags::EXECUTE;
        }
        flags
    }

    fn set_paddr(&mut self, paddr: PhysAddr) {
        let ppn = ((paddr.as_usize() >> 12) as u64) << 10;
        self.0 = (self.0 & !PPN_MASK) | ppn;
    }

    fn set_flags(&mut self, flags: MappingFlags, _is_huge: bool) {
        self.0 = (self.0 & PPN_MASK) | Self::encode_flags(flags);
    }

    fn bits(self) -> usize {
        self.0 as usize
    }

    fn is_unused(&self) -> bool {
        self.0 == 0
    }

    fn is_present(&self) -> bool {
        (self.0 & V_BIT) != 0
    }

    fn is_huge(&self) -> bool {
        (self.0 & (R_BIT | X_BIT)) != 0
    }

    fn clear(&mut self) {
        self.0 = 0;
    }
}

static LIVE_FRAMES: AtomicUsize = AtomicUsize::new(0);
static PEAK_FRAMES: AtomicUsize = AtomicUsize::new(0);
static TOTAL_ALLOCS: AtomicUsize = AtomicUsize::new(0);
static TOTAL_DEALLOCS: AtomicUsize = AtomicUsize::new(0);

fn reset_stats() {
    LIVE_FRAMES.store(0, Ordering::Relaxed);
    PEAK_FRAMES.store(0, Ordering::Relaxed);
    TOTAL_ALLOCS.store(0, Ordering::Relaxed);
    TOTAL_DEALLOCS.store(0, Ordering::Relaxed);
}

struct BenchHandler;
impl PagingHandler for BenchHandler {
    fn alloc_frames(num: usize, align: usize) -> Option<PhysAddr> {
        let layout = Layout::from_size_align(num * PAGE_SIZE_4K, align).ok()?;
        let ptr = unsafe { alloc::alloc_zeroed(layout) };
        if ptr.is_null() {
            return None;
        }
        let live = LIVE_FRAMES.fetch_add(num, Ordering::Relaxed) + num;
        PEAK_FRAMES.fetch_max(live, Ordering::Relaxed);
        TOTAL_ALLOCS.fetch_add(num, Ordering::Relaxed);
        Some(PhysAddr::from_usize(ptr as usize))
    }

    fn dealloc_frames(paddr: PhysAddr, num: usize) {
        LIVE_FRAMES.fetch_sub(num, Ordering::Relaxed);
        TOTAL_DEALLOCS.fetch_add(num, Ordering::Relaxed);
        let layout = Layout::from_size_align(num * PAGE_SIZE_4K, PAGE_SIZE_4K).unwrap();
        unsafe { alloc::dealloc(paddr.as_usize() as *mut u8, layout) };
    }

    fn phys_to_virt(paddr: PhysAddr) -> VirtAddr {
        VirtAddr::from_usize(paddr.as_usize())
    }
}

type BenchPt = PageTable64<Bench4LevelMeta, MockRvPte, BenchHandler>;

/// Exact count of intermediate + root frames retained by v0.6.2 (no
/// reclamation) after touching the given sequence of 4K virtual addresses in a
/// 4-level table.
fn baseline_retained_frames_4level(rounds: usize, stride: usize) -> usize {
    let mut p3_tables = HashSet::new();
    let mut p2_tables = HashSet::new();
    let mut p1_tables = HashSet::new();
    for i in 0..rounds {
        let va = (i + 1) * stride;
        let i4 = (va >> 39) & 0x1ff;
        let i3 = (va >> 30) & 0x1ff;
        let i2 = (va >> 21) & 0x1ff;
        p3_tables.insert(i4);
        p2_tables.insert((i4, i3));
        p1_tables.insert((i4, i3, i2));
    }
    1 + p3_tables.len() + p2_tables.len() + p1_tables.len()
}

/// Experiment 1: Empty intermediate page table reclamation under sparse
/// map/unmap.
fn run_exp1_sparse_reclaim(out_dir: &Path) {
    let rw = MappingFlags::READ | MappingFlags::WRITE;
    let mut csv = String::from(
        "pattern,rounds,baseline_live_frames,baseline_kib,improved_live_frames,\
         improved_peak_frames,improved_allocs,improved_deallocs_before_drop,frame_reduction_pct,\
         elapsed_us\n",
    );

    println!("=== Experiment 1: Sparse map/unmap Empty Intermediate PT Reclamation (4-level) ===");
    for &(pattern, stride) in &[
        ("stride_2m", PageSize::Size2M as usize),
        ("stride_1g", PageSize::Size1G as usize),
    ] {
        for &rounds in &[64usize, 256, 1024, 4096, 8192] {
            reset_stats();
            let t0 = Instant::now();
            let mut pt = BenchPt::try_new().unwrap();
            for i in 0..rounds {
                let va = VirtAddr::from_usize((i + 1) * stride);
                let pa = PhysAddr::from_usize(0x8000_0000 + i * PAGE_SIZE_4K);
                let mut cursor = pt.cursor();
                cursor.map(va, pa, PageSize::Size4K, rw).unwrap();
                cursor.unmap(va).unwrap();
            }
            let elapsed_us = t0.elapsed().as_micros();
            let live_after = LIVE_FRAMES.load(Ordering::Relaxed);
            let peak = PEAK_FRAMES.load(Ordering::Relaxed);
            let allocs = TOTAL_ALLOCS.load(Ordering::Relaxed);
            let deallocs = TOTAL_DEALLOCS.load(Ordering::Relaxed);
            drop(pt);
            assert_eq!(LIVE_FRAMES.load(Ordering::Relaxed), 0);

            let baseline_live = baseline_retained_frames_4level(rounds, stride);
            let baseline_kib = baseline_live * 4;
            let reduction_pct =
                ((baseline_live - live_after) as f64 / baseline_live as f64) * 100.0;

            println!(
                "  {:10} rounds={:4} baseline_live={:5} ({:5} KiB) improved_live={:2} peak={:2} \
                 reduction={:6.2}% elapsed={:5}us",
                pattern,
                rounds,
                baseline_live,
                baseline_kib,
                live_after,
                peak,
                reduction_pct,
                elapsed_us
            );
            csv.push_str(&format!(
                "{},{},{},{},{},{},{},{},{:.2},{}\n",
                pattern,
                rounds,
                baseline_live,
                baseline_kib,
                live_after,
                peak,
                allocs,
                deallocs,
                reduction_pct,
                elapsed_us
            ));
        }
    }

    fs::write(out_dir.join("exp1_sparse_reclaim.csv"), csv).unwrap();
}

/// Experiment 2: Pure 4K mapping vs. Huge Page + On-Demand Split for localized
/// subrange protect.
fn run_exp2_huge_split_vs_4k(out_dir: &Path) {
    let rw = MappingFlags::READ | MappingFlags::WRITE;
    let ro = MappingFlags::READ;
    let protect_pages = 16usize;
    let query_samples = 100_000usize;

    let mut csv = String::from(
        "region_mib,mode,frames_after_map,frames_after_protect,frames_after_unmap,map_us,\
         protect_us,query_100k_us,unmap_us\n",
    );

    println!(
        "\n=== Experiment 2: Pure 4K vs Huge Page + On-Demand Split (protect 16x4K, 100k queries) \
         ==="
    );
    for &region_mib in &[16usize, 64, 256, 1024, 4096] {
        let region_bytes = region_mib * 1024 * 1024;
        let base_va = VirtAddr::from_usize(0x4000_0000); // 1G-aligned
        let base_pa = 0x8000_0000usize; // 1G-aligned
        let protect_va = VirtAddr::from_usize(base_va.as_usize() + 3 * PAGE_SIZE_4K);
        let protect_bytes = protect_pages * PAGE_SIZE_4K;

        for &(mode, allow_huge) in &[("pure_4k", false), ("huge_plus_split", true)] {
            reset_stats();
            let mut pt = BenchPt::try_new().unwrap();

            let t_map = Instant::now();
            pt.cursor()
                .map_region(
                    base_va,
                    |va| PhysAddr::from_usize(base_pa + (va.as_usize() - base_va.as_usize())),
                    region_bytes,
                    rw,
                    allow_huge,
                )
                .unwrap();
            let map_us = t_map.elapsed().as_micros();
            let frames_after_map = LIVE_FRAMES.load(Ordering::Relaxed);

            let t_prot = Instant::now();
            pt.cursor()
                .protect_region(protect_va, protect_bytes, ro)
                .unwrap();
            let protect_us = t_prot.elapsed().as_micros();
            let frames_after_protect = LIVE_FRAMES.load(Ordering::Relaxed);

            // Deterministic pseudo-random query across the region.
            let num_4k = region_bytes / PAGE_SIZE_4K;
            let mut x: u64 = 0x9e37_79b9_7f4a_7c15;
            let mut checksum = 0usize;
            let t_query = Instant::now();
            for _ in 0..query_samples {
                x = x.wrapping_mul(6364136223846793005).wrapping_add(1);
                let idx = (x as usize) % num_4k;
                let va = VirtAddr::from_usize(base_va.as_usize() + idx * PAGE_SIZE_4K);
                let (pa, ..) = pt.query(va).unwrap();
                checksum ^= pa.as_usize();
            }
            let query_us = t_query.elapsed().as_micros();
            std::hint::black_box(checksum);

            let t_unmap = Instant::now();
            pt.cursor().unmap_region(base_va, region_bytes).unwrap();
            let unmap_us = t_unmap.elapsed().as_micros();
            let frames_after_unmap = LIVE_FRAMES.load(Ordering::Relaxed);

            drop(pt);
            assert_eq!(LIVE_FRAMES.load(Ordering::Relaxed), 0);

            println!(
                "  {:4} MiB {:15} frames(map={:4},prot={:4},unmap={:1}) \
                 time_us(map={:6},prot={:3},q100k={:5},unmap={:6})",
                region_mib,
                mode,
                frames_after_map,
                frames_after_protect,
                frames_after_unmap,
                map_us,
                protect_us,
                query_us,
                unmap_us
            );
            csv.push_str(&format!(
                "{},{},{},{},{},{},{},{},{}\n",
                region_mib,
                mode,
                frames_after_map,
                frames_after_protect,
                frames_after_unmap,
                map_us,
                protect_us,
                query_us,
                unmap_us
            ));
        }
    }

    fs::write(out_dir.join("exp2_huge_split_vs_4k.csv"), csv).unwrap();
}

/// Faithful simulation of the v0.6.2 baseline TlbFlusher (`ArrayVec<VirtAddr,
/// 32>`, no dedup).
fn baseline_flusher_counts(push_count: usize) -> (usize, usize) {
    if push_count == 0 {
        (0, 0)
    } else if push_count <= DEFAULT_FLUSH_TLB_THRESHOLD {
        (push_count, 0)
    } else {
        (0, 1)
    }
}

/// Experiment 3: Baseline vs Improved TlbFlusher across workloads and
/// thresholds.
fn run_exp3_tlb_flusher(out_dir: &Path) {
    let rw = MappingFlags::READ | MappingFlags::WRITE;
    let ro = MappingFlags::READ;
    let mut csv = String::from(
        "workload,threshold,raw_pushes,baseline_single,baseline_full,improved_ranges,\
         improved_single,improved_full,op_ns\n",
    );

    println!("\n=== Experiment 3: TlbFlusher Strategy & Threshold Comparison ===");
    let mut pt = BenchPt::try_new().unwrap();

    let mut record = |workload: &str,
                      threshold: usize,
                      raw_pushes: usize,
                      ranges_used: usize,
                      single: usize,
                      full: usize,
                      op_ns: u128| {
        let (b_single, b_full) = baseline_flusher_counts(raw_pushes);
        println!(
            "  {:24} T={:3} pushes={:4} baseline(s={:2},f={}) -> \
             improved(ranges={:2},s={:3},f={}) {:6}ns",
            workload, threshold, raw_pushes, b_single, b_full, ranges_used, single, full, op_ns
        );
        csv.push_str(&format!(
            "{},{},{},{},{},{},{},{},{}\n",
            workload, threshold, raw_pushes, b_single, b_full, ranges_used, single, full, op_ns
        ));
    };

    // 1. Repeat protect on the same page 1000 times (with unaligned offsets).
    let va0 = VirtAddr::from_usize(0x0010_0000);
    pt.cursor()
        .map(va0, PhysAddr::from_usize(0x8000_0000), PageSize::Size4K, rw)
        .unwrap();
    {
        let t0 = Instant::now();
        let mut cursor = pt.cursor();
        for i in 0..1000 {
            let va = VirtAddr::from_usize(va0.as_usize() + ((i * 64) & 0xfff));
            cursor
                .protect(va, if i % 2 == 0 { ro } else { rw })
                .unwrap();
        }
        let ranges_used = match cursor.flush_plan() {
            TlbFlushPlan::Ranges { ranges, .. } => ranges.len(),
            _ => 0,
        };
        let (mut s, mut f) = (0, 0);
        cursor.flush_with(|va| {
            if va.is_some() {
                s += 1;
            } else {
                f += 1;
            }
        });
        record(
            "repeat_same_page_1000",
            32,
            1000,
            ranges_used,
            s,
            f,
            t0.elapsed().as_nanos(),
        );
    }
    pt.cursor().unmap(va0).unwrap();

    // 2. 1000 protects cycling across 4 contiguous pages.
    let base4 = VirtAddr::from_usize(0x0012_0000);
    pt.cursor()
        .map_region(
            base4,
            |va| PhysAddr::from_usize(0x8010_0000 + (va.as_usize() - base4.as_usize())),
            4 * PAGE_SIZE_4K,
            rw,
            false,
        )
        .unwrap();
    {
        let t0 = Instant::now();
        let mut cursor = pt.cursor();
        for i in 0..1000 {
            let va = VirtAddr::from_usize(base4.as_usize() + (i % 4) * PAGE_SIZE_4K);
            cursor
                .protect(va, if (i / 4) % 2 == 0 { ro } else { rw })
                .unwrap();
        }
        let ranges_used = match cursor.flush_plan() {
            TlbFlushPlan::Ranges { ranges, .. } => ranges.len(),
            _ => 0,
        };
        let (mut s, mut f) = (0, 0);
        cursor.flush_with(|va| {
            if va.is_some() {
                s += 1;
            } else {
                f += 1;
            }
        });
        record(
            "repeat_4_pages_x250",
            32,
            1000,
            ranges_used,
            s,
            f,
            t0.elapsed().as_nanos(),
        );
    }
    pt.cursor().unmap_region(base4, 4 * PAGE_SIZE_4K).unwrap();

    // 3. Contiguous map_region across page counts & thresholds.
    for &(pages, threshold) in &[
        (16usize, 32usize),
        (32, 32),
        (48, 32),
        (48, 64),
        (64, 32),
        (64, 64),
        (128, 128),
        (256, 32),
        (1024, 32),
    ] {
        let base = VirtAddr::from_usize(0x0100_0000);
        let size = pages * PAGE_SIZE_4K;
        let t0 = Instant::now();
        let mut cursor = pt.cursor_with_flush_threshold(threshold);
        cursor
            .map_region(
                base,
                |va| PhysAddr::from_usize(0x8200_0000 + (va.as_usize() - base.as_usize())),
                size,
                rw,
                false,
            )
            .unwrap();
        let ranges_used = match cursor.flush_plan() {
            TlbFlushPlan::Ranges { ranges, .. } => ranges.len(),
            _ => 0,
        };
        let (mut s, mut f) = (0, 0);
        cursor.flush_with(|va| {
            if va.is_some() {
                s += 1;
            } else {
                f += 1;
            }
        });
        let ns = t0.elapsed().as_nanos();
        drop(cursor);
        pt.cursor().unmap_region(base, size).unwrap();

        let label = format!("contig_map_{}", pages);
        record(&label, threshold, pages, ranges_used, s, f, ns);
    }

    // 4. 2M huge page split + protect 16x 4K pages starting at 2M base.
    let huge_base = VirtAddr::from_usize(0x0400_0000);
    pt.cursor()
        .map(
            huge_base,
            PhysAddr::from_usize(0x8400_0000),
            PageSize::Size2M,
            rw,
        )
        .unwrap();
    {
        let t0 = Instant::now();
        let mut cursor = pt.cursor();
        cursor
            .protect_region(huge_base, 16 * PAGE_SIZE_4K, ro)
            .unwrap();
        let ranges_used = match cursor.flush_plan() {
            TlbFlushPlan::Ranges { ranges, .. } => ranges.len(),
            _ => 0,
        };
        let (mut s, mut f) = (0, 0);
        cursor.flush_with(|va| {
            if va.is_some() {
                s += 1;
            } else {
                f += 1;
            }
        });
        record(
            "split_2m_protect_16",
            32,
            17,
            ranges_used,
            s,
            f,
            t0.elapsed().as_nanos(),
        );
    }
    pt.cursor()
        .unmap_region(huge_base, PageSize::Size2M as usize)
        .unwrap();

    // 5. 64 disjoint non-adjacent pages (stride = 2 pages) with threshold = 128
    //    -> hits MAX_RANGES=32 cap.
    {
        let t0 = Instant::now();
        let mut cursor = pt.cursor_with_flush_threshold(128);
        for i in 0..64 {
            let va = VirtAddr::from_usize(0x1000_0000 + i * 2 * PAGE_SIZE_4K);
            cursor
                .map(
                    va,
                    PhysAddr::from_usize(0x9000_0000 + i * PAGE_SIZE_4K),
                    PageSize::Size4K,
                    rw,
                )
                .unwrap();
        }
        let ranges_used = match cursor.flush_plan() {
            TlbFlushPlan::Ranges { ranges, .. } => ranges.len(),
            _ => 0,
        };
        let (mut s, mut f) = (0, 0);
        cursor.flush_with(|va| {
            if va.is_some() {
                s += 1;
            } else {
                f += 1;
            }
        });
        let ns = t0.elapsed().as_nanos();
        drop(cursor);
        for i in 0..64 {
            let va = VirtAddr::from_usize(0x1000_0000 + i * 2 * PAGE_SIZE_4K);
            pt.cursor().unmap(va).unwrap();
        }
        record("disjoint_64_T128", 128, 64, ranges_used, s, f, ns);
    }

    drop(pt);
    fs::write(out_dir.join("exp3_tlb_flusher.csv"), csv).unwrap();
}

fn main() {
    let out_dir = Path::new("docs/results");
    fs::create_dir_all(out_dir).expect("create docs/results");
    run_exp1_sparse_reclaim(out_dir);
    run_exp2_huge_split_vs_4k(out_dir);
    run_exp3_tlb_flusher(out_dir);
    println!("\nWrote CSV results to {}", out_dir.display());
}
