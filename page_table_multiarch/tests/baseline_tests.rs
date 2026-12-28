use std::{
    alloc::{self, Layout},
    cell::RefCell,
    collections::{HashMap, HashSet},
    marker::PhantomData,
};

use memory_addr::{MemoryAddr, PhysAddr, VirtAddr};
use page_table_entry::{GenericPTE, MappingFlags};
use page_table_multiarch::{
    PageSize, PageTable64, PagingError, PagingHandler, PagingMetaData, PagingResult,
};

const PAGE_SIZE: usize = 4096;

const fn pages_layout(num: usize, align: usize) -> Layout {
    unsafe { Layout::from_size_align_unchecked(PAGE_SIZE * num, align) }
}

const PAGE_LAYOUT: Layout = pages_layout(1, PAGE_SIZE);

#[derive(Default)]
struct FrameStats {
    live: HashSet<usize>,
    aligns: HashMap<usize, usize>,
    total_allocs: usize,
    total_deallocs: usize,
    peak_live: usize,
    /// When `Some(0)`, the next allocation fails with `None`.
    fail_after: Option<usize>,
}

impl FrameStats {
    fn reset(&mut self) {
        self.live.clear();
        self.aligns.clear();
        self.total_allocs = 0;
        self.total_deallocs = 0;
        self.peak_live = 0;
        self.fail_after = None;
    }

    fn check_quota(&mut self) -> bool {
        if let Some(rem) = self.fail_after {
            if rem == 0 {
                return false;
            }
            self.fail_after = Some(rem - 1);
        }
        true
    }
}

thread_local! {
    static STATS: RefCell<FrameStats> = RefCell::new(FrameStats::default());
}

fn reset_stats() {
    STATS.with_borrow_mut(FrameStats::reset);
}

fn set_fail_after(n: Option<usize>) {
    STATS.with_borrow_mut(|s| s.fail_after = n);
}

fn live_frames() -> usize {
    STATS.with_borrow(|s| s.live.len())
}

fn total_allocs() -> usize {
    STATS.with_borrow(|s| s.total_allocs)
}

fn total_deallocs() -> usize {
    STATS.with_borrow(|s| s.total_deallocs)
}

struct StatPagingHandler<M: PagingMetaData>(PhantomData<M>);

impl<M: PagingMetaData> PagingHandler for StatPagingHandler<M> {
    fn alloc_frame() -> Option<PhysAddr> {
        let allowed = STATS.with_borrow_mut(FrameStats::check_quota);
        if !allowed {
            return None;
        }
        let ptr = unsafe { alloc::alloc(PAGE_LAYOUT) } as usize;
        assert!(ptr != 0 && ptr <= M::PA_MAX_ADDR);
        STATS.with_borrow_mut(|s| {
            assert!(s.live.insert(ptr), "duplicate frame allocation");
            s.total_allocs += 1;
            if s.live.len() > s.peak_live {
                s.peak_live = s.live.len();
            }
        });
        Some(PhysAddr::from_usize(ptr))
    }

    fn alloc_frames(num: usize, align: usize) -> Option<PhysAddr> {
        let allowed = STATS.with_borrow_mut(FrameStats::check_quota);
        if !allowed {
            return None;
        }
        let layout = pages_layout(num, align);
        let ptr = unsafe { alloc::alloc(layout) } as usize;
        assert!(ptr != 0 && ptr <= M::PA_MAX_ADDR);
        STATS.with_borrow_mut(|s| {
            for i in 0..num {
                assert!(s.live.insert(ptr + i * PAGE_SIZE));
            }
            s.aligns.insert(ptr, align);
            s.total_allocs += num;
            if s.live.len() > s.peak_live {
                s.peak_live = s.live.len();
            }
        });
        Some(PhysAddr::from_usize(ptr))
    }

    fn dealloc_frame(paddr: PhysAddr) {
        let ptr = paddr.as_usize();
        STATS.with_borrow_mut(|s| {
            assert!(s.live.remove(&ptr), "dealloc unknown or double-freed frame");
            s.total_deallocs += 1;
        });
        unsafe { alloc::dealloc(ptr as *mut u8, PAGE_LAYOUT) };
    }

