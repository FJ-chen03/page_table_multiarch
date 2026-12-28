use std::{
    alloc::{self, Layout},
    cell::RefCell,
    collections::HashSet,
    marker::PhantomData,
};

use memory_addr::{PhysAddr, VirtAddr};
use page_table_entry::{GenericPTE, MappingFlags};
use page_table_multiarch::{
    PageSize, PageTable64, PagingError, PagingHandler, PagingMetaData, PagingResult,
};

const PAGE_4K: usize = PageSize::Size4K as usize;
const PAGE_2M: usize = PageSize::Size2M as usize;
#[cfg(feature = "copy-from")]
const PAGE_1G: usize = PageSize::Size1G as usize;

const PAGE_LAYOUT: Layout = unsafe { Layout::from_size_align_unchecked(PAGE_4K, PAGE_4K) };

#[derive(Default)]
struct State {
    live: HashSet<usize>,
    fail_after: Option<usize>,
}

thread_local! {
    static STATE: RefCell<State> = RefCell::new(State::default());
}

fn reset() {
    STATE.with_borrow_mut(|s| {
        s.live.clear();
        s.fail_after = None;
    });
}

fn set_fail_after(n: Option<usize>) {
    STATE.with_borrow_mut(|s| s.fail_after = n);
}

fn live_frames() -> usize {
    STATE.with_borrow(|s| s.live.len())
}

struct Handler<M: PagingMetaData>(PhantomData<M>);

impl<M: PagingMetaData> PagingHandler for Handler<M> {
    fn alloc_frame() -> Option<PhysAddr> {
        let ok = STATE.with_borrow_mut(|s| {
            if let Some(rem) = s.fail_after {
                if rem == 0 {
                    return false;
                }
                s.fail_after = Some(rem - 1);
            }
            true
        });
        if !ok {
            return None;
        }
        let ptr = unsafe { alloc::alloc(PAGE_LAYOUT) } as usize;
        assert!(ptr != 0 && ptr <= M::PA_MAX_ADDR);
        STATE.with_borrow_mut(|s| assert!(s.live.insert(ptr)));
        Some(PhysAddr::from_usize(ptr))
    }

    fn alloc_frames(num: usize, align: usize) -> Option<PhysAddr> {
        assert_eq!(num, 1);
        assert_eq!(align, PAGE_4K);
        Self::alloc_frame()
    }

    fn dealloc_frame(paddr: PhysAddr) {
        let ptr = paddr.as_usize();
        STATE.with_borrow_mut(|s| assert!(s.live.remove(&ptr), "double/invalid free"));
        unsafe { alloc::dealloc(ptr as *mut u8, PAGE_LAYOUT) };
    }

    fn dealloc_frames(paddr: PhysAddr, num: usize) {
        assert_eq!(num, 1);
        Self::dealloc_frame(paddr);
    }

    fn phys_to_virt(paddr: PhysAddr) -> VirtAddr {
        VirtAddr::from_usize(paddr.as_usize())
    }
}

struct Sv39Meta;
impl PagingMetaData for Sv39Meta {
    const LEVELS: usize = 3;
    const PA_MAX_BITS: usize = 56;
    const VA_MAX_BITS: usize = 39;
    type VirtAddr = VirtAddr;
    fn flush_tlb(_: Option<Self::VirtAddr>) {}
}

struct Level4Meta;
impl PagingMetaData for Level4Meta {
    const LEVELS: usize = 4;
    const PA_MAX_BITS: usize = 52;
    const VA_MAX_BITS: usize = 48;
    type VirtAddr = VirtAddr;
    fn flush_tlb(_: Option<Self::VirtAddr>) {}
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(transparent)]
struct A64StylePte(u64);

impl A64StylePte {
    const VALID: u64 = 1 << 0;
    const NON_BLOCK: u64 = 1 << 1;
    const WRITE: u64 = 1 << 2;
    const EXEC: u64 = 1 << 3;
    const PHYS_MASK: u64 = 0x0000_ffff_ffff_f000;

    fn encode(flags: MappingFlags, is_huge: bool) -> u64 {
        if flags.is_empty() {
            return 0;
        }
        let mut b = Self::VALID;
        if !is_huge {
            b |= Self::NON_BLOCK;
        }
        if flags.contains(MappingFlags::WRITE) {
            b |= Self::WRITE;
        }
        if flags.contains(MappingFlags::EXECUTE) {
            b |= Self::EXEC;
        }
        b
    }
}

