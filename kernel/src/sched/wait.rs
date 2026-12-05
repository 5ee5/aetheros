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
            scheduler::block_current(&me, q);
        }
    }

    /// Like [`wait_until`](Self::wait_until) but gives up if the current
    /// thread is killed.
    pub fn wait_until_interruptible(
        &self,
        mut cond: impl FnMut() -> bool,
    ) -> Result<(), Interrupted> {
        let me = super::current();
        let mut interrupted = false;
        self.wait_until(|| {
            interrupted = me.kill_pending();
            interrupted || cond()
        });
        if interrupted { Err(Interrupted) } else { Ok(()) }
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
