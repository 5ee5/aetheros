//! Virtual memory: 4-level page tables, the kernel address space, MMIO.
//!
//! Layout of the kernel half (PML4 entries 256..511), shared by every
//! address space because all 256 kernel PDPTs are allocated at boot (so a
//! process PML4 can copy those entries once and never go stale):
//!
//! | base                    | region                         |
//! |-------------------------|--------------------------------|
//! | `0xffff_8000_0000_0000` | direct map (64 GiB, 2 MiB, NX) |
//! | `0xffff_9000_0000_0000` | kernel heap                    |
//! | `0xffff_9800_0000_0000` | kernel stacks (guarded)        |
//! | `0xffff_a000_0000_0000` | MMIO window (LAPIC first)      |
//! | `0xffff_ffff_8000_0000` | kernel image                   |

use bitflags::bitflags;
use bootinfo::{DIRECT_MAP_BASE, DIRECT_MAP_SIZE, MMIO_BASE};

use super::addr::{Frame, PAGE_SIZE, Page, PhysAddr, VirtAddr};
use super::pmm;
use crate::arch::x86_64::regs;
use crate::sync::IrqSpinLock;

bitflags! {
    /// Leaf permissions accepted by [`AddressSpace::map`] (PRESENT implied).
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub struct PageFlags: u64 {
        const WRITABLE = 1 << 1;
        const USER = 1 << 2;
        const WRITE_THROUGH = 1 << 3;
        const NO_CACHE = 1 << 4;
        const GLOBAL = 1 << 8;
        const NO_EXECUTE = 1 << 63;
    }
}

const PRESENT: u64 = 1;
const HUGE: u64 = 1 << 7;
const ADDR_MASK: u64 = 0x000f_ffff_ffff_f000;
const FLAG_MASK: u64 = PageFlags::all().bits();

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MapError {
    AlreadyMapped,
    NotMapped,
    OutOfMemory,
    /// The address is covered by a 2 MiB/1 GiB mapping (direct map).
    HugePage,
    /// A user address space was asked to touch the kernel half or vice versa.
    WrongHalf,
}

/// A 512-entry page table reached through the direct map.
fn table(frame: Frame) -> &'static mut [u64; 512] {
    // SAFETY: page-table frames are owned by an AddressSpace, which is only
    // used under its lock (or exclusively), so no aliasing &mut exists.
    unsafe { &mut *frame.as_mut_ptr() }
}

fn index(va: VirtAddr, level: u32) -> usize {
    ((va.as_u64() >> (12 + 9 * level)) & 0x1ff) as usize
}

/// A 4-level page-table hierarchy (one PML4).
pub struct AddressSpace {
    root: Frame,
    user: bool,
}

impl AddressSpace {
    pub fn root(&self) -> Frame {
        self.root
    }

    /// Creates a user address space sharing the kernel half of `kernel`.
    pub fn new_user(kernel: &AddressSpace) -> Result<Self, MapError> {
        let root = pmm::alloc_zeroed().ok_or(MapError::OutOfMemory)?;
        table(root)[256..].copy_from_slice(&table(kernel.root)[256..]);
        Ok(Self { root, user: true })
    }

    fn check_half(&self, page: Page) -> Result<(), MapError> {
        if page.is_user() == self.user { Ok(()) } else { Err(MapError::WrongHalf) }
    }

