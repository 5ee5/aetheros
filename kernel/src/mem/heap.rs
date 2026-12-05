//! Kernel heap at `HEAP_BASE`, backing Rust's `alloc`.
//!
//! - Small allocations (<= 2 KiB) come from power-of-two size classes. Each
//!   class carves 4 KiB pages into equal blocks, so every block is aligned
//!   to its size; this fixes the reference heap's 8-byte alignment.
//! - Large allocations get their own run of pages followed by an unmapped
//!   gap, so overruns fault instead of corrupting a neighbour. Freeing
//!   unmaps the pages and returns the frames.
//!
//! Virtual space is handed out by a bump pointer and never reused; the
//! region is 8 TiB, which a hobby kernel will not exhaust.

use core::alloc::{GlobalAlloc, Layout};
use core::ptr::{self, NonNull};

use bootinfo::HEAP_BASE;

use super::addr::{PAGE_SIZE, Page, VirtAddr};
use super::vmm::{self, PageFlags};
use crate::sync::IrqSpinLock;

const HEAP_END: u64 = HEAP_BASE + (8 << 40);
const MIN_CLASS: usize = 16;
const MAX_CLASS: usize = 2048;
const CLASSES: usize = 8; // 16, 32, ..., 2048

struct FreeBlock {
    next: Option<NonNull<FreeBlock>>,
}

struct Heap {
    free: [Option<NonNull<FreeBlock>>; CLASSES],
    next_va: u64,
    mapped_pages: u64,
}

// SAFETY: the raw pointers only reference heap memory owned by `Heap`.
unsafe impl Send for Heap {}

fn class_of(layout: Layout) -> Option<usize> {
    let size = layout.size().max(layout.align()).max(MIN_CLASS).next_power_of_two();
    (size <= MAX_CLASS).then(|| (size.trailing_zeros() - MIN_CLASS.trailing_zeros()) as usize)
}

impl Heap {
    /// Reserves and maps `pages` pages (plus an unmapped gap of `gap` pages
    /// after them) aligned to `align`.
    fn grow(&mut self, pages: u64, gap: u64, align: u64) -> Option<u64> {
        let start = self.next_va.next_multiple_of(align.max(PAGE_SIZE));
        let end = start + (pages + gap) * PAGE_SIZE;
        if end > HEAP_END {
            return None;
        }
        let flags = PageFlags::WRITABLE | PageFlags::NO_EXECUTE | PageFlags::GLOBAL;
        vmm::map_kernel_pages(Page::new(VirtAddr::new(start)), pages, flags).ok()?;
        self.next_va = end;
        self.mapped_pages += pages;
        Some(start)
    }

    fn alloc_small(&mut self, class: usize) -> *mut u8 {
        if self.free[class].is_none() {
            let size = MIN_CLASS << class;
            let Some(page) = self.grow(1, 0, PAGE_SIZE) else { return ptr::null_mut() };
            // Push blocks in reverse so allocation walks the page upward.
            for off in (0..PAGE_SIZE as usize).step_by(size).rev() {
                let block = (page as usize + off) as *mut FreeBlock;
                // SAFETY: freshly mapped heap page, suitably aligned.
                unsafe { block.write(FreeBlock { next: self.free[class] }) };
                self.free[class] = NonNull::new(block);
            }
        }
        let block = self.free[class].take().unwrap();
        // SAFETY: free-list entries point at valid, unused blocks.
        self.free[class] = unsafe { block.as_ref().next };
        block.as_ptr().cast()
    }

    fn free_small(&mut self, ptr: *mut u8, class: usize) {
        let block = ptr.cast::<FreeBlock>();
        // SAFETY: `ptr` was allocated from this class and is no longer used.
        unsafe { block.write(FreeBlock { next: self.free[class] }) };
        self.free[class] = NonNull::new(block);
    }
}

pub struct KernelHeap(IrqSpinLock<Heap>);

#[global_allocator]
static HEAP: KernelHeap = KernelHeap(IrqSpinLock::new(Heap {
    free: [None; CLASSES],
    next_va: HEAP_BASE,
    mapped_pages: 0,
}));

// SAFETY: blocks are disjoint and aligned per `Layout`; see module docs.
unsafe impl GlobalAlloc for KernelHeap {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let mut heap = self.0.lock();
        match class_of(layout) {
            Some(class) => heap.alloc_small(class),
            None => {
                let pages = (layout.size() as u64).div_ceil(PAGE_SIZE);
                heap.grow(pages, 1, layout.align() as u64)
                    .map_or(ptr::null_mut(), |va| va as *mut u8)
            }
        }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        match class_of(layout) {
            Some(class) => self.0.lock().free_small(ptr, class),
            None => {
                let pages = (layout.size() as u64).div_ceil(PAGE_SIZE);
                vmm::unmap_kernel_pages(Page::new(VirtAddr::new(ptr as u64)), pages);
                self.0.lock().mapped_pages -= pages;
            }
        }
    }
}

/// Bytes of memory currently mapped for the heap.
pub fn mapped_bytes() -> u64 {
    HEAP.0.lock().mapped_pages * PAGE_SIZE
}

// ---------------------------------------------------------------- tests

use alloc::boxed::Box;
use alloc::collections::BTreeMap;
use alloc::vec::Vec;

fn collections_work() {
    let v: Vec<u64> = (0..10_000).collect();
    crate::check_eq!(v.iter().sum::<u64>(), 49_995_000);
    let b = Box::new([7u8; 300]);
    crate::check!(b.iter().all(|&x| x == 7));
    let mut m = BTreeMap::new();
    for i in 0..500u32 {
        m.insert(i * 7 % 501, i);
    }
    crate::check_eq!(m.len(), 500);
    let s = alloc::format!("{}-{}", "heap", 42);
    crate::check_eq!(s.as_str(), "heap-42");
}
crate::ktest!("heap", collections_work);

fn alignment_respected() {
    for align in [8usize, 16, 64, 512, 4096, 8192] {
        for size in [1usize, 24, 100, 3000, 9000] {
            let layout = Layout::from_size_align(size, align).unwrap();
            // SAFETY: valid non-zero layout; freed right away.
            unsafe {
                let p = alloc::alloc::alloc(layout);
                crate::check!(!p.is_null() && (p as usize).is_multiple_of(align));
                p.write_bytes(0xa5, size);
                alloc::alloc::dealloc(p, layout);
            }
        }
    }
}
crate::ktest!("heap", alignment_respected);

fn reuse_and_large_free() {
    let a = Box::new(1u64);
    let pa = &*a as *const u64;
    drop(a);
    let b = Box::new(2u64);
    crate::check_eq!(&*b as *const u64, pa); // LIFO reuse of the size class
    let before = mapped_bytes();
    let big: Vec<u8> = alloc::vec![1; 1 << 20];
    crate::check!(mapped_bytes() >= before + (1 << 20));
    crate::check!(big.iter().all(|&x| x == 1));
    drop(big);
    crate::check_eq!(mapped_bytes(), before);
}
crate::ktest!("heap", reuse_and_large_free);
