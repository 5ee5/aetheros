//! The scheduler: one global round-robin run queue shared by all CPUs.
//!
//! Context switches happen only inside the timer (0x20) and yield (0x22)
//! interrupt handlers. Both receive the interrupted thread's [`TrapFrame`];
//! `schedule` stores that frame's address in the outgoing thread and returns
//! the incoming thread's saved frame, which `isr_common` then resumes.
//!
//! Invariants (all state changes happen under `RQ`):
//! - a thread is in the run queue only while `Ready`;
//! - `Dead` is terminal;
//! - a thread with `on_cpu` set is never picked by another CPU. `on_cpu` is
//!   cleared by [`finish_switch`] only after the CPU left the thread's stack.

use alloc::collections::VecDeque;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::Ordering;

use super::thread::{State, Thread};
use crate::arch::x86_64::interrupts::TrapFrame;
use crate::arch::x86_64::percpu::{self, CpuSched};
use crate::arch::x86_64::{regs, time, vectors};
use crate::sync::{IrqSpinLock, IrqSpinLockGuard};

/// Timer ticks (ms) a thread may run before being preempted.
const TIME_SLICE: u32 = 10;

pub(super) struct RunQueue {
    ready: VecDeque<Arc<Thread>>,
    /// Sleeping threads (deadline in `sleep_until`).
    sleepers: Vec<Arc<Thread>>,
    /// Dead threads waiting for the reaper to free their stacks.
    pub(super) zombies: Vec<Arc<Thread>>,
}

pub(super) static RQ: IrqSpinLock<RunQueue> = IrqSpinLock::new(RunQueue {
    ready: VecDeque::new(),
    sleepers: Vec::new(),
    zombies: Vec::new(),
});

/// This CPU's scheduler state.
///
/// # Safety
/// Interrupts must be disabled, and the reference must not outlive that.
pub(super) unsafe fn cpu_sched() -> &'static mut CpuSched {
    // SAFETY: only this CPU touches its CpuSched, with IF=0 (caller).
    unsafe { &mut *percpu::this().sched.get() }
}

pub(super) fn enqueue(t: Arc<Thread>) {
    let mut rq = RQ.lock();
    t.set_state(State::Ready);
    rq.ready.push_back(t);
}

/// Makes a blocked thread runnable. No-op for any other state.
pub fn wake(t: &Arc<Thread>) {
    let mut rq = RQ.lock();
    wake_locked(&mut rq, t);
}

fn wake_locked(rq: &mut RunQueue, t: &Arc<Thread>) {
    if t.state() == State::Blocked {
        t.sleep_until.store(0, Ordering::Relaxed);
        rq.sleepers.retain(|s| !Arc::ptr_eq(s, t));
        t.set_state(State::Ready);
        rq.ready.push_back(t.clone());
    }
}

/// Wakes `t` from any interruptible wait so it notices `kill_pending`.
pub(super) fn interrupt(t: &Arc<Thread>) {
    wake(t);
}

/// Marks the current thread blocked, drops `guard` (the lock protecting the
/// condition it waits for), and switches away. Returns once woken.
///
/// An `interruptible` wait returns at once if a kill is pending. The check
/// is made under the run-queue lock, which [`Thread::kill`] takes to wake
/// us: a kill that lands after the caller last looked either is seen here
/// or finds us Blocked and wakes us.
pub(super) fn block_current<T>(
    me: &Arc<Thread>,
    guard: IrqSpinLockGuard<'_, T>,
    interruptible: bool,
) {
    {
        let _rq = RQ.lock();
        if interruptible && me.kill_pending() {
            return;
        }
        me.set_state(State::Blocked);
    }
    // A wakeup between here and the yield makes us Ready again (and queues
    // us); the yield then simply switches away and back.
    drop(guard);
    yield_now();
}

/// Like [`block_current`], but also wakes at `deadline_ns`.
pub(super) fn block_current_until<T>(
    me: &Arc<Thread>,
    guard: IrqSpinLockGuard<'_, T>,
    deadline_ns: u64,
    interruptible: bool,
) {
    {
        let mut rq = RQ.lock();
        if interruptible && me.kill_pending() {
            return;
        }
        me.set_state(State::Blocked);
        me.sleep_until.store(deadline_ns, Ordering::Relaxed);
        rq.sleepers.push(me.clone());
    }
    drop(guard);
    yield_now();
}

/// Sleeps the current thread until `deadline_ns` or until it is killed.
pub(super) fn sleep_until(me: &Arc<Thread>, deadline_ns: u64) {
    {
        let mut rq = RQ.lock();
        if me.kill_pending() {
            return;
        }
        me.sleep_until.store(deadline_ns, Ordering::Relaxed);
        me.set_state(State::Blocked);
        rq.sleepers.push(me.clone());
    }
    yield_now();
}

/// Marks the current thread dead and switches away for good.
pub(super) fn exit_current(me: Arc<Thread>) -> ! {
    {
        let mut rq = RQ.lock();
        me.set_state(State::Dead);
        rq.zombies.push(me.clone());
    }
    me.exited.wake_all();
    super::reaper_wakeup();
    drop(me);
    yield_now();
    unreachable!("dead thread rescheduled");
}