    /// Returns the leaf entry for `page`, optionally creating tables.
    fn leaf(&mut self, page: Page, create: bool) -> Result<&'static mut u64, MapError> {
        let va = page.addr();
        let mut t = self.root;
        for level in [3, 2, 1] {
            let e = &mut table(t)[index(va, level)];
            if *e & PRESENT == 0 {
                if !create {
                    return Err(MapError::NotMapped);
                }
                let new = pmm::alloc_zeroed().ok_or(MapError::OutOfMemory)?;
                // Intermediate entries are permissive; the leaf decides.
                let mut bits = new.addr().as_u64() | PRESENT | PageFlags::WRITABLE.bits();
                if page.is_user() {
                    bits |= PageFlags::USER.bits();
                }
                *e = bits;
            } else if *e & HUGE != 0 {
                return Err(MapError::HugePage);
            }
            t = Frame::new(PhysAddr::new(*e & ADDR_MASK));
        }
        Ok(&mut table(t)[index(va, 0)])
    }

    pub fn map(&mut self, page: Page, frame: Frame, flags: PageFlags) -> Result<(), MapError> {
        self.check_half(page)?;
        let e = self.leaf(page, true)?;
        if *e & PRESENT != 0 {
            return Err(MapError::AlreadyMapped);
        }
        *e = frame.addr().as_u64() | flags.bits() | PRESENT;
        Ok(())
    }

    /// Removes the mapping and returns the frame (the caller frees it if it
    /// owned it). The caller flushes the TLB.
    pub fn unmap(&mut self, page: Page) -> Result<Frame, MapError> {
        self.check_half(page)?;
        let e = self.leaf(page, false)?;
        if *e & PRESENT == 0 {
            return Err(MapError::NotMapped);
        }
        let frame = Frame::new(PhysAddr::new(*e & ADDR_MASK));
        *e = 0;
        Ok(frame)
    }

    pub fn protect(&mut self, page: Page, flags: PageFlags) -> Result<(), MapError> {
        self.check_half(page)?;
        let e = self.leaf(page, false)?;
        if *e & PRESENT == 0 {
            return Err(MapError::NotMapped);
        }
        *e = (*e & ADDR_MASK) | flags.bits() | PRESENT;
        Ok(())
    }

    /// Points a mapped page at `frame`, keeping its flags, and returns the
    /// old frame. One store: a concurrent access sees the old frame or the
    /// new one, never a missing page (unlike `unmap` then `map`). The caller
    /// flushes the TLB.
    pub fn remap(&mut self, page: Page, frame: Frame) -> Result<Frame, MapError> {
        self.check_half(page)?;
        let e = self.leaf(page, false)?;
        if *e & PRESENT == 0 {
            return Err(MapError::NotMapped);
        }
        let old = Frame::new(PhysAddr::new(*e & ADDR_MASK));
        *e = (*e & !ADDR_MASK) | frame.addr().as_u64();
        Ok(old)
    }

    /// Physical address and permissions behind `va` (handles huge pages).
    pub fn translate(&self, va: VirtAddr) -> Option<(PhysAddr, PageFlags)> {
        let mut t = self.root;
        for level in [3, 2, 1, 0] {
            let e = table(t)[index(va, level)];
            if e & PRESENT == 0 {
                return None;
            }
            let flags = PageFlags::from_bits_truncate(e & FLAG_MASK);
            if level == 0 || e & HUGE != 0 {
                let span = 1u64 << (12 + 9 * level);
                return Some((
                    PhysAddr::new((e & ADDR_MASK & !(span - 1)) + (va.as_u64() & (span - 1))),
                    flags,
                ));
            }
            t = Frame::new(PhysAddr::new(e & ADDR_MASK));
        }
        None
    }

    /// Frees every user page, every user page table and the PML4 itself.
    /// The space must not be active on any CPU.
    pub fn destroy_user(self) {
        assert!(self.user, "cannot destroy the kernel address space");
        fn free_level(t: Frame, level: u32) {
            for &e in table(t).iter() {
                if e & PRESENT == 0 {
                    continue;
                }
                let child = Frame::new(PhysAddr::new(e & ADDR_MASK));
                if level > 0 {
                    free_level(child, level - 1);
                }
                pmm::free(child);
            }
        }
        for &e in &table(self.root)[..256] {
            if e & PRESENT != 0 {
                let pdpt = Frame::new(PhysAddr::new(e & ADDR_MASK));
                free_level(pdpt, 2);
                pmm::free(pdpt);
            }
        }
        pmm::free(self.root);
    }

    /// Loads this address space into CR3.
    ///
    /// # Safety
    /// The kernel half must be intact (true for spaces built here).
    pub unsafe fn activate(&self) {
        // SAFETY: the kernel half is shared, so the running code stays mapped.
        unsafe { regs::write_cr3(self.root.addr().as_u64()) };
    }
}

/// The kernel address space (the loader's PML4, adopted and extended).
static KERNEL: IrqSpinLock<Option<AddressSpace>> = IrqSpinLock::new(None);
static KERNEL_ROOT: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);

/// Physical address of the kernel PML4 (CR3 for kernel threads).
pub fn kernel_root() -> u64 {
    KERNEL_ROOT.load(core::sync::atomic::Ordering::Relaxed)
}

/// Runs `f` with the kernel address space locked.
pub fn with_kernel<R>(f: impl FnOnce(&mut AddressSpace) -> R) -> R {
    f(KERNEL.lock().as_mut().expect("vmm not initialized"))
}