impl GenericPTE for A64StylePte {
    fn new_page(paddr: PhysAddr, flags: MappingFlags, is_huge: bool) -> Self {
        Self((paddr.as_usize() as u64 & Self::PHYS_MASK) | Self::encode(flags, is_huge))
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
        f
    }
    fn set_paddr(&mut self, paddr: PhysAddr) {
        self.0 = (self.0 & !Self::PHYS_MASK) | (paddr.as_usize() as u64 & Self::PHYS_MASK);
    }
    fn set_flags(&mut self, flags: MappingFlags, is_huge: bool) {
        self.0 = (self.0 & Self::PHYS_MASK) | Self::encode(flags, is_huge);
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

fn check_2m_unmap_positions<M: PagingMetaData<VirtAddr = VirtAddr>, PTE: GenericPTE>()
-> PagingResult {
    reset();
    let rw = MappingFlags::READ | MappingFlags::WRITE;
    let va_base = 0x0040_0000usize;
    let pa_base = 0x8040_0000usize;

    // Test unmapping head (slot 0), middle (slots 10..13), and tail (slot 511).
    let ranges: [(usize, usize); 3] = [(0, 1), (10, 3), (511, 1)];
    for (start_slot, count) in ranges {
        let mut pt = PageTable64::<M, PTE, Handler<M>>::try_new()?;
        {
            let mut cursor = pt.cursor();
            cursor.map(
                VirtAddr::from_usize(va_base),
                PhysAddr::from_usize(pa_base),
                PageSize::Size2M,
                rw,
            )?;
            let before = live_frames();
            cursor.unmap_region(
                VirtAddr::from_usize(va_base + start_slot * PAGE_4K),
                count * PAGE_4K,
            )?;
            // Exactly one L1 table frame allocated for the 2M -> 4K split.
            assert_eq!(live_frames(), before + 1);
        }

        for i in 0..512 {
            let va = VirtAddr::from_usize(va_base + i * PAGE_4K);
            if i >= start_slot && i < start_slot + count {
                assert_eq!(pt.query(va), Err(PagingError::NotMapped));
            } else {
                assert_eq!(
                    pt.query(va),
                    Ok((
                        PhysAddr::from_usize(pa_base + i * PAGE_4K),
                        rw,
                        PageSize::Size4K
                    ))
                );
            }
        }
        drop(pt);
        assert_eq!(live_frames(), 0);
    }
    Ok(())
}

fn check_2m_protect_cross_boundary_and_noop<
    M: PagingMetaData<VirtAddr = VirtAddr>,
    PTE: GenericPTE,
>() -> PagingResult {
    reset();
    let rw = MappingFlags::READ | MappingFlags::WRITE;
    let ro = MappingFlags::READ;
    let mut pt = PageTable64::<M, PTE, Handler<M>>::try_new()?;
    let base = 0x0020_0000usize;
    let pa_off = 0x8000_0000usize;

    {
        let mut cursor = pt.cursor();
        // Map two consecutive 2M huge pages: [0x20_0000, 0x60_0000).
        cursor.map_region(
            VirtAddr::from_usize(base),
            |va| PhysAddr::from_usize(va.as_usize() + pa_off),
            2 * PAGE_2M,
            rw,
            true,
        )?;
        let frames_before = live_frames();

        // Protecting a subrange with the exact same flags must NOT split or
        // allocate frames.
        cursor.protect_region(VirtAddr::from_usize(base + 0x1000), 4 * PAGE_4K, rw)?;
        assert_eq!(live_frames(), frames_before);
        assert_eq!(
            cursor.query(VirtAddr::from_usize(base))?.2,
            PageSize::Size2M
        );

        // Protect a 16K window crossing the 2M boundary: [0x3f_e000,
        // 0x40_2000).
        cursor.protect_region(VirtAddr::from_usize(0x003f_e000), 4 * PAGE_4K, ro)?;
        assert_eq!(live_frames(), frames_before + 2);
    }

    assert_eq!(
        pt.query(VirtAddr::from_usize(0x003f_d000))?,
        (PhysAddr::from_usize(0x803f_d000), rw, PageSize::Size4K)
    );
    for va in [0x003f_e000usize, 0x003f_f000, 0x0040_0000, 0x0040_1000] {
        assert_eq!(
            pt.query(VirtAddr::from_usize(va))?,
            (PhysAddr::from_usize(va + pa_off), ro, PageSize::Size4K)
        );
    }
    assert_eq!(
        pt.query(VirtAddr::from_usize(0x0040_2000))?,
        (PhysAddr::from_usize(0x8040_2000), rw, PageSize::Size4K)
    );

    drop(pt);
    assert_eq!(live_frames(), 0);
    Ok(())
}

fn check_1g_splits_and_cascade<M: PagingMetaData<VirtAddr = VirtAddr>, PTE: GenericPTE>()
-> PagingResult {
    reset();
    let rw = MappingFlags::READ | MappingFlags::WRITE;
    let ro = MappingFlags::READ;
    let rx = MappingFlags::READ | MappingFlags::EXECUTE;
    let base = 0x4000_0000usize; // 1G aligned
    let pa_base = 0x8000_0000usize;

    // 1) 1G -> 2M only (2M-aligned 4M subrange): allocates only 1 p2 frame.
    {
        let mut pt = PageTable64::<M, PTE, Handler<M>>::try_new()?;
        let mut cursor = pt.cursor();
        cursor.map(
            VirtAddr::from_usize(base),
            PhysAddr::from_usize(pa_base),
            PageSize::Size1G,
            rw,
        )?;
        let before = live_frames();
        cursor.protect_region(VirtAddr::from_usize(base + PAGE_2M), 2 * PAGE_2M, ro)?;
        assert_eq!(live_frames(), before + 1);

        assert_eq!(
            cursor.query(VirtAddr::from_usize(base))?,
            (PhysAddr::from_usize(pa_base), rw, PageSize::Size2M)
        );
        assert_eq!(
            cursor.query(VirtAddr::from_usize(base + PAGE_2M))?,
            (
                PhysAddr::from_usize(pa_base + PAGE_2M),
                ro,
                PageSize::Size2M
            )
        );
        assert_eq!(
            cursor.query(VirtAddr::from_usize(base + 3 * PAGE_2M))?,
            (
                PhysAddr::from_usize(pa_base + 3 * PAGE_2M),
                rw,
                PageSize::Size2M
            )
        );
        drop(cursor);
        drop(pt);
        assert_eq!(live_frames(), 0);
    }

    // 2) Cascading 1G -> 2M -> 4K for a single 4K page in the middle of 1G:
    //    allocates 2 frames.
    {
        let mut pt = PageTable64::<M, PTE, Handler<M>>::try_new()?;
        let target_off = 5 * PAGE_2M + 7 * PAGE_4K;
        let target_va = VirtAddr::from_usize(base + target_off);
        {
            let mut cursor = pt.cursor();
            cursor.map(
                VirtAddr::from_usize(base),
                PhysAddr::from_usize(pa_base),
                PageSize::Size1G,
                rw,
            )?;
            let before = live_frames();
            cursor.unmap_region(target_va, PAGE_4K)?;
            assert_eq!(live_frames(), before + 2);

            // Re-map the carved 4K hole to a brand new physical page with
            // different flags.
            let new_pa = PhysAddr::from_usize(0x0010_0000);
            cursor.map(target_va, new_pa, PageSize::Size4K, rx)?;
        }

        // Unrelated 2M slots remain 2M huge pages.
        assert_eq!(
            pt.query(VirtAddr::from_usize(base))?,
            (PhysAddr::from_usize(pa_base), rw, PageSize::Size2M)
        );
        // Sibling 4K pages in slot 5 are intact 4K pages.
        assert_eq!(
            pt.query(VirtAddr::from_usize(base + 5 * PAGE_2M + 6 * PAGE_4K))?,
            (
                PhysAddr::from_usize(pa_base + 5 * PAGE_2M + 6 * PAGE_4K),
                rw,
                PageSize::Size4K
            )
        );
        // Re-mapped hole has the new physical frame and flags.
        assert_eq!(
            pt.query(target_va)?,
            (PhysAddr::from_usize(0x0010_0000), rx, PageSize::Size4K)
        );
        // Next 2M slot remains 2M huge page.
        assert_eq!(
            pt.query(VirtAddr::from_usize(base + 6 * PAGE_2M))?,
            (
                PhysAddr::from_usize(pa_base + 6 * PAGE_2M),
                rw,
                PageSize::Size2M
            )
        );
        drop(pt);
        assert_eq!(live_frames(), 0);
    }

    // 3) Mixed unmap size (2M + 4K) from start of 1G: first 2M unmapped as 2M,
    //    next 4K splits 2M -> 4K.
    {
        let mut pt = PageTable64::<M, PTE, Handler<M>>::try_new()?;
        {
            let mut cursor = pt.cursor();
            cursor.map(
                VirtAddr::from_usize(base),
                PhysAddr::from_usize(pa_base),
                PageSize::Size1G,
                rw,
            )?;
            cursor.unmap_region(VirtAddr::from_usize(base), PAGE_2M + PAGE_4K)?;
        }
        assert_eq!(
            pt.query(VirtAddr::from_usize(base)),
            Err(PagingError::NotMapped)
        );
        assert_eq!(
            pt.query(VirtAddr::from_usize(base + PAGE_2M)),
            Err(PagingError::NotMapped)
        );
        assert_eq!(
            pt.query(VirtAddr::from_usize(base + PAGE_2M + PAGE_4K))?,
            (
                PhysAddr::from_usize(pa_base + PAGE_2M + PAGE_4K),
                rw,
                PageSize::Size4K
            )
        );
        assert_eq!(
            pt.query(VirtAddr::from_usize(base + 2 * PAGE_2M))?,
            (
                PhysAddr::from_usize(pa_base + 2 * PAGE_2M),
                rw,
                PageSize::Size2M
            )
        );
        drop(pt);
        assert_eq!(live_frames(), 0);
    }
    Ok(())
}

fn check_oom_rollback<M: PagingMetaData<VirtAddr = VirtAddr>, PTE: GenericPTE>() -> PagingResult {
    reset();
    let rw = MappingFlags::READ | MappingFlags::WRITE;
    let ro = MappingFlags::READ;
    let mut pt = PageTable64::<M, PTE, Handler<M>>::try_new()?;

    // 1) 2M -> 4K split OOM leaves original 2M mapping untouched and leaks 0
    //    frames.
    let va2m = VirtAddr::from_usize(0x0020_0000);
    let pa2m = PhysAddr::from_usize(0x8020_0000);
    pt.cursor().map(va2m, pa2m, PageSize::Size2M, rw)?;
    let frames_2m = live_frames();

    set_fail_after(Some(0));
    assert_eq!(
        pt.cursor().unmap_region(va2m, PAGE_4K),
        Err(PagingError::NoMemory)
    );
    assert_eq!(
        pt.cursor().protect_region(va2m, PAGE_4K, ro),
        Err(PagingError::NoMemory)
    );
    set_fail_after(None);
    assert_eq!(live_frames(), frames_2m);
    assert_eq!(pt.query(va2m), Ok((pa2m, rw, PageSize::Size2M)));

    // 2) Cascading 1G -> 2M -> 4K OOM on first alloc (p2) AND second alloc
    //    (p1): both must leave the 1G huge page intact with zero leaked
    //    intermediate frames.
    let va1g = VirtAddr::from_usize(0x4000_0000);
    let pa1g = PhysAddr::from_usize(0xc000_0000);
    pt.cursor().map(va1g, pa1g, PageSize::Size1G, rw)?;
    let frames_1g = live_frames();

    for quota in [0usize, 1] {
        set_fail_after(Some(quota));
        assert_eq!(
            pt.cursor()
                .unmap_region(VirtAddr::from_usize(va1g.as_usize() + PAGE_4K), PAGE_4K),
            Err(PagingError::NoMemory)
        );
        set_fail_after(None);
        assert_eq!(live_frames(), frames_1g);
        assert_eq!(pt.query(va1g), Ok((pa1g, rw, PageSize::Size1G)));
    }

    drop(pt);
    assert_eq!(live_frames(), 0);
    Ok(())
}

#[test]
fn test_split_2m_unmap_3level_and_4level() -> PagingResult {
    check_2m_unmap_positions::<Sv39Meta, A64StylePte>()?;
    check_2m_unmap_positions::<Level4Meta, A64StylePte>()?;
    #[cfg(target_arch = "x86_64")]
    check_2m_unmap_positions::<Level4Meta, page_table_entry::x86_64::X64PTE>()?;
    Ok(())
}

#[test]
fn test_split_2m_protect_cross_boundary_and_noop() -> PagingResult {
    check_2m_protect_cross_boundary_and_noop::<Sv39Meta, A64StylePte>()?;
    #[cfg(target_arch = "x86_64")]
    check_2m_protect_cross_boundary_and_noop::<Level4Meta, page_table_entry::x86_64::X64PTE>()?;
    Ok(())
}

#[test]
fn test_split_1g_and_cascade() -> PagingResult {
    check_1g_splits_and_cascade::<Sv39Meta, A64StylePte>()?;
    #[cfg(target_arch = "x86_64")]
    check_1g_splits_and_cascade::<Level4Meta, page_table_entry::x86_64::X64PTE>()?;
    Ok(())
}

#[test]
fn test_split_oom_rollback() -> PagingResult {
    check_oom_rollback::<Sv39Meta, A64StylePte>()?;
    #[cfg(target_arch = "x86_64")]
    check_oom_rollback::<Level4Meta, page_table_entry::x86_64::X64PTE>()?;
    Ok(())
}

#[test]
fn test_region_alignment_and_zero_size() -> PagingResult {
    reset();
    let mut pt = PageTable64::<Sv39Meta, A64StylePte, Handler<Sv39Meta>>::try_new()?;
    let ro = MappingFlags::READ;
    {
        let mut cursor = pt.cursor();
        assert_eq!(
            cursor.unmap_region(VirtAddr::from_usize(0x1001), PAGE_4K),
            Err(PagingError::NotAligned)
        );
        assert_eq!(
            cursor.unmap_region(VirtAddr::from_usize(0x1000), PAGE_4K + 8),
            Err(PagingError::NotAligned)
        );
        assert_eq!(
            cursor.protect_region(VirtAddr::from_usize(0x1001), PAGE_4K, ro),
            Err(PagingError::NotAligned)
        );
        assert_eq!(
            cursor.protect_region(VirtAddr::from_usize(0x1000), PAGE_4K + 8, ro),
            Err(PagingError::NotAligned)
        );
        // Zero-length aligned region is a valid no-op.
        cursor.unmap_region(VirtAddr::from_usize(0x1000), 0)?;
        cursor.protect_region(VirtAddr::from_usize(0x1000), 0, ro)?;
    }
    drop(pt);
    assert_eq!(live_frames(), 0);
    Ok(())
}

#[test]
#[cfg(feature = "copy-from")]
fn test_split_borrowed_huge_page_rejected() -> PagingResult {
    reset();
    let rw = MappingFlags::READ | MappingFlags::WRITE;
    let ro = MappingFlags::READ;
    let mut kernel_pt = PageTable64::<Sv39Meta, A64StylePte, Handler<Sv39Meta>>::try_new()?;
    let kva = VirtAddr::from_usize(256 * PAGE_1G);
    let kpa = PhysAddr::from_usize(0x8000_0000);
    kernel_pt.cursor().map(kva, kpa, PageSize::Size1G, rw)?;
    let kernel_frames = live_frames();

    {
        let mut user_pt = PageTable64::<Sv39Meta, A64StylePte, Handler<Sv39Meta>>::try_new()?;
        user_pt.cursor().copy_from(&kernel_pt, kva, PAGE_1G);

        // Splitting a borrowed shared root huge page must fail without mutating
        // kernel_pt.
        assert_eq!(
            user_pt.cursor().unmap_region(kva, PAGE_4K),
            Err(PagingError::MappedToHugePage)
        );
        assert_eq!(
            user_pt.cursor().protect_region(kva, PAGE_4K, ro),
            Err(PagingError::MappedToHugePage)
        );
    }

    assert_eq!(live_frames(), kernel_frames);
    assert_eq!(kernel_pt.query(kva), Ok((kpa, rw, PageSize::Size1G)));
    drop(kernel_pt);
    assert_eq!(live_frames(), 0);
    Ok(())
}
