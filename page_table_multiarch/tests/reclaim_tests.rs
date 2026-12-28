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
const PAGE_1G: usize = PageSize::Size1G as usize;
const PAGE_LAYOUT: Layout = unsafe { Layout::from_size_align_unchecked(PAGE_4K, PAGE_4K) };

#[derive(Default)]
struct Track {
    live: HashSet<usize>,
    peak: usize,
    deallocs: usize,
}

thread_local! {
    static TRACK: RefCell<Track> = RefCell::new(Track::default());
}

fn reset() {
    TRACK.with_borrow_mut(|t| {
        t.live.clear();
        t.peak = 0;
        t.deallocs = 0;
    });
}

fn live_frames() -> usize {
    TRACK.with_borrow(|t| t.live.len())
}

fn peak_frames() -> usize {
    TRACK.with_borrow(|t| t.peak)
}

fn total_deallocs() -> usize {
    TRACK.with_borrow(|t| t.deallocs)
}

struct Handler<M: PagingMetaData>(PhantomData<M>);

impl<M: PagingMetaData> PagingHandler for Handler<M> {
    fn alloc_frame() -> Option<PhysAddr> {
        let ptr = unsafe { alloc::alloc(PAGE_LAYOUT) } as usize;
        assert!(ptr != 0 && ptr <= M::PA_MAX_ADDR);
        TRACK.with_borrow_mut(|t| {
            assert!(t.live.insert(ptr));
            t.peak = t.peak.max(t.live.len());
        });
        Some(PhysAddr::from_usize(ptr))
    }

    fn alloc_frames(num: usize, align: usize) -> Option<PhysAddr> {
        assert_eq!(num, 1);
        assert_eq!(align, PAGE_4K);
        Self::alloc_frame()
    }

