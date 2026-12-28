use core::{marker::PhantomData, ops::Deref};

use memory_addr::{MemoryAddr, PAGE_SIZE_4K, PhysAddr};

use crate::{
    GenericPTE, MappingFlags, PageSize, PagingError, PagingHandler, PagingMetaData, PagingResult,
    TlbFlushPlan, TlbFlusher,
};

const ENTRY_COUNT: usize = 512;

const fn p4_index(vaddr: usize) -> usize {
    (vaddr >> (12 + 27)) & (ENTRY_COUNT - 1)
}

const fn p3_index(vaddr: usize) -> usize {
    (vaddr >> (12 + 18)) & (ENTRY_COUNT - 1)
}

const fn p2_index(vaddr: usize) -> usize {
    (vaddr >> (12 + 9)) & (ENTRY_COUNT - 1)
}

const fn p1_index(vaddr: usize) -> usize {
    (vaddr >> 12) & (ENTRY_COUNT - 1)
}

/// A generic page table struct for 64-bit platform.
///
/// It also tracks all intermediate level tables. They will be deallocated
/// When the [`PageTable64`] itself is dropped.
pub struct PageTable64<M: PagingMetaData, PTE: GenericPTE, H: PagingHandler> {
    root_paddr: PhysAddr,
    #[cfg(feature = "copy-from")]
    borrowed_entries: bitmaps::Bitmap<ENTRY_COUNT>,
    _phantom: PhantomData<(M, PTE, H)>,
}

impl<M: PagingMetaData, PTE: GenericPTE, H: PagingHandler> PageTable64<M, PTE, H> {
    /// Creates a new page table instance or returns the error.
    ///
    /// It will allocate a new page for the root page table.
    pub fn try_new() -> PagingResult<Self> {
        let root_paddr = Self::alloc_table()?;
        Ok(Self {
            root_paddr,
            #[cfg(feature = "copy-from")]
            borrowed_entries: bitmaps::Bitmap::new(),
            _phantom: PhantomData,
        })
    }

    /// Returns the physical address of the root page table.
    pub const fn root_paddr(&self) -> PhysAddr {
        self.root_paddr
    }

    /// Queries the result of the mapping starting at `vaddr`.
    ///
    /// Returns the physical address of the target frame, mapping flags, and
    /// the page size.
    ///
    /// Returns [`Err(PagingError::NotMapped)`](PagingError::NotMapped) if the
    /// mapping is not present.
    pub fn query(&self, vaddr: M::VirtAddr) -> PagingResult<(PhysAddr, MappingFlags, PageSize)> {
        let (entry, size) = self.get_entry(vaddr)?;
        if !entry.is_present() {
            return Err(PagingError::NotMapped);
        }
        let off = size.align_offset(vaddr.into());
        Ok((entry.paddr().add(off), entry.flags(), size))
    }

    /// Walk the page table recursively.
    ///
    /// When reaching a page table entry, call `pre_func` and `post_func` on the
    /// entry if they are provided. The max number of enumerations in one table
    /// is limited by `limit`. `pre_func` and `post_func` are called before and
    /// after recursively walking the page table.
    ///
    /// The arguments of `*_func` are:
    /// - Current level (starts with `0`): `usize`
    /// - The index of the entry in the current-level table: `usize`
    /// - The virtual address that is mapped to the entry: `M::VirtAddr`
    /// - The reference of the entry: [`&PTE`](GenericPTE)
    pub fn walk<F>(&self, limit: usize, pre_func: Option<&F>, post_func: Option<&F>)
    where
        F: Fn(usize, usize, M::VirtAddr, &PTE),
    {
        self.walk_recursive(
            self.table_of(self.root_paddr()),
            0,
            0.into(),
            limit,
            pre_func,
            post_func,
        )
    }

    /// Gets a cursor to modify the page table.
    ///
    /// The TLB will be flushed automatically when the cursor is dropped.
    pub fn cursor(&mut self) -> PageTable64Cursor<'_, M, PTE, H> {
        PageTable64Cursor::new(self)
    }

    /// Gets a cursor to modify the page table with a custom single-page TLB
    /// flush `threshold`.
    ///
    /// The TLB will be flushed automatically when the cursor is dropped.
    pub fn cursor_with_flush_threshold(
        &mut self,
        threshold: usize,
    ) -> PageTable64Cursor<'_, M, PTE, H> {
        PageTable64Cursor::with_flush_threshold(self, threshold)
    }
}

