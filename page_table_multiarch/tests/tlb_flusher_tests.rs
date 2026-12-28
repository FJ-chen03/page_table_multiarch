use std::{
    alloc::{self, Layout},
    collections::HashSet,
};

use memory_addr::{PAGE_SIZE_4K, PhysAddr, VirtAddr};
use page_table_entry::{GenericPTE, MappingFlags};
use page_table_multiarch::{
    DEFAULT_FLUSH_TLB_THRESHOLD, MAX_TLB_FLUSH_RANGES, PageSize, PageTable64, PagingHandler,
    PagingMetaData, TlbFlushPlan, TlbFlushRange, TlbFlusher,
};

struct DefaultMeta;
impl PagingMetaData for DefaultMeta {
    const LEVELS: usize = 3;
    const PA_MAX_BITS: usize = 56;
    const VA_MAX_BITS: usize = 39;
    type VirtAddr = VirtAddr;

    fn flush_tlb(_vaddr: Option<Self::VirtAddr>) {}
}

struct SmallThresholdMeta;
impl PagingMetaData for SmallThresholdMeta {
    const LEVELS: usize = 3;
    const PA_MAX_BITS: usize = 56;
    const VA_MAX_BITS: usize = 39;
    const FLUSH_TLB_THRESHOLD: usize = 16;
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
const U_BIT: u64 = 1 << 4;
const PPN_MASK: u64 = ((1u64 << 44) - 1) << 10;

impl core::fmt::Debug for MockRvPte {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "MockRvPte({:#x})", self.0)
    }
}

