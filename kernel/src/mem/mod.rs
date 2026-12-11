//! Memory management.
pub mod addr;
pub mod dma;
pub mod early;
pub mod heap;
pub mod kstack;
pub mod pmm;
pub mod uaccess;
pub mod vmm;

/// Brings up the PMM, adopts the loader's page tables, and makes `alloc`
/// usable.
pub fn init() {
    pmm::init();
    vmm::init();
}