    fn dealloc_frames(paddr: PhysAddr, num: usize) {
        let ptr = paddr.as_usize();
        let align = STATS.with_borrow_mut(|s| {
            for i in 0..num {
                let addr = ptr + i * PAGE_SIZE;
                assert!(s.live.remove(&addr), "dealloc unknown frame");
            }
            s.total_deallocs += num;
            s.aligns.remove(&ptr).expect("missing alignment record")
        });
        let layout = pages_layout(num, align);
        unsafe { alloc::dealloc(ptr as *mut u8, layout) };
    }

    fn phys_to_virt(paddr: PhysAddr) -> VirtAddr {
        assert!(paddr.as_usize() != 0);
        VirtAddr::from_usize(paddr.as_usize())
    }
}

/// 3-level Sv39-style metadata (safe to instantiate on x86_64 Linux host).
struct MockSv39Meta;
impl PagingMetaData for MockSv39Meta {
    const LEVELS: usize = 3;
    const PA_MAX_BITS: usize = 56;
    const VA_MAX_BITS: usize = 39;
    type VirtAddr = VirtAddr;

    fn flush_tlb(_vaddr: Option<Self::VirtAddr>) {}
}

/// 4-level Sv48/x86_64-style metadata (safe to instantiate on x86_64 Linux
/// host).
struct Mock4LevelMeta;
impl PagingMetaData for Mock4LevelMeta {
    const LEVELS: usize = 4;
    const PA_MAX_BITS: usize = 52;
    const VA_MAX_BITS: usize = 48;
    type VirtAddr = VirtAddr;

    fn flush_tlb(_vaddr: Option<Self::VirtAddr>) {}
}

/// RISC-V style PTE: non-leaf table entries have V=1 and R=W=X=0;
/// leaf entries (4K or huge) have R|X != 0.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(transparent)]
struct MockRvPte(u64);

impl MockRvPte {
    const V: u64 = 1 << 0;
    const R: u64 = 1 << 1;
    const W: u64 = 1 << 2;
    const X: u64 = 1 << 3;
    const U: u64 = 1 << 4;
    const PHYS_MASK: u64 = 0x00ff_ffff_ffff_f000;

    fn encode_flags(flags: MappingFlags) -> u64 {
        if flags.is_empty() {
            return 0;
        }
        let mut bits = Self::V;
        if flags.contains(MappingFlags::READ) {
            bits |= Self::R;
        }
        if flags.contains(MappingFlags::WRITE) {
            bits |= Self::W;
        }
        if flags.contains(MappingFlags::EXECUTE) {
            bits |= Self::X;
        }
        if flags.contains(MappingFlags::USER) {
            bits |= Self::U;
        }
        bits
    }
}

impl GenericPTE for MockRvPte {
    fn new_page(paddr: PhysAddr, flags: MappingFlags, _is_huge: bool) -> Self {
        Self((paddr.as_usize() as u64 & Self::PHYS_MASK) | Self::encode_flags(flags))
    }

    fn new_table(paddr: PhysAddr) -> Self {
        Self((paddr.as_usize() as u64 & Self::PHYS_MASK) | Self::V)
    }

    fn paddr(&self) -> PhysAddr {
        PhysAddr::from_usize((self.0 & Self::PHYS_MASK) as usize)
    }

    fn flags(&self) -> MappingFlags {
        if self.0 & Self::V == 0 {
            return MappingFlags::empty();
        }
        let mut f = MappingFlags::empty();
        if self.0 & Self::R != 0 {
            f |= MappingFlags::READ;
        }
        if self.0 & Self::W != 0 {
            f |= MappingFlags::WRITE;
        }
        if self.0 & Self::X != 0 {
            f |= MappingFlags::EXECUTE;
        }
        if self.0 & Self::U != 0 {
            f |= MappingFlags::USER;
        }
        f
    }

    fn set_paddr(&mut self, paddr: PhysAddr) {
        self.0 = (self.0 & !Self::PHYS_MASK) | (paddr.as_usize() as u64 & Self::PHYS_MASK);
    }

    fn set_flags(&mut self, flags: MappingFlags, _is_huge: bool) {
        self.0 = (self.0 & Self::PHYS_MASK) | Self::encode_flags(flags);
    }

    fn bits(self) -> usize {
        self.0 as usize
    }

    fn is_unused(&self) -> bool {
        self.0 == 0
    }

    fn is_present(&self) -> bool {
        self.0 & Self::V != 0
    }

    fn is_huge(&self) -> bool {
        self.0 & (Self::R | Self::X) != 0
    }

