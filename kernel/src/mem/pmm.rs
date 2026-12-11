//! Physical memory manager: one bit per 4 KiB frame (1 = in use).
//!
//! Covers physical memory below the direct-map limit (64 GiB), like the
//! reference. Memory the firmware and loader used is reclaimed except for
//! the OS-typed regions the loader created (kernel image, page tables,
//! BootInfo/memory map) and ACPI tables. Everything below 1 MiB stays
//! reserved (real-mode IVT/BDA/EBDA, and the SMP trampoline at 0x8000).

use bootinfo::{DIRECT_MAP_SIZE, memtype};

use super::addr::{Frame, PAGE_SIZE, PhysAddr};
use crate::boot;
use crate::sync::IrqSpinLock;

const LOW_RESERVED: u64 = 1 << 20;

struct Bitmap {
    words: &'static mut [u64],
    frames: u64,
    free: u64,
    total_usable: u64,
    /// Word index to start searching from (next-fit).
    hint: usize,
}

impl Bitmap {
    fn is_used(&self, i: u64) -> bool {
        self.words[(i / 64) as usize] & (1 << (i % 64)) != 0
    }
    fn set_used(&mut self, i: u64) {
        self.words[(i / 64) as usize] |= 1 << (i % 64);
    }
    fn set_free(&mut self, i: u64) {
        self.words[(i / 64) as usize] &= !(1 << (i % 64));
    }

    fn alloc(&mut self) -> Option<Frame> {
        let n = self.words.len();
        for k in 0..n {
            let w = (self.hint + k) % n;
            let word = self.words[w];
            if word != u64::MAX {
                let bit = (!word).trailing_zeros() as u64;
                let i = w as u64 * 64 + bit;
                if i >= self.frames {
                    continue;
                }
                self.set_used(i);
                self.free -= 1;
                self.hint = w;
                return Some(Frame::from_index(i));
            }
        }
        None
    }

    /// First-fit run of `count` free frames starting at a multiple of
    /// `align_frames`, below `limit_frames`.
    fn alloc_contiguous(
        &mut self,
        count: u64,
        align_frames: u64,
        limit_frames: u64,
    ) -> Option<Frame> {
        let end = self.frames.min(limit_frames);
        let mut start = align_frames.max(1);
        start = start.next_multiple_of(align_frames.max(1));
        while start + count <= end {
            match (start..start + count).find(|&i| self.is_used(i)) {
                None => {
                    (start..start + count).for_each(|i| self.set_used(i));
                    self.free -= count;
                    return Some(Frame::from_index(start));
                }
                Some(used) => start = (used + 1).next_multiple_of(align_frames.max(1)),
            }
        }
        None
    }
}

static PMM: IrqSpinLock<Option<Bitmap>> = IrqSpinLock::new(None);

fn reclaimable(ty: u32) -> bool {
    matches!(
        ty,
        memtype::CONVENTIONAL
            | memtype::BOOT_SERVICES_CODE
            | memtype::BOOT_SERVICES_DATA
            | memtype::LOADER_CODE
            | memtype::LOADER_DATA
    )
}

/// Builds the bitmap from the UEFI memory map. The bitmap itself is carved
/// out of the first conventional region large enough to hold it.
pub fn init() {
    let top = boot::memory_map()
        .filter(|d| reclaimable(d.ty))
        .map(|d| d.physical_start + d.number_of_pages * PAGE_SIZE)
        .max()
        .unwrap_or(0)
        .min(DIRECT_MAP_SIZE);
    let frames = top / PAGE_SIZE;
    let words = frames.div_ceil(64) as usize;
    let bytes = (words * 8) as u64;

    let home = boot::memory_map()
        .find(|d| {
            d.ty == memtype::CONVENTIONAL
                && d.physical_start >= LOW_RESERVED
                && d.number_of_pages * PAGE_SIZE >= bytes
                && d.physical_start + bytes <= DIRECT_MAP_SIZE
        })
        .expect("pmm: no region can hold the frame bitmap");
    let home_start = home.physical_start;

    // SAFETY: `home` is conventional memory nobody else owns yet; the direct
    // map covers it, and the slice is handed to the PMM forever.
    let words: &'static mut [u64] = unsafe {
        core::slice::from_raw_parts_mut(PhysAddr::new(home_start).to_virt().as_mut_ptr(), words)
    };
    words.fill(u64::MAX);
    let mut bm = Bitmap { words, frames, free: 0, total_usable: 0, hint: 0 };

    for d in boot::memory_map().filter(|d| reclaimable(d.ty)) {
        for i in 0..d.number_of_pages {
            let addr = d.physical_start + i * PAGE_SIZE;
            if addr >= LOW_RESERVED && addr < top {
                let f = addr / PAGE_SIZE;
                if bm.is_used(f) {
                    bm.set_free(f);
                    bm.free += 1;
                }
            }
        }
    }
    // The bitmap's own frames.
    for f in home_start / PAGE_SIZE..(home_start + bytes).div_ceil(PAGE_SIZE) {
        if !bm.is_used(f) {
            bm.set_used(f);
            bm.free -= 1;
        }
    }
    bm.total_usable = bm.free;
    log::info!(
        "pmm: {} MiB usable, {} frames tracked, bitmap {} KiB at {home_start:#x}",
        (bm.free * PAGE_SIZE) >> 20,
        frames,
        bytes.div_ceil(1024)
    );
    *PMM.lock() = Some(bm);
}

