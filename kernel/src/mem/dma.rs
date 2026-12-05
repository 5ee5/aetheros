//! Physically contiguous, zeroed buffers below 4 GiB for device DMA.
//! x86 DMA is cache-coherent, so the direct-map view is used as is.

use super::addr::{Frame, PAGE_SIZE};
use super::pmm;

pub struct DmaBuffer {
    first: Frame,
    pages: u64,
}

impl DmaBuffer {
    pub fn new(bytes: usize) -> Option<Self> {
        let pages = (bytes as u64).div_ceil(PAGE_SIZE).max(1);
        let first = pmm::alloc_contiguous(pages, PAGE_SIZE, 4 << 30)?;
        let b = Self { first, pages };
        b.as_mut_slice().fill(0);
        Some(b)
    }

    pub fn phys(&self) -> u64 {
        self.first.addr().as_u64()
    }

    pub fn len(&self) -> usize {
        (self.pages * PAGE_SIZE) as usize
    }

    #[allow(clippy::mut_from_ref)]
    pub fn as_mut_slice(&self) -> &mut [u8] {
        // SAFETY: the frames are ours and direct mapped; callers serialize
        // access (each buffer belongs to one device under its lock).
        unsafe { core::slice::from_raw_parts_mut(self.first.as_mut_ptr::<u8>(), self.len()) }
    }

    pub fn ptr<T>(&self, offset: usize) -> *mut T {
        assert!(offset + size_of::<T>() <= self.len());
        // SAFETY: in bounds, per the assert.
        unsafe { self.first.as_mut_ptr::<u8>().add(offset).cast() }
    }
}

impl Drop for DmaBuffer {
    fn drop(&mut self) {
        pmm::free_contiguous(self.first, self.pages);
    }
}