    fn clear(&mut self) {
        self.0 = 0;
    }
}

/// AArch64-style PTE where `is_huge()` checks `!NON_BLOCK`, matching `A64PTE`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(transparent)]
struct MockA64Pte(u64);

impl MockA64Pte {
    const VALID: u64 = 1 << 0;
    const NON_BLOCK: u64 = 1 << 1;
    const WRITE: u64 = 1 << 2;
    const EXEC: u64 = 1 << 3;
    const USER: u64 = 1 << 4;
    const PHYS_MASK: u64 = 0x0000_ffff_ffff_f000;

    fn encode_flags(flags: MappingFlags, is_huge: bool) -> u64 {
        if flags.is_empty() {
            return 0;
        }
        let mut bits = Self::VALID;
        if !is_huge {
            bits |= Self::NON_BLOCK;
        }
        if flags.contains(MappingFlags::WRITE) {
            bits |= Self::WRITE;
        }
        if flags.contains(MappingFlags::EXECUTE) {
            bits |= Self::EXEC;
        }
        if flags.contains(MappingFlags::USER) {
            bits |= Self::USER;
        }
        bits
    }
}

impl GenericPTE for MockA64Pte {
    fn new_page(paddr: PhysAddr, flags: MappingFlags, is_huge: bool) -> Self {
        Self((paddr.as_usize() as u64 & Self::PHYS_MASK) | Self::encode_flags(flags, is_huge))
    }

    fn new_table(paddr: PhysAddr) -> Self {
        Self((paddr.as_usize() as u64 & Self::PHYS_MASK) | Self::VALID | Self::NON_BLOCK)
    }

    fn paddr(&self) -> PhysAddr {
        PhysAddr::from_usize((self.0 & Self::PHYS_MASK) as usize)
    }

    fn flags(&self) -> MappingFlags {
        if self.0 & Self::VALID == 0 {
            return MappingFlags::empty();
        }
        let mut f = MappingFlags::READ;
        if self.0 & Self::WRITE != 0 {
            f |= MappingFlags::WRITE;
        }
        if self.0 & Self::EXEC != 0 {
            f |= MappingFlags::EXECUTE;
        }
        if self.0 & Self::USER != 0 {
            f |= MappingFlags::USER;
        }
        f
    }

    fn set_paddr(&mut self, paddr: PhysAddr) {
        self.0 = (self.0 & !Self::PHYS_MASK) | (paddr.as_usize() as u64 & Self::PHYS_MASK);
    }

    fn set_flags(&mut self, flags: MappingFlags, is_huge: bool) {
        self.0 = (self.0 & Self::PHYS_MASK) | Self::encode_flags(flags, is_huge);
    }

    fn bits(self) -> usize {
        self.0 as usize
    }

    fn is_unused(&self) -> bool {
        self.0 == 0
    }

    fn is_present(&self) -> bool {
        self.0 & Self::VALID != 0
    }

    fn is_huge(&self) -> bool {
        self.0 & Self::NON_BLOCK == 0
    }

    fn clear(&mut self) {
        self.0 = 0;
    }
}

fn run_basic_lifecycle<M: PagingMetaData<VirtAddr = VirtAddr>, PTE: GenericPTE>() -> PagingResult {
    reset_stats();
    let mut pt = PageTable64::<M, PTE, StatPagingHandler<M>>::try_new()?;
    assert_eq!(live_frames(), 1);
    assert!(pt.root_paddr().is_aligned_4k());

    let va = VirtAddr::from_usize(0x0012_3000);
    let pa = PhysAddr::from_usize(0x8020_1000);
    let rw = MappingFlags::READ | MappingFlags::WRITE;
    let ro = MappingFlags::READ;
    let rx = MappingFlags::READ | MappingFlags::EXECUTE;

    assert_eq!(pt.query(va), Err(PagingError::NotMapped));

    {
        let mut cursor = pt.cursor();
        cursor.map(va, pa, PageSize::Size4K, rw)?;
        // Querying with an in-page offset must return the corresponding
        // physical offset.
        assert_eq!(
            cursor.query(VirtAddr::from_usize(va.as_usize() + 0x345)),
            Ok((
                PhysAddr::from_usize(pa.as_usize() + 0x345),
                rw,
                PageSize::Size4K
            ))
        );

        assert_eq!(cursor.protect(va, ro), Ok(PageSize::Size4K));
        assert_eq!(cursor.query(va), Ok((pa, ro, PageSize::Size4K)));

        let pa2 = PhysAddr::from_usize(0x8040_5000);
        assert_eq!(cursor.remap(va, pa2, rx), Ok(PageSize::Size4K));
        assert_eq!(cursor.query(va), Ok((pa2, rx, PageSize::Size4K)));

        assert_eq!(cursor.unmap(va), Ok((pa2, rx, PageSize::Size4K)));
        assert_eq!(cursor.query(va), Err(PagingError::NotMapped));
    }

    drop(pt);
    assert_eq!(live_frames(), 0);
    Ok(())
}