// Private implements.
impl<M: PagingMetaData, PTE: GenericPTE, H: PagingHandler> PageTable64<M, PTE, H> {
    fn alloc_table() -> PagingResult<PhysAddr> {
        if let Some(paddr) = H::alloc_frame() {
            let ptr = H::phys_to_virt(paddr).as_mut_ptr();
            unsafe { core::ptr::write_bytes(ptr, 0, PAGE_SIZE_4K) };
            Ok(paddr)
        } else {
            Err(PagingError::NoMemory)
        }
    }

    fn table_of<'a>(&self, paddr: PhysAddr) -> &'a [PTE] {
        let ptr = H::phys_to_virt(paddr).as_ptr() as _;
        unsafe { core::slice::from_raw_parts(ptr, ENTRY_COUNT) }
    }

    fn table_of_mut<'a>(&mut self, paddr: PhysAddr) -> &'a mut [PTE] {
        let ptr = H::phys_to_virt(paddr).as_mut_ptr() as _;
        unsafe { core::slice::from_raw_parts_mut(ptr, ENTRY_COUNT) }
    }

    fn next_table<'a>(&self, entry: &PTE) -> PagingResult<&'a [PTE]> {
        if entry.paddr().as_usize() == 0 {
            Err(PagingError::NotMapped)
        } else if entry.is_huge() {
            Err(PagingError::MappedToHugePage)
        } else {
            Ok(self.table_of(entry.paddr()))
        }
    }

    fn next_table_mut<'a>(&mut self, entry: &PTE) -> PagingResult<&'a mut [PTE]> {
        if entry.paddr().as_usize() == 0 {
            Err(PagingError::NotMapped)
        } else if entry.is_huge() {
            Err(PagingError::MappedToHugePage)
        } else {
            Ok(self.table_of_mut(entry.paddr()))
        }
    }

    fn next_table_mut_or_create<'a>(&mut self, entry: &mut PTE) -> PagingResult<&'a mut [PTE]> {
        if entry.is_unused() {
            let paddr = Self::alloc_table()?;
            *entry = GenericPTE::new_table(paddr);
            Ok(self.table_of_mut(paddr))
        } else {
            self.next_table_mut(entry)
        }
    }

    fn get_entry(&self, vaddr: M::VirtAddr) -> PagingResult<(&PTE, PageSize)> {
        let vaddr: usize = vaddr.into();
        let p3 = if M::LEVELS == 3 {
            self.table_of(self.root_paddr())
        } else if M::LEVELS == 4 {
            let p4 = self.table_of(self.root_paddr());
            let p4e = &p4[p4_index(vaddr)];
            self.next_table(p4e)?
        } else {
            unreachable!()
        };
        let p3e = &p3[p3_index(vaddr)];
        if p3e.is_present() && p3e.is_huge() {
            return Ok((p3e, PageSize::Size1G));
        }

        let p2 = self.next_table(p3e)?;
        let p2e = &p2[p2_index(vaddr)];
        if p2e.is_present() && p2e.is_huge() {
            return Ok((p2e, PageSize::Size2M));
        }

        let p1 = self.next_table(p2e)?;
        let p1e = &p1[p1_index(vaddr)];
        Ok((p1e, PageSize::Size4K))
    }

    fn get_entry_mut(&mut self, vaddr: M::VirtAddr) -> PagingResult<(&mut PTE, PageSize)> {
        let vaddr: usize = vaddr.into();
        let p3 = if M::LEVELS == 3 {
            self.table_of_mut(self.root_paddr())
        } else if M::LEVELS == 4 {
            let p4 = self.table_of_mut(self.root_paddr());
            let p4e = &mut p4[p4_index(vaddr)];
            self.next_table_mut(p4e)?
        } else {
            unreachable!()
        };
        let p3e = &mut p3[p3_index(vaddr)];
        if p3e.is_present() && p3e.is_huge() {
            return Ok((p3e, PageSize::Size1G));
        }

        let p2 = self.next_table_mut(p3e)?;
        let p2e = &mut p2[p2_index(vaddr)];
        if p2e.is_present() && p2e.is_huge() {
            return Ok((p2e, PageSize::Size2M));
        }

        let p1 = self.next_table_mut(p2e)?;
        let p1e = &mut p1[p1_index(vaddr)];
        Ok((p1e, PageSize::Size4K))
    }

