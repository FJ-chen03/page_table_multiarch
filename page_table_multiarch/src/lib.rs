#![cfg_attr(not(test), no_std)]
#![cfg_attr(docsrs, feature(doc_cfg))]
#![doc = include_str!("../README.md")]

#[macro_use]
extern crate log;

mod arch;
#[cfg(any(target_pointer_width = "32", docsrs))]
#[cfg_attr(docsrs, doc(cfg(target_pointer_width = "32")))]
mod bits32;
#[cfg(any(target_pointer_width = "64", docsrs))]
#[cfg_attr(docsrs, doc(cfg(target_pointer_width = "64")))]
mod bits64;

use core::fmt::Debug;

use arrayvec::ArrayVec;
use memory_addr::{MemoryAddr, PAGE_SIZE_4K, PhysAddr, VirtAddr};
#[doc(no_inline)]
pub use page_table_entry::{GenericPTE, MappingFlags};

pub use self::arch::*;
#[cfg(any(target_pointer_width = "32", docsrs))]
#[cfg_attr(docsrs, doc(cfg(target_pointer_width = "32")))]
pub use self::bits32::{PageTable32, PageTable32Cursor};
#[cfg(any(target_pointer_width = "64", docsrs))]
#[cfg_attr(docsrs, doc(cfg(target_pointer_width = "64")))]
pub use self::bits64::{PageTable64, PageTable64Cursor};

/// The error type for page table operation failures.
#[derive(Debug, PartialEq, Clone, Copy)]
pub enum PagingError {
    /// Cannot allocate memory.
    NoMemory,
    /// The address is not aligned to the page size.
    NotAligned,
    /// The mapping is not present.
    NotMapped,
    /// The mapping is already present.
    AlreadyMapped,
    /// The page table entry represents a huge page, but the target physical
    /// frame is 4K in size.
    MappedToHugePage,
}

#[cfg(feature = "axerrno")]
impl From<PagingError> for axerrno::AxError {
    fn from(value: PagingError) -> Self {
        match value {
            PagingError::NoMemory => axerrno::AxError::NoMemory,
            _ => axerrno::AxError::InvalidInput,
        }
    }
}

/// The specialized `Result` type for page table operations.
pub type PagingResult<T = ()> = Result<T, PagingError>;

/// The **architecture-dependent** metadata that must be provided for
/// [`PageTable64`].
pub trait PagingMetaData: Sync + Send {
    /// The number of levels of the hardware page table.
    const LEVELS: usize;
    /// The maximum number of bits of physical address.
    const PA_MAX_BITS: usize;
    /// The maximum number of bits of virtual address.
    const VA_MAX_BITS: usize;

    /// The maximum physical address.
    const PA_MAX_ADDR: usize = (1 << Self::PA_MAX_BITS) - 1;

    /// The maximum number of individual TLB flush operations before degrading
    /// to a full TLB flush.
    ///
    /// Defaults to [`DEFAULT_FLUSH_TLB_THRESHOLD`] (`32`).
    const FLUSH_TLB_THRESHOLD: usize = DEFAULT_FLUSH_TLB_THRESHOLD;

    /// The virtual address to be translated in this page table.
    ///
    /// This associated type allows more flexible use of page tables structs
    /// like [`PageTable64`], for example, to implement EPTs.
    type VirtAddr: MemoryAddr;
    // (^)it can be converted from/to usize and it's trivially copyable

    /// Whether a given physical address is valid.
    #[inline]
    fn paddr_is_valid(paddr: usize) -> bool {
        paddr <= Self::PA_MAX_ADDR // default
    }

    /// Whether a given virtual address is valid.
    #[inline]
    fn vaddr_is_valid(vaddr: usize) -> bool {
        // default: top bits sign extended
        let top_mask = usize::MAX << (Self::VA_MAX_BITS - 1);
        (vaddr & top_mask) == 0 || (vaddr & top_mask) == top_mask
    }