fn run_error_paths<M: PagingMetaData<VirtAddr = VirtAddr>, PTE: GenericPTE>() -> PagingResult {
    reset_stats();
    // try_new() returns NoMemory when allocation fails immediately.
    set_fail_after(Some(0));
    assert!(matches!(
        PageTable64::<M, PTE, StatPagingHandler<M>>::try_new(),
        Err(PagingError::NoMemory)
    ));
    assert_eq!(live_frames(), 0);

    set_fail_after(None);
    let mut pt = PageTable64::<M, PTE, StatPagingHandler<M>>::try_new()?;
    let rw = MappingFlags::READ | MappingFlags::WRITE;

    {
        let mut cursor = pt.cursor();
        let va4k = VirtAddr::from_usize(0x0040_1000);
        let pa4k = PhysAddr::from_usize(0x9000_1000);
        cursor.map(va4k, pa4k, PageSize::Size4K, rw)?;

        // AlreadyMapped
        assert_eq!(
            cursor.map(va4k, pa4k, PageSize::Size4K, rw),
            Err(PagingError::AlreadyMapped)
        );

        // NotMapped on unmapped VA
        let unmapped = VirtAddr::from_usize(0x0080_0000);
        assert_eq!(cursor.query(unmapped), Err(PagingError::NotMapped));
        assert_eq!(cursor.protect(unmapped, rw), Err(PagingError::NotMapped));
        assert_eq!(cursor.unmap(unmapped), Err(PagingError::NotMapped));
        assert_eq!(
            cursor.remap(unmapped, pa4k, rw),
            Err(PagingError::NotMapped)
        );

        // MappedToHugePage when mapping a 4K page inside an existing 2M huge
        // page
        let huge_va = VirtAddr::from_usize(0x0060_0000);
        let huge_pa = PhysAddr::from_usize(0x9060_0000);
        cursor.map(huge_va, huge_pa, PageSize::Size2M, rw)?;
        assert_eq!(
            cursor.map(
                VirtAddr::from_usize(huge_va.as_usize() + 0x2000),
                pa4k,
                PageSize::Size4K,
                rw
            ),
            Err(PagingError::MappedToHugePage)
        );

        // NotAligned on map_region
        assert_eq!(
            cursor.map_region(
                VirtAddr::from_usize(0x0100_0001),
                |va| PhysAddr::from_usize(va.as_usize()),
                PAGE_SIZE,
                rw,
                false
            ),
            Err(PagingError::NotAligned)
        );
        assert_eq!(
            cursor.map_region(
                VirtAddr::from_usize(0x0100_0000),
                |va| PhysAddr::from_usize(va.as_usize()),
                PAGE_SIZE + 16,
                rw,
                false
            ),
            Err(PagingError::NotAligned)
        );

        // NoMemory during intermediate table creation
        set_fail_after(Some(0));
        assert_eq!(
            cursor.map(
                VirtAddr::from_usize(0x4000_0000),
                PhysAddr::from_usize(0x4000_0000),
                PageSize::Size4K,
                rw
            ),
            Err(PagingError::NoMemory)
        );
        set_fail_after(None);
    }

    drop(pt);
    assert_eq!(live_frames(), 0);
    Ok(())
}

