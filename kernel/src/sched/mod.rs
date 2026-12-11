//! Threads and scheduling.
//!
//! ```text
//! sched::spawn("name", || ...)   start a kernel thread
//! sched::yield_now()             give up the CPU
//! sched::sleep_ms(ms)            sleep (interruptible by kill)
//! sched::exit()                  end the current thread
//! ```

pub mod scheduler;
pub mod thread;
pub mod wait;

mod tests;

use alloc::sync::Arc;
use alloc::vec::Vec;

pub use scheduler::{wake, yield_now};
use thread::Thread;
pub use wait::{Interrupted, WaitQueue};

use crate::arch::x86_64::{cpu, percpu, time};

/// The running thread.
pub fn current() -> Arc<Thread> {
    let was = cpu::interrupts_enabled();
    cpu::disable_interrupts();
    // SAFETY: IF=0 while we look at this CPU's scheduler state.
    let t = unsafe { scheduler::cpu_sched() }.current.clone().expect("scheduler not running");
    if was {
        cpu::enable_interrupts();
    }
    t
}

/// Starts a kernel thread.
pub fn spawn(name: &str, f: impl FnOnce() + Send + 'static) -> Arc<Thread> {
    let t = Thread::new(name, false, alloc::boxed::Box::new(f))
        .expect("sched: out of memory for a thread");
    scheduler::enqueue(t.clone());
    t
}

/// Makes a thread built elsewhere (a user thread) runnable.
pub fn start(t: Arc<Thread>) {
    scheduler::enqueue(t);
}

/// Ends the current thread.
pub fn exit() -> ! {
    scheduler::exit_current(current())
}

/// Sleeps for at least `ms` milliseconds. Returns early with
/// [`Interrupted`] if the thread is killed.
pub fn sleep_ms(ms: u64) -> Result<(), Interrupted> {
    let me = current();
    let deadline = time::now_ns() + ms * 1_000_000;
    while time::now_ns() < deadline {
        if me.kill_pending() {
            return Err(Interrupted);
        }
        scheduler::sleep_until(&me, deadline);
    }
    if me.kill_pending() { Err(Interrupted) } else { Ok(()) }
}

static REAPER: WaitQueue = WaitQueue::new();
/// The reaper holds a batch it has taken off the zombie list.
static REAPING: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);

/// Waits (up to a second) until every dead thread has been freed, so
/// tests that count free frames see a quiet system. Returns false if dead
/// threads were still waiting for the reaper at the deadline.
pub fn quiesce() -> bool {
    let deadline = time::now_ms() + 1000;
    let busy = || {
        !scheduler::RQ.lock().zombies.is_empty()
            || REAPING.load(core::sync::atomic::Ordering::Acquire)
    };
    while busy() && time::now_ms() < deadline {
        let _ = sleep_ms(1);
    }
    !busy()
}

pub(crate) fn reaper_wakeup() {
    REAPER.wake_all();
}

/// Frees dead threads (their stacks) in thread context, never from an
/// interrupt handler.
fn reaper() {
    loop {
        let mut dead: Vec<Arc<Thread>> = Vec::new();
        REAPER.wait_until(|| {
            let mut rq = scheduler::RQ.lock();
            // Only threads whose stacks are no longer in use.
            let (gone, keep): (Vec<_>, Vec<_>) = rq
                .zombies
                .drain(..)
                .partition(|t| !t.on_cpu.load(core::sync::atomic::Ordering::Acquire));
            rq.zombies = keep;
            dead = gone;
            if !dead.is_empty() {
                REAPING.store(true, core::sync::atomic::Ordering::Release);
            }
            !dead.is_empty()
        });
        drop(dead);
        REAPING.store(false, core::sync::atomic::Ordering::Release);
    }
}

fn idle_loop() {
    loop {
        if scheduler::ready_count() > 0 {
            yield_now();
        }
        // `sti; hlt` is atomic with respect to interrupts arriving in between.
        // SAFETY: just waits for the next interrupt.
        unsafe { core::arch::asm!("sti", "hlt", options(nomem, nostack)) };
    }
}

/// Makes the running code (the boot path) the first thread on this CPU,
/// gives the CPU an idle thread, and starts the reaper.
pub fn init_cpu(boot_thread_name: &str) {
    let idle = Thread::new("idle", true, alloc::boxed::Box::new(idle_loop)).expect("idle thread");
    let me = Thread::adopt_current(boot_thread_name);
    cpu::disable_interrupts();
    // SAFETY: IF=0; this CPU's scheduler state is ours.
    let s = unsafe { scheduler::cpu_sched() };
    s.idle = Some(idle);
    s.current = Some(me);
    s.slice = 10;
    let _ = percpu::this();
}

/// BSP-only part of bring-up.
pub fn init() {
    init_cpu("main");
    spawn("reaper", reaper);
    log::info!("sched: round-robin scheduler running");
}