fn with<R>(f: impl FnOnce(&mut Bitmap) -> R) -> R {
    f(PMM.lock().as_mut().expect("pmm not initialized"))
}

/// Allocates one frame. Its contents are undefined.
pub fn alloc() -> Option<Frame> {
    with(Bitmap::alloc)
}

/// Allocates one zero-filled frame.
pub fn alloc_zeroed() -> Option<Frame> {
    let f = alloc()?;
    // SAFETY: we own the frame; the direct map covers it.
    unsafe { core::ptr::write_bytes(f.as_mut_ptr::<u8>(), 0, PAGE_SIZE as usize) };
    Some(f)
}

/// Allocates `count` physically contiguous frames aligned to `align` bytes
/// and below `limit` (for DMA buffers that devices address directly).
pub fn alloc_contiguous(count: u64, align: u64, limit: u64) -> Option<Frame> {
    with(|b| b.alloc_contiguous(count, (align / PAGE_SIZE).max(1), limit / PAGE_SIZE))
}

/// Returns a frame. Panics on a double free (a kernel bug).
pub fn free(frame: Frame) {
    with(|b| {
        let i = frame.index();
        assert!(i < b.frames && b.is_used(i), "pmm: double free of {:?}", frame.addr());
        b.set_free(i);
        b.free += 1;
    })
}

/// Frees `count` contiguous frames starting at `first`.
pub fn free_contiguous(first: Frame, count: u64) {
    for i in 0..count {
        free(Frame::from_index(first.index() + i));
    }
}

/// (total usable, currently free) in bytes, for `meminfo`.
pub fn stats() -> (u64, u64) {
    with(|b| (b.total_usable * PAGE_SIZE, b.free * PAGE_SIZE))
}

fn alloc_free_roundtrip() {
    let (_, before) = stats();
    let a = alloc().unwrap();
    let b = alloc().unwrap();
    crate::check!(a != b);
    crate::check!(a.addr().as_u64() >= LOW_RESERVED);
    crate::check_eq!(stats().1, before - 2 * PAGE_SIZE);
    free(a);
    free(b);
    crate::check_eq!(stats().1, before);
}
crate::ktest!("pmm", alloc_free_roundtrip);

fn zeroed_and_distinct() {
    let frames: [Frame; 16] = core::array::from_fn(|_| alloc_zeroed().unwrap());
    for (i, f) in frames.iter().enumerate() {
        // SAFETY: we own the frame.
        let page = unsafe { core::slice::from_raw_parts(f.as_mut_ptr::<u8>(), 4096) };
        crate::check!(page.iter().all(|&b| b == 0));
        crate::check!(frames[i + 1..].iter().all(|g| g != f));
    }
    frames.into_iter().for_each(free);
}
crate::ktest!("pmm", zeroed_and_distinct);

fn contiguous_run() {
    let (_, before) = stats();
    let run = alloc_contiguous(8, 0x8000, 4 << 30).unwrap();
    crate::check!(run.addr().is_aligned(0x8000));
    crate::check!(run.addr().as_u64() + 8 * PAGE_SIZE <= 4 << 30);
    crate::check_eq!(stats().1, before - 8 * PAGE_SIZE);
    free_contiguous(run, 8);
    crate::check_eq!(stats().1, before);
}
crate::ktest!("pmm", contiguous_run);