    #[inline]
    fn is_root_borrowed(&self, _vaddr: usize) -> bool {
        #[cfg(feature = "copy-from")]
        {
            let root_idx = if M::LEVELS == 3 {
                p3_index(_vaddr)
            } else if M::LEVELS == 4 {
                p4_index(_vaddr)
            } else {
                unreachable!()
            };
            self.borrowed_entries.get(root_idx)
        }
        #[cfg(not(feature = "copy-from"))]
        {
            false
        }
    }

    /// Splits a huge page mapping covering `vaddr` down to `target_size`
    /// (`Size1G -> Size2M`, `Size2M -> Size4K`, or cascading `Size1G -> Size2M
    /// -> Size4K`).
    ///
    /// All child tables are allocated and populated before replacing the parent
    /// PTE so that `PagingError::NoMemory` leaves the original mapping intact.
    fn split_huge_page(
        &mut self,
        vaddr: M::VirtAddr,
        page_size: PageSize,
        target_size: PageSize,
    ) -> PagingResult {
        let vaddr_usize: usize = vaddr.into();
        if self.is_root_borrowed(vaddr_usize) {
            return Err(PagingError::MappedToHugePage);
        }

        match (page_size, target_size) {
            (PageSize::Size1G, PageSize::Size2M) | (PageSize::Size2M, PageSize::Size4K) => {
                let (base_paddr, flags) = {
                    let (entry, cur_size) = self.get_entry(vaddr)?;
                    debug_assert!(entry.is_present() && entry.is_huge() && cur_size == page_size);
                    (entry.paddr(), entry.flags())
                };

                let child_paddr = Self::alloc_table()?;
                let child_table = self.table_of_mut(child_paddr);
                let step = target_size as usize;
                let child_is_huge = target_size.is_huge();
                for (i, child_entry) in child_table.iter_mut().enumerate() {
                    *child_entry =
                        GenericPTE::new_page(base_paddr + i * step, flags, child_is_huge);
                }

                let (entry, _) = self.get_entry_mut(vaddr)?;
                *entry = GenericPTE::new_table(child_paddr);
                Ok(())
            }
            (PageSize::Size1G, PageSize::Size4K) => {
                let (base_paddr, flags) = {
                    let (entry, cur_size) = self.get_entry(vaddr)?;
                    debug_assert!(
                        entry.is_present() && entry.is_huge() && cur_size == PageSize::Size1G
                    );
                    (entry.paddr(), entry.flags())
                };

                // Allocate both intermediate tables up front so OOM leaves the
                // 1G PTE untouched.
                let p2_paddr = Self::alloc_table()?;
                let p1_paddr = match Self::alloc_table() {
                    Ok(p) => p,
                    Err(e) => {
                        H::dealloc_frame(p2_paddr);
                        return Err(e);
                    }
                };

                let target_p2_idx = p2_index(vaddr_usize);
                let target_2m_base = base_paddr + target_p2_idx * (PageSize::Size2M as usize);

                let p1_table = self.table_of_mut(p1_paddr);
                for (i, child_entry) in p1_table.iter_mut().enumerate() {
                    *child_entry = GenericPTE::new_page(
                        target_2m_base + i * (PageSize::Size4K as usize),
                        flags,
                        false,
                    );
                }

                let p2_table = self.table_of_mut(p2_paddr);
                for (i, child_entry) in p2_table.iter_mut().enumerate() {
                    if i == target_p2_idx {
                        *child_entry = GenericPTE::new_table(p1_paddr);
                    } else {
                        *child_entry = GenericPTE::new_page(
                            base_paddr + i * (PageSize::Size2M as usize),
                            flags,
                            true,
                        );
                    }
                }

                let (entry, _) = self.get_entry_mut(vaddr)?;
                *entry = GenericPTE::new_table(p2_paddr);
                Ok(())
            }
            _ => unreachable!("invalid huge page split: {page_size:?} -> {target_size:?}"),
        }
    }