impl MockRvPte {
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
        if flags.contains(MappingFlags::USER) {
            bits |= U_BIT;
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
        if (self.0 & U_BIT) != 0 {
            flags |= MappingFlags::USER;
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

struct SimpleHandler;
impl PagingHandler for SimpleHandler {
    fn alloc_frames(num: usize, align: usize) -> Option<PhysAddr> {
        let layout = Layout::from_size_align(num * PAGE_SIZE_4K, align).ok()?;
        let ptr = unsafe { alloc::alloc_zeroed(layout) };
        if ptr.is_null() {
            None
        } else {
            Some(PhysAddr::from_usize(ptr as usize))
        }
    }

    fn dealloc_frames(paddr: PhysAddr, num: usize) {
        let layout = Layout::from_size_align(num * PAGE_SIZE_4K, PAGE_SIZE_4K).unwrap();
        unsafe { alloc::dealloc(paddr.as_usize() as *mut u8, layout) };
    }

    fn phys_to_virt(paddr: PhysAddr) -> VirtAddr {
        VirtAddr::from_usize(paddr.as_usize())
    }
}

fn collect_flushes<M: PagingMetaData<VirtAddr = VirtAddr>>(
    flusher: &mut TlbFlusher<M>,
) -> Vec<Option<VirtAddr>> {
    let mut out = Vec::new();
    flusher.flush_with(|va| out.push(va));
    out
}

#[test]
fn test_alignment_and_deduplication() {
    let mut pt = PageTable64::<DefaultMeta, MockRvPte, SimpleHandler>::try_new().unwrap();
    let rw = MappingFlags::READ | MappingFlags::WRITE;
    let ro = MappingFlags::READ;
    let va0 = VirtAddr::from_usize(0x0010_0000);
    pt.cursor()
        .map(va0, PhysAddr::from_usize(0x8000_0000), PageSize::Size4K, rw)
        .unwrap();

    // 40 repeated protects on the same page (including unaligned intra-page
    // offsets) must collapse into 1 single-address flush instead of degrading
    // to Full.
    let mut cursor = pt.cursor();
    assert_eq!(cursor.flush_threshold(), DEFAULT_FLUSH_TLB_THRESHOLD);
    assert_eq!(cursor.flush_plan(), TlbFlushPlan::None);
    for i in 0..40 {
        let unaligned = VirtAddr::from_usize(va0.as_usize() + ((i * 73) & 0xfff));
        cursor
            .protect(unaligned, if i % 2 == 0 { ro } else { rw })
            .unwrap();
    }
    assert_eq!(
        cursor.flush_plan(),
        TlbFlushPlan::Ranges {
            ranges: &[TlbFlushRange {
                start: va0,
                page_size: PageSize::Size4K,
                count: 1,
            }],
            total_pages: 1,
        }
    );
    let mut emitted = Vec::new();
    cursor.flush_with(|va| emitted.push(va));
    assert_eq!(emitted, vec![Some(va0)]);
    assert_eq!(cursor.flush_plan(), TlbFlushPlan::None);
    drop(cursor);

    // Reaching exact threshold (32) and pushing duplicates must NOT degrade to
    // Full.
    let mut f = TlbFlusher::<DefaultMeta>::new();
    for i in 0..32 {
        f.push(
            VirtAddr::from_usize(0x2000_0000 + i * PAGE_SIZE_4K),
            PageSize::Size4K,
        );
    }
    for i in 0..32 {
        f.push(
            VirtAddr::from_usize(0x2000_0000 + i * PAGE_SIZE_4K + 0x555),
            PageSize::Size4K,
        );
    }
    assert_eq!(
        f.plan(),
        TlbFlushPlan::Ranges {
            ranges: &[TlbFlushRange {
                start: VirtAddr::from_usize(0x2000_0000),
                page_size: PageSize::Size4K,
                count: 32,
            }],
            total_pages: 32,
        }
    );
    // The 33rd distinct page triggers Full.
    f.push(
        VirtAddr::from_usize(0x2000_0000 + 32 * PAGE_SIZE_4K),
        PageSize::Size4K,
    );
    assert_eq!(f.plan(), TlbFlushPlan::Full);
    assert_eq!(collect_flushes(&mut f), vec![None]);
    assert_eq!(f.plan(), TlbFlushPlan::None);
}

#[test]
fn test_contiguous_and_out_of_order_range_merging() {
    // 1. Ascending sequential 4K pages merge into 1 range.
    let mut f = TlbFlusher::<DefaultMeta>::new();
    for i in 0..8 {
        f.push(
            VirtAddr::from_usize(0x1000 + i * PAGE_SIZE_4K),
            PageSize::Size4K,
        );
    }
    assert_eq!(
        f.plan(),
        TlbFlushPlan::Ranges {
            ranges: &[TlbFlushRange {
                start: VirtAddr::from_usize(0x1000),
                page_size: PageSize::Size4K,
                count: 8,
            }],
            total_pages: 8,
        }
    );
    let emitted = collect_flushes(&mut f);
    assert_eq!(emitted.len(), 8);
    assert_eq!(emitted[0], Some(VirtAddr::from_usize(0x1000)));
    assert_eq!(emitted[7], Some(VirtAddr::from_usize(0x8000)));

    // 2. Descending sequential 4K pages merge into 1 range.
    for i in (0..8).rev() {
        f.push(
            VirtAddr::from_usize(0x1000 + i * PAGE_SIZE_4K),
            PageSize::Size4K,
        );
    }
    assert_eq!(
        f.plan(),
        TlbFlushPlan::Ranges {
            ranges: &[TlbFlushRange {
                start: VirtAddr::from_usize(0x1000),
                page_size: PageSize::Size4K,
                count: 8,
            }],
            total_pages: 8,
        }
    );
    collect_flushes(&mut f);

    // 3. Out-of-order bridging merges left + middle + right into 1 range.
    f.push(VirtAddr::from_usize(0x1000), PageSize::Size4K);
    f.push(VirtAddr::from_usize(0x3000), PageSize::Size4K);
    f.push(VirtAddr::from_usize(0x5000), PageSize::Size4K);
    f.push(VirtAddr::from_usize(0x2000), PageSize::Size4K);
    f.push(VirtAddr::from_usize(0x4000), PageSize::Size4K);
    assert_eq!(
        f.plan(),
        TlbFlushPlan::Ranges {
            ranges: &[TlbFlushRange {
                start: VirtAddr::from_usize(0x1000),
                page_size: PageSize::Size4K,
                count: 5,
            }],
            total_pages: 5,
        }
    );
    collect_flushes(&mut f);

    // 4. Contiguous 2M huge pages merge at 2M granularity.
    f.push(VirtAddr::from_usize(0x40_0123), PageSize::Size2M);
    f.push(VirtAddr::from_usize(0x20_0fff), PageSize::Size2M);
    f.push(VirtAddr::from_usize(0x60_0000), PageSize::Size2M);
    assert_eq!(
        f.plan(),
        TlbFlushPlan::Ranges {
            ranges: &[TlbFlushRange {
                start: VirtAddr::from_usize(0x20_0000),
                page_size: PageSize::Size2M,
                count: 3,
            }],
            total_pages: 3,
        }
    );
    assert_eq!(
        collect_flushes(&mut f),
        vec![
            Some(VirtAddr::from_usize(0x20_0000)),
            Some(VirtAddr::from_usize(0x40_0000)),
            Some(VirtAddr::from_usize(0x60_0000)),
        ]
    );
}

#[test]
fn test_configurable_threshold_and_range_cap() {
    // 1. Metadata-level threshold = 16.
    let mut small = TlbFlusher::<SmallThresholdMeta>::new();
    assert_eq!(small.threshold(), 16);
    for i in 0..16 {
        small.push(
            VirtAddr::from_usize(0x1000 + i * PAGE_SIZE_4K),
            PageSize::Size4K,
        );
    }
    assert!(matches!(
        small.plan(),
        TlbFlushPlan::Ranges {
            total_pages: 16,
            ..
        }
    ));
    small.push(
        VirtAddr::from_usize(0x1000 + 16 * PAGE_SIZE_4K),
        PageSize::Size4K,
    );
    assert_eq!(small.plan(), TlbFlushPlan::Full);

    // 2. Per-cursor threshold = 64 can track 64 contiguous pages in just 1
    //    range slot!
    let mut pt = PageTable64::<DefaultMeta, MockRvPte, SimpleHandler>::try_new().unwrap();
    let rw = MappingFlags::READ | MappingFlags::WRITE;
    let base = VirtAddr::from_usize(0x0100_0000);
    {
        let mut cursor = pt.cursor_with_flush_threshold(64);
        cursor
            .map_region(
                base,
                |va| PhysAddr::from_usize(0x8200_0000 + (va.as_usize() - base.as_usize())),
                64 * PAGE_SIZE_4K,
                rw,
                false,
            )
            .unwrap();
        assert_eq!(
            cursor.flush_plan(),
            TlbFlushPlan::Ranges {
                ranges: &[TlbFlushRange {
                    start: base,
                    page_size: PageSize::Size4K,
                    count: 64,
                }],
                total_pages: 64,
            }
        );
        // Lowering threshold dynamically below current total_pages degrades to
        // Full.
        cursor.set_flush_threshold(32);
        assert_eq!(cursor.flush_plan(), TlbFlushPlan::Full);
    }

    // 3. threshold = 0: empty stays None, any single push becomes Full.
    let mut zero = TlbFlusher::<DefaultMeta>::with_threshold(0);
    assert_eq!(zero.plan(), TlbFlushPlan::None);
    assert_eq!(collect_flushes(&mut zero), vec![]);
    zero.push(VirtAddr::from_usize(0x1000), PageSize::Size4K);
    assert_eq!(zero.plan(), TlbFlushPlan::Full);
    assert_eq!(collect_flushes(&mut zero), vec![None]);

    // 4. Disjoint fragmented ranges exceeding MAX_TLB_FLUSH_RANGES degrade
    //    cleanly to Full
    // even when threshold is higher.
    let mut frag = TlbFlusher::<DefaultMeta>::with_threshold(MAX_TLB_FLUSH_RANGES * 2);
    for i in 0..MAX_TLB_FLUSH_RANGES {
        // Stride by 2 pages so none are adjacent.
        frag.push(
            VirtAddr::from_usize(0x1000_0000 + i * 2 * PAGE_SIZE_4K),
            PageSize::Size4K,
        );
    }
    assert!(matches!(
        frag.plan(),
        TlbFlushPlan::Ranges {
            ranges,
            total_pages,
        } if ranges.len() == MAX_TLB_FLUSH_RANGES && total_pages == MAX_TLB_FLUSH_RANGES
    ));
    frag.push(
        VirtAddr::from_usize(0x1000_0000 + MAX_TLB_FLUSH_RANGES * 2 * PAGE_SIZE_4K),
        PageSize::Size4K,
    );
    assert_eq!(frag.plan(), TlbFlushPlan::Full);
}

#[test]
fn test_mixed_sizes_and_huge_split_flush_plan() {
    let mut pt = PageTable64::<DefaultMeta, MockRvPte, SimpleHandler>::try_new().unwrap();
    let rw = MappingFlags::READ | MappingFlags::WRITE;
    let ro = MappingFlags::READ;

    // Case A: split 2M huge page starting at aligned 2M base.
    // Base address 0x20_0000 must be deduplicated (flushed once, not twice),
    // and subpages 0x20_1000..0x20_3000 must each be flushed individually.
    let huge_a = VirtAddr::from_usize(0x0020_0000);
    pt.cursor()
        .map(
            huge_a,
            PhysAddr::from_usize(0x8020_0000),
            PageSize::Size2M,
            rw,
        )
        .unwrap();
    {
        let mut cursor = pt.cursor();
        cursor.protect_region(huge_a, 4 * PAGE_SIZE_4K, ro).unwrap();
        let mut emitted = Vec::new();
        cursor.flush_with(|va| emitted.push(va));
        assert_eq!(emitted.len(), 4);
        let set: HashSet<usize> = emitted.into_iter().map(|v| v.unwrap().as_usize()).collect();
        assert_eq!(
            set,
            HashSet::from([0x0020_0000, 0x0020_1000, 0x0020_2000, 0x0020_3000])
        );
    }

    // Case B: split 2M huge page at an interior offset (0x0040_5000).
    // Must flush the old 2M huge page base (0x0040_0000) plus the two modified
    // 4K pages.
    let huge_b = VirtAddr::from_usize(0x0040_0000);
    pt.cursor()
        .map(
            huge_b,
            PhysAddr::from_usize(0x8040_0000),
            PageSize::Size2M,
            rw,
        )
        .unwrap();
    {
        let mut cursor = pt.cursor();
        cursor
            .protect_region(VirtAddr::from_usize(0x0040_5000), 2 * PAGE_SIZE_4K, ro)
            .unwrap();
        let mut emitted = Vec::new();
        cursor.flush_with(|va| emitted.push(va));
        assert_eq!(emitted.len(), 3);
        let set: HashSet<usize> = emitted.into_iter().map(|v| v.unwrap().as_usize()).collect();
        assert_eq!(set, HashSet::from([0x0040_0000, 0x0040_5000, 0x0040_6000]));
    }
}

#[test]
fn test_high_half_canonical_addresses_no_overflow() {
    let mut f = TlbFlusher::<DefaultMeta>::new();
    let va_e = VirtAddr::from_usize(usize::MAX - 2 * PAGE_SIZE_4K + 1); // 0xffff_ffff_ffff_e000
    let va_f = VirtAddr::from_usize(usize::MAX - PAGE_SIZE_4K + 1); // 0xffff_ffff_ffff_f000
    f.push(va_e, PageSize::Size4K);
    f.push(va_f, PageSize::Size4K);
    assert_eq!(
        f.plan(),
        TlbFlushPlan::Ranges {
            ranges: &[TlbFlushRange {
                start: va_e,
                page_size: PageSize::Size4K,
                count: 2,
            }],
            total_pages: 2,
        }
    );
    assert_eq!(collect_flushes(&mut f), vec![Some(va_e), Some(va_f)]);
}

#[cfg(feature = "copy-from")]
#[test]
fn test_copy_from_marks_full() {
    let rw = MappingFlags::READ | MappingFlags::WRITE;
    let mut src = PageTable64::<DefaultMeta, MockRvPte, SimpleHandler>::try_new().unwrap();
    let mut dst = PageTable64::<DefaultMeta, MockRvPte, SimpleHandler>::try_new().unwrap();
    src.cursor()
        .map(
            VirtAddr::from_usize(0x4000_0000),
            PhysAddr::from_usize(0x8000_0000),
            PageSize::Size4K,
            rw,
        )
        .unwrap();

    let mut cursor = dst.cursor();
    cursor.copy_from(
        &src,
        VirtAddr::from_usize(0x4000_0000),
        PageSize::Size1G as usize,
    );
    assert_eq!(cursor.flush_plan(), TlbFlushPlan::Full);
    let mut emitted = Vec::new();
    cursor.flush_with(|va| emitted.push(va));
    assert_eq!(emitted, vec![None]);
    assert_eq!(cursor.flush_plan(), TlbFlushPlan::None);
}