    /// Flushes the TLB.
    ///
    /// If `vaddr` is [`None`], flushes the entire TLB. Otherwise, flushes the
    /// TLB entry at the given virtual address.
    fn flush_tlb(vaddr: Option<Self::VirtAddr>);
}

/// The low-level **OS-dependent** helpers that must be provided for
/// [`PageTable64`].
pub trait PagingHandler: Sized {
    /// Request to allocate a 4K-sized physical frame.
    fn alloc_frame() -> Option<PhysAddr> {
        Self::alloc_frames(1, PAGE_SIZE_4K)
    }
    /// Allocate `num` contiguous physical frames, with the starting physical
    /// address aligned to `align` bytes (must be a power of two, and must be
    /// a multiple of 4K).
    fn alloc_frames(num: usize, align: usize) -> Option<PhysAddr>;
    /// Request to free a allocated physical frame.
    fn dealloc_frame(paddr: PhysAddr) {
        Self::dealloc_frames(paddr, 1)
    }
    /// Free `num` contiguous physical frames starting from the given physical
    /// address. The `num` must be the same as that used in allocation.
    fn dealloc_frames(paddr: PhysAddr, num: usize);
    /// Returns a virtual address that maps to the given physical address.
    ///
    /// Used to access the physical memory directly in page table
    /// implementation.
    fn phys_to_virt(paddr: PhysAddr) -> VirtAddr;
}

/// The page sizes supported by the hardware page table.
#[repr(usize)]
#[derive(Debug, Copy, Clone, Eq, PartialEq)]
pub enum PageSize {
    /// Size of 4 kilobytes (2<sup>12</sup> bytes).
    Size4K = 0x1000,
    /// Size of 1 megabytes (2<sup>20</sup> bytes).
    Size1M = 0x10_0000,
    /// Size of 2 megabytes (2<sup>21</sup> bytes).
    Size2M = 0x20_0000,
    /// Size of 1 gigabytes (2<sup>30</sup> bytes).
    Size1G = 0x4000_0000,
}

impl PageSize {
    /// Whether this page size is considered huge (larger than 4K).
    pub const fn is_huge(self) -> bool {
        matches!(self, Self::Size1G | Self::Size2M | Self::Size1M)
    }

    /// Checks whether a given address or size is aligned to the page size.
    pub const fn is_aligned(self, addr_or_size: usize) -> bool {
        memory_addr::is_aligned(addr_or_size, self as usize)
    }

    /// Returns the offset of the address within the page size.
    pub const fn align_offset(self, addr: usize) -> usize {
        memory_addr::align_offset(addr, self as usize)
    }
}

impl From<PageSize> for usize {
    #[inline]
    fn from(size: PageSize) -> usize {
        size as usize
    }
}

/// Default maximum number of individual TLB flush operations before degrading
/// to a full TLB flush.
pub const DEFAULT_FLUSH_TLB_THRESHOLD: usize = 32;

/// Maximum number of disjoint pending TLB flush ranges tracked on the stack
/// before degrading to a full TLB flush.
pub const MAX_TLB_FLUSH_RANGES: usize = 32;

/// A contiguous virtual address range with uniform page granularity queued for
/// TLB invalidation.
#[derive(Debug, Copy, Clone, Eq, PartialEq)]
pub struct TlbFlushRange<VA: MemoryAddr> {
    /// Page-aligned starting virtual address.
    pub start: VA,
    /// Granularity of each page in this range.
    pub page_size: PageSize,
    /// Number of consecutive pages of `page_size` to invalidate.
    pub count: usize,
}

impl<VA: MemoryAddr> TlbFlushRange<VA> {
    /// Returns whether `vaddr` is one of the exact virtual addresses that this
    /// range will pass to `flush_tlb`.
    #[inline]
    pub fn contains_flush_addr(&self, vaddr: usize) -> bool {
        let start = self.start.into();
        let step = self.page_size as usize;
        if vaddr < start {
            return false;
        }
        let diff = vaddr - start;
        (diff & (step - 1)) == 0 && (diff / step) < self.count
    }
}

