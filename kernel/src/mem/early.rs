//! Page-table edits needed before the VMM exists: dropping the loader's
//! identity map and unmapping guard pages in the kernel image.

use crate::arch::x86_64::regs;
use crate::mem::addr::{PhysAddr, VirtAddr};

const PRESENT: u64 = 1;
const HUGE: u64 = 1 << 7;
const ADDR_MASK: u64 = 0x000f_ffff_ffff_f000;

fn table(phys: u64) -> &'static mut [u64; 512] {
    // SAFETY: page-table pages are below 64 GiB and therefore direct mapped;
    // the caller runs before any other CPU or thread touches paging.
    unsafe { &mut *PhysAddr::new(phys & ADDR_MASK).to_virt().as_mut_ptr() }
}

/// Removes the low-half identity map the loader left for its own jump.
/// Everything the kernel uses is reached through the higher half from here on.
pub fn drop_identity_map() {
    let pml4 = table(regs::cr3());
    pml4[..256].fill(0);
    // SAFETY: reloading the same CR3 just flushes the stale translations.
    unsafe { regs::write_cr3(regs::cr3()) };
}

/// Unmaps one 4 KiB kernel-image page (used for guard pages). Panics if the
/// page is not mapped with a 4 KiB leaf.
pub fn unmap_kernel_page(va: VirtAddr) {
    assert!(va.is_aligned(4096));
    let a = va.as_u64();
    let idx = |shift: u32| ((a >> shift) & 0x1ff) as usize;
    let mut t = table(regs::cr3());
    for shift in [39, 30, 21] {
        let e = t[idx(shift)];
        assert!(e & PRESENT != 0 && e & HUGE == 0, "guard page {va:?} not 4K-mapped");
        t = table(e);
    }
    t[idx(12)] = 0;
    regs::invlpg(a);
}