fn run_huge_pages_and_regions<M: PagingMetaData<VirtAddr = VirtAddr>, PTE: GenericPTE>()
-> PagingResult {
    reset_stats();
    let mut pt = PageTable64::<M, PTE, StatPagingHandler<M>>::try_new()?;
    let rw = MappingFlags::READ | MappingFlags::WRITE;
    let ro = MappingFlags::READ;

    // 1) Explicit 1G and 2M huge page lifecycle
    {
        let mut cursor = pt.cursor();
        let va1g = VirtAddr::from_usize(0x4000_0000);
        let pa1g = PhysAddr::from_usize(0x8000_0000);
        cursor.map(va1g, pa1g, PageSize::Size1G, rw)?;
        assert_eq!(
            cursor.query(VirtAddr::from_usize(va1g.as_usize() + 0x1234_5678)),
            Ok((
                PhysAddr::from_usize(pa1g.as_usize() + 0x1234_5678),
                rw,
                PageSize::Size1G
            ))
        );
        assert_eq!(cursor.protect(va1g, ro), Ok(PageSize::Size1G));
        assert_eq!(cursor.query(va1g), Ok((pa1g, ro, PageSize::Size1G)));
        assert_eq!(cursor.unmap(va1g), Ok((pa1g, ro, PageSize::Size1G)));
    }

    // 2) Mixed region: 4K head + 2M middle + 4K tail with allow_huge = true
    let start = 0x001f_f000usize; // 4K before 2M boundary (0x0020_0000)
    let len = PAGE_SIZE + PageSize::Size2M as usize + PAGE_SIZE;
    {
        let mut cursor = pt.cursor();
        cursor.map_region(
            VirtAddr::from_usize(start),
            |va| PhysAddr::from_usize(va.as_usize() + 0x8000_0000),
            len,
            rw,
            true,
        )?;

        // Head 4K page
        assert_eq!(
            cursor.query(VirtAddr::from_usize(start))?.2,
            PageSize::Size4K
        );
        // Middle 2M huge page
        assert_eq!(
            cursor.query(VirtAddr::from_usize(0x0020_0000))?.2,
            PageSize::Size2M
        );
        assert_eq!(
            cursor.query(VirtAddr::from_usize(0x003f_f000))?.2,
            PageSize::Size2M
        );
        // Tail 4K page
        assert_eq!(
            cursor.query(VirtAddr::from_usize(0x0040_0000))?.2,
            PageSize::Size4K
        );

        // Full-range protect_region & unmap_region succeed when aligned to
        // mapped page boundaries.
        cursor.protect_region(VirtAddr::from_usize(start), len, ro)?;
        assert_eq!(cursor.query(VirtAddr::from_usize(0x0020_0000))?.1, ro);
        cursor.unmap_region(VirtAddr::from_usize(start), len)?;
        assert_eq!(
            cursor.query(VirtAddr::from_usize(0x0020_0000)),
            Err(PagingError::NotMapped)
        );
    }

    drop(pt);
    assert_eq!(live_frames(), 0);
    Ok(())
}

#[test]
fn test_basic_lifecycle_3level_rv() -> PagingResult {
    run_basic_lifecycle::<MockSv39Meta, MockRvPte>()
}

#[test]
fn test_basic_lifecycle_4level_rv() -> PagingResult {
    run_basic_lifecycle::<Mock4LevelMeta, MockRvPte>()
}

#[test]
#[cfg(target_arch = "x86_64")]
fn test_basic_lifecycle_4level_x86() -> PagingResult {
    run_basic_lifecycle::<Mock4LevelMeta, page_table_entry::x86_64::X64PTE>()
}

#[test]
fn test_error_paths_3level_rv() -> PagingResult {
    run_error_paths::<MockSv39Meta, MockRvPte>()
}

#[test]
fn test_error_paths_4level_rv() -> PagingResult {
    run_error_paths::<Mock4LevelMeta, MockRvPte>()
}

#[test]
#[cfg(target_arch = "x86_64")]
fn test_error_paths_4level_x86() -> PagingResult {
    run_error_paths::<Mock4LevelMeta, page_table_entry::x86_64::X64PTE>()
}

#[test]
fn test_huge_pages_and_regions_3level_rv() -> PagingResult {
    run_huge_pages_and_regions::<MockSv39Meta, MockRvPte>()
}

#[test]
fn test_huge_pages_and_regions_4level_rv() -> PagingResult {
    run_huge_pages_and_regions::<Mock4LevelMeta, MockRvPte>()
}