    fn is_table_empty(&self, table_paddr: PhysAddr, hint_idx: usize) -> bool {
        let table = self.table_of(table_paddr);
        // Fast path for sequential ascending/descending unmaps: check adjacent
        // slots first so non-empty tables reject in O(1).
        let next_idx = (hint_idx + 1) & (ENTRY_COUNT - 1);
        let prev_idx = (hint_idx + ENTRY_COUNT - 1) & (ENTRY_COUNT - 1);
        if !table[next_idx].is_unused() || !table[prev_idx].is_unused() {
            return false;
        }
        table.iter().all(GenericPTE::is_unused)
    }

    /// Unmaps the leaf entry covering `vaddr` and reclaims any intermediate
    /// page tables that become completely empty, walking bottom-up toward root.
    fn unmap_entry(
        &mut self,
        vaddr: M::VirtAddr,
    ) -> PagingResult<(PhysAddr, MappingFlags, PageSize)> {
        let vaddr_usize: usize = vaddr.into();
        let zero = PhysAddr::from_usize(0);
        // Each link is `(parent_table_paddr, parent_entry_idx,
        // child_table_paddr)`.
        let mut path = [(zero, 0usize, zero); 3];
        let mut depth = 0usize;

        let p3_paddr = if M::LEVELS == 3 {
            self.root_paddr()
        } else if M::LEVELS == 4 {
            let p4_paddr = self.root_paddr();
            let p4_idx = p4_index(vaddr_usize);
            let p4e = self.table_of(p4_paddr)[p4_idx];
            let next = self.next_table(&p4e).map(|_| p4e.paddr())?;
            path[depth] = (p4_paddr, p4_idx, next);
            depth += 1;
            next
        } else {
            unreachable!()
        };

        let p3_idx = p3_index(vaddr_usize);
        let (leaf_table_paddr, leaf_idx, size) = {
            let p3e = self.table_of(p3_paddr)[p3_idx];
            if p3e.is_present() && p3e.is_huge() {
                (p3_paddr, p3_idx, PageSize::Size1G)
            } else {
                let p2_paddr = self.next_table(&p3e).map(|_| p3e.paddr())?;
                path[depth] = (p3_paddr, p3_idx, p2_paddr);
                depth += 1;

                let p2_idx = p2_index(vaddr_usize);
                let p2e = self.table_of(p2_paddr)[p2_idx];
                if p2e.is_present() && p2e.is_huge() {
                    (p2_paddr, p2_idx, PageSize::Size2M)
                } else {
                    let p1_paddr = self.next_table(&p2e).map(|_| p2e.paddr())?;
                    path[depth] = (p2_paddr, p2_idx, p1_paddr);
                    depth += 1;
                    (p1_paddr, p1_index(vaddr_usize), PageSize::Size4K)
                }
            }
        };

        let leaf_entry = &mut self.table_of_mut(leaf_table_paddr)[leaf_idx];
        if !leaf_entry.is_present() {
            leaf_entry.clear();
            return Err(PagingError::NotMapped);
        }
        let paddr = leaf_entry.paddr();
        let flags = leaf_entry.flags();
        leaf_entry.clear();

        if !self.is_root_borrowed(vaddr_usize) {
            let mut cleared_idx = leaf_idx;
            for &(parent_paddr, parent_idx, child_paddr) in path[..depth].iter().rev() {
                if self.is_table_empty(child_paddr, cleared_idx) {
                    self.table_of_mut(parent_paddr)[parent_idx].clear();
                    H::dealloc_frame(child_paddr);
                    cleared_idx = parent_idx;
                } else {
                    break;
                }
            }
        }

        Ok((paddr, flags, size))
    }

    fn get_entry_mut_or_create(
        &mut self,
        vaddr: M::VirtAddr,
        page_size: PageSize,
    ) -> PagingResult<&mut PTE> {
        let vaddr: usize = vaddr.into();
        let p3 = if M::LEVELS == 3 {
            self.table_of_mut(self.root_paddr())
        } else if M::LEVELS == 4 {
            let p4 = self.table_of_mut(self.root_paddr());
            let p4e = &mut p4[p4_index(vaddr)];
            self.next_table_mut_or_create(p4e)?
        } else {
            unreachable!()
        };
        let p3e = &mut p3[p3_index(vaddr)];
        if page_size == PageSize::Size1G {
            return Ok(p3e);
        }

        let p2 = self.next_table_mut_or_create(p3e)?;
        let p2e = &mut p2[p2_index(vaddr)];
        if page_size == PageSize::Size2M {
            return Ok(p2e);
        }

        let p1 = self.next_table_mut_or_create(p2e)?;
        let p1e = &mut p1[p1_index(vaddr)];
        Ok(p1e)
    }