/// A read-only view of the pending TLB invalidation plan held by a cursor or
/// [`TlbFlusher`].
#[derive(Debug, Copy, Clone, Eq, PartialEq)]
pub enum TlbFlushPlan<'a, VA: MemoryAddr> {
    /// No TLB invalidation is needed.
    None,
    /// Invalidate each page in the listed merged ranges (`total_pages`
    /// single-address flushes in total).
    Ranges {
        /// Merged contiguous ranges to invalidate.
        ranges: &'a [TlbFlushRange<VA>],
        /// Total number of individual `flush_tlb(Some(va))` calls required.
        total_pages: usize,
    },
    /// Invalidate the entire TLB (`flush_tlb(None)`).
    Full,
}

#[derive(Debug, Clone)]
enum TlbFlusherState<VA: MemoryAddr> {
    None,
    Ranges {
        ranges: ArrayVec<TlbFlushRange<VA>, MAX_TLB_FLUSH_RANGES>,
        total_pages: usize,
    },
    Full,
}

/// Deferred TLB invalidation queue with page-size alignment, deduplication,
/// contiguous range merging, and configurable full-flush threshold.
#[derive(Debug, Clone)]
pub struct TlbFlusher<M: PagingMetaData> {
    state: TlbFlusherState<M::VirtAddr>,
    threshold: usize,
}

impl<M: PagingMetaData> TlbFlusher<M> {
    /// Creates an empty flusher using [`PagingMetaData::FLUSH_TLB_THRESHOLD`].
    #[inline]
    pub const fn new() -> Self {
        Self::with_threshold(M::FLUSH_TLB_THRESHOLD)
    }

    /// Creates an empty flusher with a custom single-page flush `threshold`.
    ///
    /// A `threshold` of `0` degrades to a full TLB flush as soon as any page
    /// is queued (while still doing nothing if no pages are queued).
    #[inline]
    pub const fn with_threshold(threshold: usize) -> Self {
        Self {
            state: TlbFlusherState::None,
            threshold,
        }
    }

    /// Returns the configured single-page flush threshold.
    #[inline]
    pub const fn threshold(&self) -> usize {
        self.threshold
    }

    /// Updates the single-page flush threshold.
    ///
    /// If the currently queued flush count already exceeds `threshold`, the
    /// pending plan immediately degrades to [`TlbFlushPlan::Full`].
    #[inline]
    pub fn set_threshold(&mut self, threshold: usize) {
        self.threshold = threshold;
        if let TlbFlusherState::Ranges { total_pages, .. } = self.state {
            if total_pages > threshold {
                self.state = TlbFlusherState::Full;
            }
        }
    }

