//! Deliberate crashes, selected with `crash=<name>` on the command line, to
//! prove that fatal faults are caught and reported (used by `cargo xtask test`).

use log::info;

pub fn run(which: &str) {
    info!("crashtest: {which}");
    match which {
        "stack-overflow" => {
            recurse(0);
        }
        "page-fault" => {
            // SAFETY: deliberately invalid; this is the test.
            unsafe { core::ptr::read_volatile(0x0dea_d000_0000 as *const u64) };
        }
        "panic" => panic!("crashtest panic"),
        "kstack-guard" => {
            let stack = crate::mem::kstack::KernelStack::new().expect("kstack");
            info!("crashtest: writing to guard page {:#x}", stack.guard_page());
            // SAFETY: deliberately invalid; this is the test.
            unsafe { stack.guard_page().offset(0xff8).as_mut_ptr::<u64>().write_volatile(1) };
        }
        "heap-overrun" => {
            let v: alloc::vec::Vec<u8> = alloc::vec![0; 8192];
            // SAFETY: deliberately one page past a large heap allocation.
            unsafe { v.as_ptr().add(8192).cast_mut().write_volatile(1) };
        }
        other => log::warn!("crashtest: unknown test {other}"),
    }
}

#[inline(never)]
#[allow(unconditional_recursion)] // overflowing the stack is the point
fn recurse(depth: u64) -> u64 {
    let pad = [depth; 64];
    core::hint::black_box(&pad);
    recurse(depth + 1) + pad[3]
}