#[test]
fn test_walk_visits_entries_and_respects_limit() -> PagingResult {
    reset_stats();
    let mut pt =
        PageTable64::<MockSv39Meta, MockRvPte, StatPagingHandler<MockSv39Meta>>::try_new()?;
    let rw = MappingFlags::READ | MappingFlags::WRITE;
    {
        let mut cursor = pt.cursor();
        for i in 0..5 {
            let va = VirtAddr::from_usize(0x0010_0000 + i * PAGE_SIZE);
            cursor.map(
                va,
                PhysAddr::from_usize(0x8010_0000 + i * PAGE_SIZE),
                PageSize::Size4K,
                rw,
            )?;
        }
    }

    let visited_all = RefCell::new(Vec::new());
    let pre = |level: usize, _idx: usize, va: VirtAddr, entry: &MockRvPte| {
        if level == 2 || entry.is_huge() {
            visited_all.borrow_mut().push(va.as_usize());
        }
    };
    pt.walk(512, Some(&pre), None);
    assert_eq!(visited_all.borrow().len(), 5);

    let visited_limited = RefCell::new(Vec::new());
    let pre_lim = |level: usize, _idx: usize, va: VirtAddr, entry: &MockRvPte| {
        if level == 2 || entry.is_huge() {
            visited_limited.borrow_mut().push(va.as_usize());
        }
    };
    pt.walk(2, Some(&pre_lim), None);
    assert_eq!(visited_limited.borrow().len(), 2);

    drop(pt);
    assert_eq!(live_frames(), 0);
    Ok(())
}

#[cfg(feature = "copy-from")]
fn run_copy_from_safety<M: PagingMetaData<VirtAddr = VirtAddr>, PTE: GenericPTE>() -> PagingResult {
    reset_stats();
    let mut kernel_pt = PageTable64::<M, PTE, StatPagingHandler<M>>::try_new()?;
    let rw = MappingFlags::READ | MappingFlags::WRITE;

    // Map kernel entry in a high top-level slot (slot 256 in 3-level or
    // 4-level).
    let top_shift = 12 + (M::LEVELS - 1) * 9;
    let kernel_slot_base = 256usize << top_shift;
    let kernel_va = VirtAddr::from_usize(kernel_slot_base + 0x1000);
    let kernel_pa = PhysAddr::from_usize(0x8000_1000);
    kernel_pt
        .cursor()
        .map(kernel_va, kernel_pa, PageSize::Size4K, rw)?;
    let kernel_frames = live_frames();

    {
        let mut user_pt = PageTable64::<M, PTE, StatPagingHandler<M>>::try_new()?;
        // First map an owned subtree in the same slot to verify copy_from frees
        // old owned subtree.
        user_pt.cursor().map(
            kernel_va,
            PhysAddr::from_usize(0x9000_1000),
            PageSize::Size4K,
            rw,
        )?;
        // Also map an owned user page in slot 0.
        user_pt.cursor().map(
            VirtAddr::from_usize(0x0000_2000),
            PhysAddr::from_usize(0x8100_2000),
            PageSize::Size4K,
            rw,
        )?;
        // Shallow-copy kernel slot into user_pt.
        user_pt.cursor().copy_from(
            &kernel_pt,
            VirtAddr::from_usize(kernel_slot_base),
            1usize << top_shift,
        );

        assert_eq!(
            user_pt.query(kernel_va),
            Ok((kernel_pa, rw, PageSize::Size4K))
        );
        // Dropping user_pt must NOT free kernel_pt's borrowed subtree.
    }

    assert_eq!(live_frames(), kernel_frames);
    assert_eq!(
        kernel_pt.query(kernel_va),
        Ok((kernel_pa, rw, PageSize::Size4K))
    );

    drop(kernel_pt);
    assert_eq!(live_frames(), 0);
    Ok(())
}

#[test]
#[cfg(feature = "copy-from")]
fn test_copy_from_borrowed_entries_3level() -> PagingResult {
    run_copy_from_safety::<MockSv39Meta, MockRvPte>()
}

#[test]
#[cfg(feature = "copy-from")]
fn test_copy_from_borrowed_entries_4level() -> PagingResult {
    run_copy_from_safety::<Mock4LevelMeta, MockRvPte>()
}

// ============================================================================
// Baseline Defect Exposure Tests (documenting current limitations before Phase
// 3)
// ============================================================================