    /// Returns the current pending TLB invalidation plan.
    #[inline]
    pub fn plan(&self) -> TlbFlushPlan<'_, M::VirtAddr> {
        match &self.state {
            TlbFlusherState::None => TlbFlushPlan::None,
            TlbFlusherState::Ranges {
                ranges,
                total_pages,
            } => TlbFlushPlan::Ranges {
                ranges: ranges.as_slice(),
                total_pages: *total_pages,
            },
            TlbFlusherState::Full => TlbFlushPlan::Full,
        }
    }

    /// Marks the entire TLB as needing invalidation.
    #[inline]
    pub fn mark_full(&mut self) {
        self.state = TlbFlusherState::Full;
    }

    /// Records a TLB invalidation request for the page of size `page_size`
    /// containing `vaddr`.
    ///
    /// `vaddr` is aligned down to `page_size`, deduplicated against already
    /// queued flush addresses, and merged with adjacent ranges of the same
    /// `page_size`.
    pub fn push(&mut self, vaddr: M::VirtAddr, page_size: PageSize) {
        if matches!(self.state, TlbFlusherState::Full) {
            return;
        }
        let step = page_size as usize;
        let va_usize = vaddr.into() & !(step - 1);

        if self.threshold == 0 {
            self.state = TlbFlusherState::Full;
            return;
        }

        match self.state {
            TlbFlusherState::None => {
                let mut ranges = ArrayVec::new();
                ranges.push(TlbFlushRange {
                    start: va_usize.into(),
                    page_size,
                    count: 1,
                });
                self.state = TlbFlusherState::Ranges {
                    ranges,
                    total_pages: 1,
                };
            }
            TlbFlusherState::Ranges {
                ref mut ranges,
                ref mut total_pages,
            } => {
                // Fast path for the common single-range sequential append
                // (`map_region`, `unmap_region`, `protect_region`).
                if ranges.len() == 1 {
                    let only = &mut ranges[0];
                    if only.contains_flush_addr(va_usize) {
                        return;
                    }
                    if only.page_size == page_size {
                        let start = only.start.into();
                        if va_usize > start && (va_usize - start) / step == only.count {
                            if *total_pages >= self.threshold {
                                self.state = TlbFlusherState::Full;
                            } else {
                                only.count += 1;
                                *total_pages += 1;
                            }
                            return;
                        }
                    }
                } else {
                    for r in ranges.iter() {
                        if r.contains_flush_addr(va_usize) {
                            return;
                        }
                    }
                }

                if *total_pages >= self.threshold {
                    self.state = TlbFlusherState::Full;
                    return;
                }

                let key = (step, va_usize);
                let pos = ranges.partition_point(|r| (r.page_size as usize, r.start.into()) < key);

                let merge_left = pos > 0 && {
                    let left = &ranges[pos - 1];
                    left.page_size == page_size
                        && va_usize >= left.start.into()
                        && (va_usize - left.start.into()) / step == left.count
                };
                let merge_right = pos < ranges.len() && {
                    let right = &ranges[pos];
                    right.page_size == page_size
                        && right.start.into() > va_usize
                        && right.start.into() - va_usize == step
                };

                match (merge_left, merge_right) {
                    (true, true) => {
                        let right_count = ranges[pos].count;
                        ranges[pos - 1].count += 1 + right_count;
                        ranges.remove(pos);
                        *total_pages += 1;
                    }
                    (true, false) => {
                        ranges[pos - 1].count += 1;
                        *total_pages += 1;
                    }
                    (false, true) => {
                        ranges[pos].start = va_usize.into();
                        ranges[pos].count += 1;
                        *total_pages += 1;
                    }
                    (false, false) => {
                        if ranges.is_full() {
                            self.state = TlbFlusherState::Full;
                            return;
                        }
                        ranges.insert(
                            pos,
                            TlbFlushRange {
                                start: va_usize.into(),
                                page_size,
                                count: 1,
                            },
                        );
                        *total_pages += 1;
                    }
                }
            }
            TlbFlusherState::Full => {}
        }
    }

    /// Executes the pending TLB invalidation plan using `flush_fn` and resets
    /// the flusher to [`TlbFlushPlan::None`].
    ///
    /// Unlike [`Self::flush`], this method invokes `flush_fn` unconditionally
    /// on all targets (including host unit tests).
    pub fn flush_with<F>(&mut self, mut flush_fn: F)
    where
        F: FnMut(Option<M::VirtAddr>),
    {
        match &self.state {
            TlbFlusherState::None => {}
            TlbFlusherState::Ranges { ranges, .. } => {
                for range in ranges.iter() {
                    let start = range.start.into();
                    let step = range.page_size as usize;
                    for i in 0..range.count {
                        flush_fn(Some((start + i * step).into()));
                    }
                }
            }
            TlbFlusherState::Full => {
                flush_fn(None);
            }
        }
        self.state = TlbFlusherState::None;
    }

    /// Flushes the hardware TLB via [`PagingMetaData::flush_tlb`] on
    /// bare-metal targets (`target_os = "none"`) and resets the flusher.
    #[inline]
    pub fn flush(&mut self) {
        #[cfg(target_os = "none")]
        self.flush_with(M::flush_tlb);
        #[cfg(not(target_os = "none"))]
        {
            self.state = TlbFlusherState::None;
        }
    }
}

impl<M: PagingMetaData> Default for TlbFlusher<M> {
    #[inline]
    fn default() -> Self {
        Self::new()
    }
}