    fn dealloc_frame(paddr: PhysAddr) {
        let ptr = paddr.as_usize();
        TRACK.with_borrow_mut(|t| {
            assert!(t.live.remove(&ptr), "double or invalid dealloc");
            t.deallocs += 1;
        });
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

#[derive(Debug, Clone, Copy)]
#[repr(transparent)]
struct SimplePte(u64);

impl SimplePte {
    const V: u64 = 1 << 0;
    const HUGE: u64 = 1 << 1;
    const R: u64 = 1 << 2;
    const W: u64 = 1 << 3;
    const PHYS_MASK: u64 = 0x0000_ffff_ffff_f000;
}

impl GenericPTE for SimplePte {
    fn new_page(paddr: PhysAddr, flags: MappingFlags, is_huge: bool) -> Self {
        let mut b = Self::V;
        if is_huge {
            b |= Self::HUGE;
        }
        if flags.contains(MappingFlags::READ) {
            b |= Self::R;
        }
        if flags.contains(MappingFlags::WRITE) {
            b |= Self::W;
        }
        Self((paddr.as_usize() as u64 & Self::PHYS_MASK) | b)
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
        f
    }
    fn set_paddr(&mut self, paddr: PhysAddr) {
        self.0 = (self.0 & !Self::PHYS_MASK) | (paddr.as_usize() as u64 & Self::PHYS_MASK);
    }
    fn set_flags(&mut self, flags: MappingFlags, is_huge: bool) {
        let paddr = self.paddr();
        *self = Self::new_page(paddr, flags, is_huge);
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
        self.0 & Self::HUGE != 0
    }
    fn clear(&mut self) {
        self.0 = 0;
    }
}

fn check_single_page_full_reclaim<M: PagingMetaData<VirtAddr = VirtAddr>>() -> PagingResult {
    reset();
    let rw = MappingFlags::READ | MappingFlags::WRITE;
    let mut pt = PageTable64::<M, SimplePte, Handler<M>>::try_new()?;
    assert_eq!(live_frames(), 1);

    let va = VirtAddr::from_usize(0x0040_3000);
    let pa = PhysAddr::from_usize(0x8040_3000);
    pt.cursor().map(va, pa, PageSize::Size4K, rw)?;
    // 1 root + (LEVELS - 1) intermediate tables
    assert_eq!(live_frames(), M::LEVELS);

    pt.cursor().unmap(va)?;
    // Every intermediate table is reclaimed; only root remains.
    assert_eq!(live_frames(), 1);
    assert_eq!(total_deallocs(), M::LEVELS - 1);
    assert_eq!(pt.query(va), Err(PagingError::NotMapped));

    // Re-mapping the same VA after full reclamation must allocate cleanly
    // again.
    pt.cursor().map(va, pa, PageSize::Size4K, rw)?;
    assert_eq!(pt.query(va), Ok((pa, rw, PageSize::Size4K)));
    assert_eq!(live_frames(), M::LEVELS);

    drop(pt);
    assert_eq!(live_frames(), 0);
    Ok(())
}

fn check_siblings_preserve_shared_ancestors<M: PagingMetaData<VirtAddr = VirtAddr>>() -> PagingResult
{
    reset();
    let rw = MappingFlags::READ | MappingFlags::WRITE;
    let mut pt = PageTable64::<M, SimplePte, Handler<M>>::try_new()?;

    // Two 4K pages in the same p1 table, plus a third in a sibling p1 under the
    // same p2.
    let va_a = VirtAddr::from_usize(0x0020_0000);
    let va_b = VirtAddr::from_usize(0x0020_1000);
    let va_c = VirtAddr::from_usize(0x0040_0000);
    let pa = PhysAddr::from_usize(0x8000_0000);

    {
        let mut c = pt.cursor();
        c.map(va_a, pa, PageSize::Size4K, rw)?;
        c.map(va_b, pa + PAGE_4K, PageSize::Size4K, rw)?;
        c.map(va_c, pa + 2 * PAGE_4K, PageSize::Size4K, rw)?;
    }
    // Root + intermediate ancestors (LEVELS - 2) + 2 p1 tables = LEVELS + 1
    assert_eq!(live_frames(), M::LEVELS + 1);

    // Unmapping va_a leaves va_b in the same p1: nothing reclaimed yet.
    pt.cursor().unmap(va_a)?;
    assert_eq!(live_frames(), M::LEVELS + 1);
    assert_eq!(pt.query(va_b), Ok((pa + PAGE_4K, rw, PageSize::Size4K)));

    // Unmapping va_b empties the first p1, reclaiming 1 frame while keeping p2
    // (va_c still live).
    pt.cursor().unmap(va_b)?;
    assert_eq!(live_frames(), M::LEVELS);
    assert_eq!(pt.query(va_c), Ok((pa + 2 * PAGE_4K, rw, PageSize::Size4K)));

    // Unmapping va_c empties the second p1 and all ancestors up to root.
    pt.cursor().unmap(va_c)?;
    assert_eq!(live_frames(), 1);

    drop(pt);
    assert_eq!(live_frames(), 0);
    Ok(())
}

fn check_split_then_full_unmap_reclaims_all<M: PagingMetaData<VirtAddr = VirtAddr>>() -> PagingResult
{
    reset();
    let rw = MappingFlags::READ | MappingFlags::WRITE;
    let mut pt = PageTable64::<M, SimplePte, Handler<M>>::try_new()?;
    let base = VirtAddr::from_usize(0x4000_0000);

    // Map 1G huge page -> split down to 4K via partial unmap -> unmap the rest.
    {
        let mut c = pt.cursor();
        c.map(
            base,
            PhysAddr::from_usize(0x8000_0000),
            PageSize::Size1G,
            rw,
        )?;
        c.unmap_region(base, PAGE_4K)?;
        // Unmap remainder of first 2M block (511 x 4K) -> p1 should be
        // reclaimed!
        let frames_before = live_frames();
        c.unmap_region(
            VirtAddr::from_usize(base.as_usize() + PAGE_4K),
            PAGE_2M - PAGE_4K,
        )?;
        assert_eq!(live_frames(), frames_before - 1);
        // Unmap remaining 511 x 2M blocks -> p2 (and p3 on 4-level) reclaimed!
        c.unmap_region(
            VirtAddr::from_usize(base.as_usize() + PAGE_2M),
            PAGE_1G - PAGE_2M,
        )?;
    }

    assert_eq!(live_frames(), 1);
    drop(pt);
    assert_eq!(live_frames(), 0);
    Ok(())
}

#[test]
fn test_reclaim_single_page_3level_and_4level() -> PagingResult {
    check_single_page_full_reclaim::<Sv39Meta>()?;
    check_single_page_full_reclaim::<Level4Meta>()?;
    Ok(())
}

#[test]
fn test_reclaim_respects_siblings_3level_and_4level() -> PagingResult {
    check_siblings_preserve_shared_ancestors::<Sv39Meta>()?;
    check_siblings_preserve_shared_ancestors::<Level4Meta>()?;
    Ok(())
}

#[test]
fn test_reclaim_after_huge_split_and_full_unmap() -> PagingResult {
    check_split_then_full_unmap_reclaims_all::<Sv39Meta>()?;
    check_split_then_full_unmap_reclaims_all::<Level4Meta>()?;
    Ok(())
}

#[test]
fn test_sparse_loop_keeps_peak_frames_bounded() -> PagingResult {
    reset();
    let rw = MappingFlags::READ | MappingFlags::WRITE;
    let mut pt = PageTable64::<Level4Meta, SimplePte, Handler<Level4Meta>>::try_new()?;

    // 256 rounds across distinct 2M regions: without reclamation this would
    // leak ~259 frames; with reclamation, peak frames stays constant at 4 (p4 +
    // p3 + p2 + p1)!
    for i in 0..256usize {
        let va = VirtAddr::from_usize((i + 1) * PAGE_2M + (i % 16) * PAGE_4K);
        let pa = PhysAddr::from_usize(0x8000_0000 + i * PAGE_4K);
        let mut c = pt.cursor();
        c.map(va, pa, PageSize::Size4K, rw)?;
        c.unmap(va)?;
    }

    assert_eq!(live_frames(), 1);
    assert_eq!(peak_frames(), 4);
    drop(pt);
    assert_eq!(live_frames(), 0);
    Ok(())
}

#[test]
#[cfg(feature = "copy-from")]
fn test_reclaim_does_not_free_borrowed_subtree() -> PagingResult {
    reset();
    let rw = MappingFlags::READ | MappingFlags::WRITE;
    let mut kernel_pt = PageTable64::<Level4Meta, SimplePte, Handler<Level4Meta>>::try_new()?;
    let top_shift = 12 + 3 * 9; // 4-level p4 slot = 512G
    let slot_base = 256usize << top_shift;
    let kva = VirtAddr::from_usize(slot_base + 0x2000);
    let kpa = PhysAddr::from_usize(0x8000_2000);

    kernel_pt.cursor().map(kva, kpa, PageSize::Size4K, rw)?;
    let kernel_frames = live_frames(); // 4 frames: p4, p3, p2, p1

    {
        let mut user_pt = PageTable64::<Level4Meta, SimplePte, Handler<Level4Meta>>::try_new()?;
        user_pt.cursor().copy_from(
            &kernel_pt,
            VirtAddr::from_usize(slot_base),
            1usize << top_shift,
        );

        // Even if someone unmaps inside a borrowed root slot, intermediate
        // frames owned by kernel_pt must NOT be deallocated by user_pt.
        user_pt.cursor().unmap(kva)?;
        assert_eq!(total_deallocs(), 0);
        // Drop user_pt: only user_pt's root frame (1 frame) is freed.
    }

    assert_eq!(live_frames(), kernel_frames);
    assert_eq!(kernel_pt.query(kva), Err(PagingError::NotMapped));
    // Dropping kernel_pt frees its p4, p3, p2, p1 cleanly without double-free.
    drop(kernel_pt);
    assert_eq!(live_frames(), 0);
    Ok(())
}