#[test]
fn test_fixed_unmap_huge_subrange_splits() -> PagingResult {
    reset_stats();
    let mut pt =
        PageTable64::<MockSv39Meta, MockRvPte, StatPagingHandler<MockSv39Meta>>::try_new()?;
    let rw = MappingFlags::READ | MappingFlags::WRITE;
    let base = VirtAddr::from_usize(0x0020_0000);
    {
        let mut cursor = pt.cursor();
        cursor.map_region(
            base,
            |va| PhysAddr::from_usize(va.as_usize() + 0x8000_0000),
            PageSize::Size2M as usize,
            rw,
            true,
        )?;
        cursor.unmap_region(base, PAGE_SIZE)?;
    }
    assert_eq!(pt.query(base), Err(PagingError::NotMapped));
    assert_eq!(
        pt.query(VirtAddr::from_usize(base.as_usize() + PAGE_SIZE)),
        Ok((PhysAddr::from_usize(0x8020_1000), rw, PageSize::Size4K))
    );
    drop(pt);
    assert_eq!(live_frames(), 0);
    Ok(())
}

#[test]
fn test_fixed_protect_huge_subrange_splits() -> PagingResult {
    reset_stats();
    let mut pt =
        PageTable64::<MockSv39Meta, MockRvPte, StatPagingHandler<MockSv39Meta>>::try_new()?;
    let rw = MappingFlags::READ | MappingFlags::WRITE;
    let ro = MappingFlags::READ;
    let base = VirtAddr::from_usize(0x0020_0000);
    let target = VirtAddr::from_usize(base.as_usize() + PAGE_SIZE);
    {
        let mut cursor = pt.cursor();
        cursor.map_region(
            base,
            |va| PhysAddr::from_usize(va.as_usize() + 0x8000_0000),
            PageSize::Size2M as usize,
            rw,
            true,
        )?;
        cursor.protect_region(target, PAGE_SIZE, ro)?;
    }
    assert_eq!(
        pt.query(base),
        Ok((PhysAddr::from_usize(0x8020_0000), rw, PageSize::Size4K))
    );
    assert_eq!(
        pt.query(target),
        Ok((PhysAddr::from_usize(0x8020_1000), ro, PageSize::Size4K))
    );
    drop(pt);
    assert_eq!(live_frames(), 0);
    Ok(())
}

#[test]
fn test_fixed_aarch64_protect_unmapped_ignored() -> PagingResult {
    reset_stats();
    let mut pt =
        PageTable64::<Mock4LevelMeta, MockA64Pte, StatPagingHandler<Mock4LevelMeta>>::try_new()?;
    let rw = MappingFlags::READ | MappingFlags::WRITE;
    pt.cursor().map(
        VirtAddr::from_usize(0x0000_1000),
        PhysAddr::from_usize(0x8000_1000),
        PageSize::Size4K,
        rw,
    )?;
    // On AArch64-style PTEs, zero p3 entries must not be misidentified as 1G
    // huge pages.
    pt.cursor().protect_region(
        VirtAddr::from_usize(0x4000_0000),
        PAGE_SIZE,
        MappingFlags::READ,
    )?;
    assert_eq!(
        pt.query(VirtAddr::from_usize(0x4000_0000)),
        Err(PagingError::NotMapped)
    );
    drop(pt);
    assert_eq!(live_frames(), 0);
    Ok(())
}

#[test]
fn test_baseline_defect_empty_intermediate_tables_leaked_until_drop() -> PagingResult {
    reset_stats();
    let mut pt =
        PageTable64::<Mock4LevelMeta, MockRvPte, StatPagingHandler<Mock4LevelMeta>>::try_new()?;
    let rw = MappingFlags::READ | MappingFlags::WRITE;
    let rounds = 64usize;

    // Map and immediately unmap 64 pages in distinct 2M-aligned slots.
    for i in 0..rounds {
        let va = VirtAddr::from_usize((i + 1) * (PageSize::Size2M as usize));
        let pa = PhysAddr::from_usize(0x8000_0000 + i * PAGE_SIZE);
        let mut cursor = pt.cursor();
        cursor.map(va, pa, PageSize::Size4K, rw)?;
        cursor.unmap(va)?;
    }

    // All mappings are gone, yet intermediate page tables were never reclaimed:
    // 1 root (p4) + 1 p3 + 1 p2 + 64 p1 tables = 67 live frames, 0 deallocs!
    assert_eq!(total_deallocs(), 0);
    assert_eq!(live_frames(), 1 + 1 + 1 + rounds);
    assert_eq!(total_allocs(), 1 + 1 + 1 + rounds);

    // Only dropping the entire PageTable64 finally reclaims those frames.
    drop(pt);
    assert_eq!(live_frames(), 0);
    Ok(())
}