pub fn init() {
    let root = Frame::new(PhysAddr::new(regs::cr3() & ADDR_MASK));
    let space = AddressSpace { root, user: false };

    let pml4 = table(root);
    // Pre-allocate every kernel PDPT so the kernel half is shareable.
    for e in pml4[256..].iter_mut() {
        if *e & PRESENT == 0 {
            let f = pmm::alloc_zeroed().expect("vmm: out of memory for kernel PDPTs");
            *e = f.addr().as_u64() | PRESENT | PageFlags::WRITABLE.bits();
        }
    }
    // The direct map is data only: mark its 2 MiB leaves NX.
    let dm = Frame::new(PhysAddr::new(pml4[index(VirtAddr::new(DIRECT_MAP_BASE), 3)] & ADDR_MASK));
    for gib in 0..(DIRECT_MAP_SIZE >> 30) as usize {
        let pd = Frame::new(PhysAddr::new(table(dm)[gib] & ADDR_MASK));
        for e in table(pd).iter_mut() {
            *e |= PageFlags::NO_EXECUTE.bits();
        }
    }
    // SAFETY: same root; reload to flush the old translations.
    unsafe { space.activate() };
    KERNEL_ROOT.store(root.addr().as_u64(), core::sync::atomic::Ordering::Relaxed);
    *KERNEL.lock() = Some(space);
    log::info!("vmm: kernel PML4 {:#x}, kernel half pre-allocated, direct map NX", root.addr());
}

/// Flushes one page from the TLB of every CPU that may cache it.
pub fn flush(page: Page) {
    crate::arch::x86_64::tlb::shootdown(page);
}

/// Maps fresh zeroed frames over `[start, start + count pages)` in the
/// kernel half.
pub fn map_kernel_pages(start: Page, count: u64, flags: PageFlags) -> Result<(), MapError> {
    with_kernel(|k| {
        let mut page = start;
        for _ in 0..count {
            let frame = pmm::alloc_zeroed().ok_or(MapError::OutOfMemory)?;
            if let Err(e) = k.map(page, frame, flags) {
                pmm::free(frame);
                return Err(e);
            }
            page = page.next();
        }
        Ok(())
    })
}

/// Unmaps kernel pages and frees their frames.
pub fn unmap_kernel_pages(start: Page, count: u64) {
    let mut page = start;
    for _ in 0..count {
        if let Ok(frame) = with_kernel(|k| k.unmap(page)) {
            flush(page);
            pmm::free(frame);
        }
        page = page.next();
    }
}

static MMIO_NEXT: IrqSpinLock<u64> = IrqSpinLock::new(MMIO_BASE);

/// Maps `size` bytes of device memory at `phys` uncached into the MMIO
/// window and returns the virtual address of `phys`.
pub fn map_mmio(phys: PhysAddr, size: u64) -> Result<VirtAddr, MapError> {
    let first = phys.align_down(PAGE_SIZE);
    let pages = (phys.as_u64() + size - first.as_u64()).div_ceil(PAGE_SIZE);
    let base = {
        let mut next = MMIO_NEXT.lock();
        let base = *next;
        *next += pages * PAGE_SIZE;
        base
    };
    let flags = PageFlags::WRITABLE
        | PageFlags::NO_CACHE
        | PageFlags::WRITE_THROUGH
        | PageFlags::NO_EXECUTE;
    with_kernel(|k| {
        for i in 0..pages {
            let page = Page::new(VirtAddr::new(base + i * PAGE_SIZE));
            k.map(page, Frame::new(first.offset(i * PAGE_SIZE)), flags)?;
        }
        Ok(VirtAddr::new(base + (phys.as_u64() - first.as_u64())))
    })
}

/// Translates a kernel virtual address.
pub fn translate(va: VirtAddr) -> Option<(PhysAddr, PageFlags)> {
    with_kernel(|k| k.translate(va))
}

// ---------------------------------------------------------------- tests

const TEST_VA: u64 = 0xffff_9f00_0000_0000;

