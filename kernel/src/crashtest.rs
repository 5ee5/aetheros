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
