//! Kernel stacks for threads: each lives in its own slot of the stack region
//! with an unmapped guard page below it, so an overflow faults (and is
//! reported through the double-fault IST) instead of corrupting memory.

use alloc::vec::Vec;

use super::addr::{PAGE_SIZE, Page, VirtAddr};
use super::vmm::{self, PageFlags};
use crate::sync::IrqSpinLock;

pub const KSTACK_REGION: u64 = 0xffff_9800_0000_0000;
pub const KSTACK_SIZE: u64 = 64 * 1024;
const SLOT_SIZE: u64 = KSTACK_SIZE + PAGE_SIZE; // guard page + stack
const MAX_SLOTS: u64 = 1 << 20;

struct Slots {
    next: u64,
    free: Vec<u64>,
}

static SLOTS: IrqSpinLock<Slots> = IrqSpinLock::new(Slots { next: 0, free: Vec::new() });

/// An owned, mapped kernel stack. Dropping it unmaps the pages.
pub struct KernelStack {
    slot: u64,
}

impl KernelStack {
    pub fn new() -> Option<Self> {
        let slot = {
            let mut s = SLOTS.lock();
            match s.free.pop() {
                Some(slot) => slot,
                None if s.next < MAX_SLOTS => {
                    s.next += 1;
                    s.next - 1
                }
                None => return None,
            }
        };
        let stack = Self { slot };
        let flags = PageFlags::WRITABLE | PageFlags::NO_EXECUTE | PageFlags::GLOBAL;
        if vmm::map_kernel_pages(Page::new(stack.bottom()), KSTACK_SIZE / PAGE_SIZE, flags).is_err()
        {
            // Unmaps whatever got mapped and returns the slot.
            drop(stack);
            return None;
        }
        Some(stack)
    }

    pub fn guard_page(&self) -> VirtAddr {
        VirtAddr::new(KSTACK_REGION + self.slot * SLOT_SIZE)
    }
    pub fn bottom(&self) -> VirtAddr {
        self.guard_page().offset(PAGE_SIZE)
    }
    /// Initial stack pointer (16-byte aligned).
    pub fn top(&self) -> VirtAddr {
        self.bottom().offset(KSTACK_SIZE)
    }
}

impl Drop for KernelStack {
    fn drop(&mut self) {
        vmm::unmap_kernel_pages(Page::new(self.bottom()), KSTACK_SIZE / PAGE_SIZE);
        SLOTS.lock().free.push(self.slot);
    }
}

fn stacks_are_guarded() {
    let a = KernelStack::new().unwrap();
    let b = KernelStack::new().unwrap();
    crate::check!(vmm::translate(a.guard_page()).is_none());
    crate::check!(vmm::translate(a.bottom()).is_some());
    crate::check!(vmm::translate(a.top().offset(u64::MAX)).is_some());
    crate::check!(
        a.top().as_u64() <= b.guard_page().as_u64() || b.top().as_u64() <= a.guard_page().as_u64()
    );
    // SAFETY: the top word of a freshly mapped stack is ours to use.
    unsafe { a.top().offset(-8i64 as u64).as_mut_ptr::<u64>().write(1) };
    let bottom = a.bottom();
    drop(a);
    crate::check!(vmm::translate(bottom).is_none());
}
crate::ktest!("kstack", stacks_are_guarded);