/// Triggers a reschedule through the yield vector.
pub fn yield_now() {
    // SAFETY: vector 0x22 is our yield gate; `int` works with IF=0 too.
    unsafe { core::arch::asm!("int {v}", v = const vectors::YIELD) };
}

/// Moves expired sleepers to the run queue.
fn wake_sleepers(rq: &mut RunQueue) {
    if rq.sleepers.is_empty() {
        return;
    }
    let now = time::now_ns();
    let mut i = 0;
    while i < rq.sleepers.len() {
        let t = &rq.sleepers[i];
        if t.sleep_until.load(Ordering::Relaxed) <= now {
            let t = rq.sleepers.swap_remove(i);
            wake_locked(rq, &t);
        } else {
            i += 1;
        }
    }
}

/// Timer tick on this CPU.
pub(crate) fn on_timer(frame: *mut TrapFrame) -> *mut TrapFrame {
    let cpu = percpu::this();
    cpu.ticks.fetch_add(1, Ordering::Relaxed);
    // SAFETY: interrupt context, IF=0.
    let s = unsafe { cpu_sched() };
    if s.current.is_none() {
        return frame; // scheduler not running on this CPU yet
    }
    s.slice = s.slice.saturating_sub(1);
    let mut rq = RQ.lock();
    wake_sleepers(&mut rq);
    let on_idle = s.current.as_ref().is_some_and(|c| c.is_idle);
    if (s.slice == 0 || on_idle) && !rq.ready.is_empty() {
        schedule(&mut rq, s, frame)
    } else {
        frame
    }
}

/// Voluntary reschedule (`int 0x22`).
pub(crate) fn on_yield(frame: *mut TrapFrame) -> *mut TrapFrame {
    // SAFETY: interrupt context, IF=0.
    let s = unsafe { cpu_sched() };
    if s.current.is_none() {
        return frame;
    }
    let mut rq = RQ.lock();
    schedule(&mut rq, s, frame)
}

/// Picks the next thread and returns the frame to resume.
fn schedule(rq: &mut RunQueue, s: &mut CpuSched, frame: *mut TrapFrame) -> *mut TrapFrame {
    let cur = s.current.take().expect("no current thread");
    cur.saved_rsp.store(frame as u64, Ordering::Relaxed);
    if cur.state() == State::Running && !cur.is_idle {
        cur.set_state(State::Ready);
        rq.ready.push_back(cur.clone());
    }

    // First ready thread not still running elsewhere (it may be ourselves).
    let pos =
        rq.ready.iter().position(|t| Arc::ptr_eq(t, &cur) || !t.on_cpu.load(Ordering::Acquire));
    let next = match pos {
        Some(i) => rq.ready.remove(i).unwrap(),
        None => s.idle.clone().expect("no idle thread"),
    };
    next.set_state(State::Running);
    s.slice = TIME_SLICE;

    if Arc::ptr_eq(&next, &cur) {
        s.current = Some(cur);
        return frame;
    }
    next.on_cpu.store(true, Ordering::Release);
    switch_context(&cur, &next);
    let cpu = percpu::this();
    cpu.switches.fetch_add(1, Ordering::Relaxed);
    if let Some(top) = next.kernel_stack_top() {
        cpu.kernel_rsp.store(top, Ordering::Relaxed);
        // SAFETY: this CPU's TSS; only the CPU itself writes rsp0.
        unsafe { (*cpu.tables.tss.get()).rsp0 = top };
    }
    let rsp = next.saved_rsp.load(Ordering::Relaxed);
    s.prev = Some(cur);
    s.current = Some(next);
    rsp as *mut TrapFrame
}

/// Swaps FPU state between user threads and loads the next address space.
fn switch_context(cur: &Thread, next: &Thread) {
    if let Some(fpu) = &cur.fpu {
        // SAFETY: `cur` is still on this CPU (IF=0); nobody else touches it.
        unsafe { (*fpu.get()).save() };
    }
    if let Some(fpu) = &next.fpu {
        // SAFETY: `next` is now claimed by this CPU (`on_cpu` set).
        unsafe { (*fpu.get()).restore() };
    }
    let mut cr3 = next.cr3.load(Ordering::Acquire);
    if cr3 == 0 {
        cr3 = crate::mem::vmm::kernel_root();
    }
    if regs::cr3() != cr3 {
        // SAFETY: every address space shares the kernel half, so the code
        // and stacks in use stay mapped.
        unsafe { regs::write_cr3(cr3) };
    }
}

/// Called by `isr_common` right after switching stacks: the previous
/// thread's stack is no longer in use, so another CPU may now run it.
pub(crate) extern "sysv64" fn finish_switch() {
    if !percpu::installed() {
        return;
    }
    // SAFETY: still in interrupt context, IF=0.
    let s = unsafe { cpu_sched() };
    if let Some(prev) = s.prev.take() {
        prev.on_cpu.store(false, Ordering::Release);
        // A dead thread queues itself for the reaper before it switches
        // away. A reaper that looked in between saw it still on a CPU and
        // went back to sleep: wake it again now that the stack is free.
        if prev.state() == State::Dead {
            super::reaper_wakeup();
        }
    }
}

/// Number of threads waiting to run (tests, idle loop).
pub fn ready_count() -> usize {
    RQ.lock().ready.len()
}
