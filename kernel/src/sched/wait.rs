//! Wait queues: block until a condition holds, woken by whoever changes it.

use alloc::collections::VecDeque;
use alloc::sync::Arc;

use super::scheduler;
use super::thread::Thread;
use crate::sync::IrqSpinLock;

pub struct WaitQueue {
    waiters: IrqSpinLock<VecDeque<Arc<Thread>>>,
}

/// Why an interruptible wait ended early.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Interrupted;

impl WaitQueue {
    pub const fn new() -> Self {
        Self { waiters: IrqSpinLock::new(VecDeque::new()) }
    }

    /// Blocks until `cond()` is true. `cond` is evaluated with the queue's
    /// lock held, so a waker that changes the state and then calls
    /// [`wake_all`](Self::wake_all) cannot be missed.
    pub fn wait_until(&self, mut cond: impl FnMut() -> bool) {
        loop {
            let mut q = self.waiters.lock();
            if cond() {
                return;
            }
            let me = super::current();
            q.push_back(me.clone());
            // Marks us Blocked before the queue lock is dropped, so a wakeup
            // racing with us finds us blocked and makes us ready again.
            scheduler::block_current(&me, q, false);
        }
    }

    /// Like [`wait_until`](Self::wait_until) but gives up if the current
    /// thread is killed.
    pub fn wait_until_interruptible(
        &self,
        mut cond: impl FnMut() -> bool,
    ) -> Result<(), Interrupted> {
        let me = super::current();
        loop {
            let mut q = self.waiters.lock();
            let done = if me.kill_pending() {
                Some(Err(Interrupted))
            } else if cond() {
                Some(Ok(()))
            } else {
                None
            };
            // A kill wakes us without dequeuing us: leave no stale entry
            // (and no reference to this thread) behind.
            q.retain(|t| !Arc::ptr_eq(t, &me));
            if let Some(r) = done {
                return r;
            }
            q.push_back(me.clone());
            scheduler::block_current(&me, q, true);
        }
    }

    /// Blocks until `cond()` is true (`Ok(true)`), the clock passes
    /// `deadline_ns` (`Ok(false)`), or the thread is killed.
    pub fn wait_until_deadline(
        &self,
        deadline_ns: u64,
        mut cond: impl FnMut() -> bool,
    ) -> Result<bool, Interrupted> {
        let me = super::current();
        loop {
            let mut q = self.waiters.lock();
            let done = if cond() {
                Some(Ok(true))
            } else if me.kill_pending() {
                Some(Err(Interrupted))
            } else if crate::arch::x86_64::time::now_ns() >= deadline_ns {
                Some(Ok(false))
            } else {
                None
            };
            // Woken by the clock or a kill rather than by `wake_*`, we may
            // still be queued: leave no stale entry behind.
            q.retain(|t| !Arc::ptr_eq(t, &me));
            if let Some(r) = done {
                return r;
            }
            q.push_back(me.clone());
            scheduler::block_current_until(&me, q, deadline_ns, true);
        }
    }

    /// [`wait_until_deadline`](Self::wait_until_deadline) with a relative
    /// timeout.
    pub fn wait_timeout_ms(
        &self,
        ms: u64,
        cond: impl FnMut() -> bool,
    ) -> Result<bool, Interrupted> {
        self.wait_until_deadline(crate::arch::x86_64::time::now_ns() + ms * 1_000_000, cond)
    }

    pub fn wake_one(&self) {
        let t = self.waiters.lock().pop_front();
        if let Some(t) = t {
            scheduler::wake(&t);
        }
    }

    pub fn wake_all(&self) {
        let all: VecDeque<_> = core::mem::take(&mut *self.waiters.lock());
        for t in all {
            scheduler::wake(&t);
        }
    }
}
