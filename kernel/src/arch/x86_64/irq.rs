//! Hardware interrupt (vector >= 32) dispatch.

use core::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

use super::interrupts::TrapFrame;
use super::{lapic, vectors};

pub type Handler = fn(&mut TrapFrame);

/// Registered handlers as `fn` pointers (0 = none). Atomics so interrupt
/// context can read them without a lock.
static HANDLERS: [AtomicUsize; 256] = [const { AtomicUsize::new(0) }; 256];

/// Timer interrupts taken (all CPUs). Not a clock: use `time`.
pub static TIMER_TICKS: AtomicU64 = AtomicU64::new(0);

/// Installs `handler` for `vector`. Panics if the vector is taken.
pub fn register(vector: u8, handler: Handler) {
    assert!(vector >= 32, "vector {vector} is an exception");
    let prev = HANDLERS[vector as usize].swap(handler as usize, Ordering::AcqRel);
    assert!(prev == 0, "vector {vector:#x} already has a handler");
}

/// Handles a hardware interrupt; returns the frame to resume (a different
/// one when the scheduler switched threads).
pub(super) fn dispatch(vector: u8, f: &mut TrapFrame) -> *mut TrapFrame {
    let frame: *mut TrapFrame = f;
    match vector {
        vectors::SPURIOUS => return frame, // no EOI for spurious interrupts
        vectors::YIELD => return crate::sched::scheduler::on_yield(frame),
        vectors::TIMER => {
            TIMER_TICKS.fetch_add(1, Ordering::Relaxed);
            // EOI first: the switch below may not come back here for a while.
            lapic::eoi();
            return crate::sched::scheduler::on_timer(frame);
        }
        _ => {}
    }
    let h = HANDLERS[vector as usize].load(Ordering::Acquire);
    if h != 0 {
        // SAFETY: only `register` stores into HANDLERS, always a `Handler`.
        let handler: Handler = unsafe { core::mem::transmute::<usize, Handler>(h) };
        handler(f);
    } else {
        log::warn!("irq: unexpected vector {vector:#x}");
    }
    lapic::eoi();
    frame
}

/// Each CPU's timer runs at ~1 kHz (ticks are per CPU; summing them is
/// not a clock, which was the reference's M18 bug).
fn timer_ticks() {
    use super::percpu;
    let snapshot =
        || percpu::all().map(|c| c.ticks.load(Ordering::Relaxed)).collect::<alloc::vec::Vec<_>>();
    let before = snapshot();
    crate::sched::sleep_ms(50).unwrap();
    let after = snapshot();
    for (a, b) in after.iter().zip(&before) {
        let n = a - b;
        // ~50 ticks; generous bounds for TCG and loaded hosts.
        crate::check!((15..=200).contains(&n));
        if !(15..=200).contains(&n) {
            crate::kprintln!("ktest:   {n} ticks in 50 ms");
        }
    }
}
crate::ktest!("timer", timer_ticks);