    fn walk_recursive<F>(
        &self,
        table: &[PTE],
        level: usize,
        start_vaddr: M::VirtAddr,
        limit: usize,
        pre_func: Option<&F>,
        post_func: Option<&F>,
    ) where
        F: Fn(usize, usize, M::VirtAddr, &PTE),
    {
        let start_vaddr_usize: usize = start_vaddr.into();
        let mut n = 0;
        for (i, entry) in table.iter().enumerate() {
            let vaddr_usize = start_vaddr_usize + (i << (12 + (M::LEVELS - 1 - level) * 9));
            let vaddr = vaddr_usize.into();

            if entry.is_present() {
                if let Some(func) = pre_func {
                    func(level, i, vaddr, entry);
                }
                if level < M::LEVELS - 1
                    && !entry.is_huge()
                    && let Ok(table) = self.next_table(entry)
                {
                    self.walk_recursive(table, level + 1, vaddr, limit, pre_func, post_func);
                }
                if let Some(func) = post_func {
                    func(level, i, vaddr, entry);
                }
                n += 1;
                if n >= limit {
                    break;
                }
            }
        }
    }

    fn dealloc_tree(&self, table_paddr: PhysAddr, level: usize) {
        // don't free the entries in last level, they are not array.
        if level < M::LEVELS - 1 {
            for entry in self.table_of(table_paddr) {
                if self.next_table(entry).is_ok() {
                    self.dealloc_tree(entry.paddr(), level + 1);
                }
            }
        }
        H::dealloc_frame(table_paddr);
    }
}

impl<M: PagingMetaData, PTE: GenericPTE, H: PagingHandler> Drop for PageTable64<M, PTE, H> {
    fn drop(&mut self) {
        let root = self.table_of(self.root_paddr);
        #[allow(unused_variables)]
        for (i, entry) in root.iter().enumerate() {
            #[cfg(feature = "copy-from")]
            if self.borrowed_entries.get(i) {
                continue;
            }
            if self.next_table(entry).is_ok() {
                self.dealloc_tree(entry.paddr(), 1);
            }
        }
        H::dealloc_frame(self.root_paddr());
    }
}

/// A cursor created by [`PageTable64::cursor`] to modify the page table.
pub struct PageTable64Cursor<'a, M: PagingMetaData, PTE: GenericPTE, H: PagingHandler> {
    inner: &'a mut PageTable64<M, PTE, H>,
    flusher: TlbFlusher<M>,
}

impl<M: PagingMetaData, PTE: GenericPTE, H: PagingHandler> Deref
    for PageTable64Cursor<'_, M, PTE, H>
{
    type Target = PageTable64<M, PTE, H>;

    fn deref(&self) -> &PageTable64<M, PTE, H> {
        self.inner
    }
}

impl<'a, M: PagingMetaData, PTE: GenericPTE, H: PagingHandler> PageTable64Cursor<'a, M, PTE, H> {
    fn new(inner: &'a mut PageTable64<M, PTE, H>) -> Self {
        Self {
            inner,
            flusher: TlbFlusher::new(),
        }
    }

    fn with_flush_threshold(inner: &'a mut PageTable64<M, PTE, H>, threshold: usize) -> Self {
        Self {
            inner,
            flusher: TlbFlusher::with_threshold(threshold),
        }
    }