fn map_write_unmap() {
    let page = Page::new(VirtAddr::new(TEST_VA));
    let frame = pmm::alloc_zeroed().unwrap();
    crate::check_eq!(
        with_kernel(|k| k.map(page, frame, PageFlags::WRITABLE | PageFlags::NO_EXECUTE)),
        Ok(())
    );
    // SAFETY: just mapped, writable.
    unsafe { page.addr().as_mut_ptr::<u64>().write_volatile(0x5eed_f00d) };
    // SAFETY: the same frame through the direct map.
    crate::check_eq!(unsafe { frame.as_mut_ptr::<u64>().read_volatile() }, 0x5eed_f00d);
    let t = translate(page.addr().offset(8));
    crate::check_eq!(t.map(|(p, _)| p), Some(frame.addr().offset(8)));
    crate::check!(t.is_some_and(|(_, f)| f.contains(PageFlags::NO_EXECUTE | PageFlags::WRITABLE)));
    crate::check_eq!(
        with_kernel(|k| k.map(page, frame, PageFlags::empty())),
        Err(MapError::AlreadyMapped)
    );
    let other = pmm::alloc_zeroed().unwrap();
    crate::check_eq!(with_kernel(|k| k.remap(page, other)), Ok(frame));
    flush(page);
    let t = translate(page.addr());
    crate::check_eq!(t.map(|(p, _)| p), Some(other.addr()));
    crate::check!(t.is_some_and(|(_, f)| f.contains(PageFlags::NO_EXECUTE | PageFlags::WRITABLE)));
    crate::check_eq!(with_kernel(|k| k.remap(page, frame)), Ok(other));
    flush(page);
    pmm::free(other);
    crate::check_eq!(with_kernel(|k| k.unmap(page)), Ok(frame));
    flush(page);
    crate::check!(translate(page.addr()).is_none());
    crate::check_eq!(with_kernel(|k| k.unmap(page)), Err(MapError::NotMapped));
    crate::check_eq!(with_kernel(|k| k.remap(page, frame)), Err(MapError::NotMapped));
    pmm::free(frame);
}
crate::ktest!("vmm", map_write_unmap);

fn protect_changes_flags() {
    let page = Page::new(VirtAddr::new(TEST_VA + 0x1000));
    map_kernel_pages(page, 1, PageFlags::WRITABLE).unwrap();
    crate::check_eq!(with_kernel(|k| k.protect(page, PageFlags::NO_EXECUTE)), Ok(()));
    flush(page);
    let flags = translate(page.addr()).map(|(_, f)| f);
    crate::check!(
        flags
            .is_some_and(|f| !f.contains(PageFlags::WRITABLE) && f.contains(PageFlags::NO_EXECUTE))
    );
    unmap_kernel_pages(page, 1);
    crate::check!(translate(page.addr()).is_none());
}
crate::ktest!("vmm", protect_changes_flags);

fn kernel_layout() {
    let text = VirtAddr::new(kernel_layout as *const () as u64);
    crate::check!(translate(text).is_some_and(
        |(_, f)| !f.contains(PageFlags::NO_EXECUTE) && !f.contains(PageFlags::WRITABLE)
    ));
    let dm = translate(VirtAddr::new(DIRECT_MAP_BASE + 0x10_0000));
    crate::check_eq!(dm.map(|(p, _)| p), Some(PhysAddr::new(0x10_0000)));
    crate::check!(dm.is_some_and(|(_, f)| f.contains(PageFlags::NO_EXECUTE)));
    crate::check!(translate(VirtAddr::new(0x1000)).is_none()); // identity map gone
    let in_dm = Page::new(VirtAddr::new(DIRECT_MAP_BASE));
    crate::check_eq!(with_kernel(|k| k.unmap(in_dm)), Err(MapError::HugePage));
    crate::check_eq!(
        with_kernel(|k| k.map(
            Page::new(VirtAddr::new(0x40_0000)),
            Frame::from_index(0x100),
            PageFlags::empty()
        )),
        Err(MapError::WrongHalf)
    );
}
crate::ktest!("vmm", kernel_layout);

fn user_space_shares_kernel_half() {
    let (_, free_before) = pmm::stats();
    let mut us = with_kernel(|k| AddressSpace::new_user(k)).unwrap();
    let page = Page::new(VirtAddr::new(0x40_0000));
    let frame = pmm::alloc_zeroed().unwrap();
    crate::check_eq!(us.map(page, frame, PageFlags::USER | PageFlags::WRITABLE), Ok(()));
    crate::check_eq!(us.translate(page.addr()).map(|(p, _)| p), Some(frame.addr()));
    let text = VirtAddr::new(user_space_shares_kernel_half as *const () as u64);
    crate::check_eq!(us.translate(text), translate(text));
    crate::check_eq!(
        us.map(Page::new(VirtAddr::new(TEST_VA)), frame, PageFlags::empty()),
        Err(MapError::WrongHalf)
    );
    us.destroy_user();
    crate::check_eq!(pmm::stats().1, free_before);
}
crate::ktest!("vmm", user_space_shares_kernel_half);