    /// Returns the current pending TLB invalidation plan.
    #[inline]
    pub fn flush_plan(&self) -> TlbFlushPlan<'_, M::VirtAddr> {
        self.flusher.plan()
    }

    /// Returns the single-page TLB flush threshold used by this cursor.
    #[inline]
    pub const fn flush_threshold(&self) -> usize {
        self.flusher.threshold()
    }

    /// Updates the single-page TLB flush threshold used by this cursor.
    #[inline]
    pub fn set_flush_threshold(&mut self, threshold: usize) {
        self.flusher.set_threshold(threshold);
    }

    /// Executes the pending TLB invalidation plan using `flush_fn` and resets
    /// the pending state.
    ///
    /// Unlike [`Self::flush`], this invokes `flush_fn` unconditionally on all
    /// targets, making it suitable for host-side testing and custom flush
    /// hooks.
    #[inline]
    pub fn flush_with<F>(&mut self, flush_fn: F)
    where
        F: FnMut(Option<M::VirtAddr>),
    {
        self.flusher.flush_with(flush_fn);
    }

    #[inline]
    fn push(&mut self, vaddr: M::VirtAddr, page_size: PageSize) {
        self.flusher.push(vaddr, page_size);
    }

    /// Maps a virtual page to a physical frame with the given `page_size`
    /// and mapping `flags`.
    ///
    /// The virtual page starts at `vaddr`, and the physical frame starts at
    /// `target`. If the `target` is not aligned to the `page_size`, it will be
    /// aligned down automatically.
    ///
    /// Returns [`Err(PagingError::AlreadyMapped)`](PagingError::AlreadyMapped)
    /// if the mapping is already present.
    pub fn map(
        &mut self,
        vaddr: M::VirtAddr,
        target: PhysAddr,
        page_size: PageSize,
        flags: MappingFlags,
    ) -> PagingResult {
        // `vaddr` does not need to be page-aligned here;
        // `get_entry_mut_or_create` internally maps `vaddr` to its
        // corresponding page table entry (PTE).
        let entry = self.inner.get_entry_mut_or_create(vaddr, page_size)?;
        if !entry.is_unused() {
            return Err(PagingError::AlreadyMapped);
        }
        *entry = GenericPTE::new_page(target.align_down(page_size), flags, page_size.is_huge());
        self.push(vaddr, page_size);
        Ok(())
    }

    /// Remaps the mapping starting at `vaddr`, updates both the physical
    /// address and flags.
    ///
    /// Returns the page size of the mapping.
    ///
    /// Returns [`Err(PagingError::NotMapped)`](PagingError::NotMapped) if the
    /// intermediate level tables of the mapping is not present.
    pub fn remap(
        &mut self,
        vaddr: M::VirtAddr,
        paddr: PhysAddr,
        flags: MappingFlags,
    ) -> PagingResult<PageSize> {
        let (entry, size) = self.inner.get_entry_mut(vaddr)?;
        entry.set_paddr(paddr);
        entry.set_flags(flags, size.is_huge());
        self.push(vaddr, size);
        Ok(size)
    }

    /// Updates the flags of the mapping starting at `vaddr`.
    ///
    /// Returns the page size of the mapping.
    ///
    /// Returns [`Err(PagingError::NotMapped)`](PagingError::NotMapped) if the
    /// mapping is not present.
    pub fn protect(&mut self, vaddr: M::VirtAddr, flags: MappingFlags) -> PagingResult<PageSize> {
        let (entry, size) = self.inner.get_entry_mut(vaddr)?;
        if !entry.is_present() {
            return Err(PagingError::NotMapped);
        }
        entry.set_flags(flags, size.is_huge());
        self.push(vaddr, size);
        Ok(size)
    }

    /// Unmaps the mapping starting at `vaddr`.
    ///
    /// Empty intermediate page tables along the unmapped path are automatically
    /// reclaimed (except under `copy-from` borrowed root slots).
    ///
    /// Returns [`Err(PagingError::NotMapped)`](PagingError::NotMapped) if the
    /// mapping is not present.
    pub fn unmap(
        &mut self,
        vaddr: M::VirtAddr,
    ) -> PagingResult<(PhysAddr, MappingFlags, PageSize)> {
        let res = self.inner.unmap_entry(vaddr)?;
        self.push(vaddr, res.2);
        Ok(res)
    }

    /// Maps a contiguous virtual memory region to a contiguous physical memory
    /// region with the given mapping `flags`.
    ///
    /// The virtual and physical memory regions start at `vaddr` and `paddr`
    /// respectively. The region size is `size`. The addresses and `size` must
    /// be aligned to 4K, otherwise it will return
    /// [`Err(PagingError::NotAligned)`].
    ///
    /// When `allow_huge` is true, it will try to map the region with huge pages
    /// if possible. Otherwise, it will map the region with 4K pages.
    ///
    /// [`Err(PagingError::NotAligned)`]: PagingError::NotAligned
    pub fn map_region(
        &mut self,
        vaddr: M::VirtAddr,
        get_paddr: impl Fn(M::VirtAddr) -> PhysAddr,
        size: usize,
        flags: MappingFlags,
        allow_huge: bool,
    ) -> PagingResult {
        let mut vaddr_usize: usize = vaddr.into();
        let mut size = size;
        if !PageSize::Size4K.is_aligned(vaddr_usize) || !PageSize::Size4K.is_aligned(size) {
            return Err(PagingError::NotAligned);
        }
        trace!(
            "map_region({:#x}): [{:#x}, {:#x}) {:?}",
            self.root_paddr(),
            vaddr_usize,
            vaddr_usize + size,
            flags,
        );
        while size > 0 {
            let vaddr = vaddr_usize.into();
            let paddr = get_paddr(vaddr);
            let page_size = if allow_huge {
                if PageSize::Size1G.is_aligned(vaddr_usize)
                    && paddr.is_aligned(PageSize::Size1G)
                    && size >= PageSize::Size1G as usize
                {
                    PageSize::Size1G
                } else if PageSize::Size2M.is_aligned(vaddr_usize)
                    && paddr.is_aligned(PageSize::Size2M)
                    && size >= PageSize::Size2M as usize
                {
                    PageSize::Size2M
                } else {
                    PageSize::Size4K
                }
            } else {
                PageSize::Size4K
            };
            self.map(vaddr, paddr, page_size, flags).inspect_err(|e| {
                error!("failed to map page: {vaddr_usize:#x?}({page_size:?}) -> {paddr:#x?}, {e:?}")
            })?;

            vaddr_usize += page_size as usize;
            size -= page_size as usize;
        }
        Ok(())
    }

    fn target_split_size(vaddr_usize: usize, size: usize, page_size: PageSize) -> PageSize {
        if page_size.is_aligned(vaddr_usize) && (page_size as usize) <= size {
            return page_size;
        }
        if page_size == PageSize::Size1G
            && PageSize::Size2M.is_aligned(vaddr_usize)
            && size >= PageSize::Size2M as usize
        {
            PageSize::Size2M
        } else {
            PageSize::Size4K
        }
    }

    /// Unmaps a contiguous virtual memory region.
    ///
    /// The virtual address and `size` must be aligned to 4K, otherwise it will
    /// return [`Err(PagingError::NotAligned)`](PagingError::NotAligned). If a
    /// subrange of a huge page is unmapped, the huge page is split on demand
    /// (`1G -> 2M`, `2M -> 4K`).
    pub fn unmap_region(&mut self, vaddr: M::VirtAddr, size: usize) -> PagingResult {
        let mut vaddr_usize: usize = vaddr.into();
        let mut size = size;
        if !PageSize::Size4K.is_aligned(vaddr_usize) || !PageSize::Size4K.is_aligned(size) {
            return Err(PagingError::NotAligned);
        }
        trace!(
            "unmap_region({:#x}) [{:#x}, {:#x})",
            self.root_paddr(),
            vaddr_usize,
            vaddr_usize + size,
        );
        while size > 0 {
            let vaddr = vaddr_usize.into();
            let (is_present, cur_size) = match self.inner.get_entry(vaddr) {
                Ok((entry, page_size)) => (entry.is_present(), page_size),
                Err(e) => {
                    error!("failed to unmap page: {vaddr_usize:#x?}, {e:?}");
                    return Err(e);
                }
            };
            if is_present && cur_size.is_huge() {
                let target_size = Self::target_split_size(vaddr_usize, size, cur_size);
                if target_size != cur_size {
                    self.inner
                        .split_huge_page(vaddr, cur_size, target_size)
                        .inspect_err(|e| {
                            error!("failed to split huge page: {vaddr_usize:#x?}, {e:?}")
                        })?;
                    self.push(vaddr, cur_size);
                }
            }

            let (_, _, page_size) = self
                .unmap(vaddr)
                .inspect_err(|e| error!("failed to unmap page: {vaddr_usize:#x?}, {e:?}"))?;

            assert!(page_size.is_aligned(vaddr_usize));
            assert!(page_size as usize <= size);
            vaddr_usize += page_size as usize;
            size -= page_size as usize;
        }
        Ok(())
    }

    /// Updates mapping flags of a contiguous virtual memory region.
    ///
    /// The virtual address and `size` must be aligned to 4K, otherwise it will
    /// return [`Err(PagingError::NotAligned)`](PagingError::NotAligned). If a
    /// subrange of a huge page has its flags modified, the huge page is split
    /// on demand (`1G -> 2M`, `2M -> 4K`).
    pub fn protect_region(
        &mut self,
        vaddr: M::VirtAddr,
        size: usize,
        flags: MappingFlags,
    ) -> PagingResult {
        let mut vaddr_usize: usize = vaddr.into();
        let mut size = size;
        if !PageSize::Size4K.is_aligned(vaddr_usize) || !PageSize::Size4K.is_aligned(size) {
            return Err(PagingError::NotAligned);
        }
        trace!(
            "protect_region({:#x}) [{:#x}, {:#x}) {:?}",
            self.root_paddr(),
            vaddr_usize,
            vaddr_usize + size,
            flags,
        );
        while size > 0 {
            let vaddr = vaddr_usize.into();
            let step = match self.inner.get_entry(vaddr) {
                Ok((entry, cur_size)) => {
                    if !entry.is_present() {
                        PageSize::Size4K as usize
                    } else if cur_size.is_huge() && entry.flags() == flags {
                        // Flags already match; skip without allocating split
                        // tables.
                        (cur_size as usize - cur_size.align_offset(vaddr_usize)).min(size)
                    } else {
                        if cur_size.is_huge() {
                            let target_size = Self::target_split_size(vaddr_usize, size, cur_size);
                            if target_size != cur_size {
                                self.inner
                                    .split_huge_page(vaddr, cur_size, target_size)
                                    .inspect_err(|e| {
                                        error!(
                                            "failed to split huge page: {vaddr_usize:#x?}, {e:?}"
                                        )
                                    })?;
                                self.push(vaddr, cur_size);
                            }
                        }

                        let (entry, page_size) = self.inner.get_entry_mut(vaddr)?;
                        if entry.is_present() {
                            entry.set_flags(flags, page_size.is_huge());
                            self.push(vaddr, page_size);
                        }
                        assert!(page_size.is_aligned(vaddr_usize));
                        assert!(page_size as usize <= size);
                        page_size as usize
                    }
                }
                Err(PagingError::NotMapped) => PageSize::Size4K as usize,
                Err(e) => {
                    error!("failed to protect page: {vaddr_usize:#x?}, {e:?}");
                    return Err(e);
                }
            };

            vaddr_usize += step;
            size -= step;
        }
        Ok(())
    }

    /// Copy entries from another page table within the given virtual memory
    /// range.
    #[cfg(feature = "copy-from")]
    pub fn copy_from(&mut self, other: &PageTable64<M, PTE, H>, start: M::VirtAddr, size: usize) {
        if size == 0 {
            return;
        }
        let src_table = self.table_of(other.root_paddr);
        let root_paddr = self.root_paddr;
        let dst_table = self.inner.table_of_mut(root_paddr);
        let index_fn = if M::LEVELS == 3 {
            p3_index
        } else if M::LEVELS == 4 {
            p4_index
        } else {
            unreachable!()
        };
        let start_idx = index_fn(start.into());
        let end_idx = index_fn(start.into() + size - 1) + 1;
        assert!(start_idx < ENTRY_COUNT);
        assert!(end_idx <= ENTRY_COUNT);
        for i in start_idx..end_idx {
            let entry = &mut dst_table[i];
            if !self.inner.borrowed_entries.set(i, true) && self.next_table(entry).is_ok() {
                self.dealloc_tree(entry.paddr(), 1);
            }
            *entry = src_table[i];
        }
        self.flusher.mark_full();
    }

    /// Flushes the TLB according to the recorded flush requests.
    pub fn flush(&mut self) {
        self.flusher.flush();
    }
}

impl<M: PagingMetaData, PTE: GenericPTE, H: PagingHandler> Drop
    for PageTable64Cursor<'_, M, PTE, H>
{
    fn drop(&mut self) {
        self.flush();
    }
}
