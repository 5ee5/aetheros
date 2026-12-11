//! Sleeping mutex for thread context.

use core::cell::UnsafeCell;
use core::ops::{Deref, DerefMut};
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use crate::sched::{self, WaitQueue};

pub struct Mutex<T: ?Sized> {
    locked: AtomicBool,
    /// Id of the holding thread (0 = none), for deadlock diagnostics.
    owner: AtomicU64,
    waiters: WaitQueue,
    data: UnsafeCell<T>,
}

// SAFETY: access to `data` is serialized by `locked`.
unsafe impl<T: ?Sized + Send> Sync for Mutex<T> {}
unsafe impl<T: ?Sized + Send> Send for Mutex<T> {}

pub struct MutexGuard<'a, T: ?Sized> {
    mutex: &'a Mutex<T>,
}

impl<T> Mutex<T> {
    pub const fn new(value: T) -> Self {
        Self {
            locked: AtomicBool::new(false),
            owner: AtomicU64::new(0),
            waiters: WaitQueue::new(),
            data: UnsafeCell::new(value),
        }
    }
}

impl<T: ?Sized> Mutex<T> {
    fn try_acquire(&self) -> bool {
        self.locked.compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed).is_ok()
    }

    /// Blocks until the lock is free. Must not be called from an interrupt
    /// handler, and is not recursive.
    pub fn lock(&self) -> MutexGuard<'_, T> {
        let me = sched::current();
        assert!(
            self.owner.load(Ordering::Relaxed) != me.id,
            "mutex: recursive lock by thread {}",
            me.id
        );
        if !self.try_acquire() {
            self.waiters.wait_until(|| self.try_acquire());
        }
        self.owner.store(me.id, Ordering::Relaxed);
        MutexGuard { mutex: self }
    }

    pub fn try_lock(&self) -> Option<MutexGuard<'_, T>> {
        self.try_acquire().then(|| {
            self.owner.store(sched::current().id, Ordering::Relaxed);
            MutexGuard { mutex: self }
        })
    }

    pub fn is_locked(&self) -> bool {
        self.locked.load(Ordering::Relaxed)
    }
}

impl<T: ?Sized> Deref for MutexGuard<'_, T> {
    type Target = T;
    fn deref(&self) -> &T {
        // SAFETY: we hold the lock.
        unsafe { &*self.mutex.data.get() }
    }
}

impl<T: ?Sized> DerefMut for MutexGuard<'_, T> {
    fn deref_mut(&mut self) -> &mut T {
        // SAFETY: we hold the lock exclusively.
        unsafe { &mut *self.mutex.data.get() }
    }
}

impl<T: ?Sized> Drop for MutexGuard<'_, T> {
    fn drop(&mut self) {
        self.mutex.owner.store(0, Ordering::Relaxed);
        self.mutex.locked.store(false, Ordering::Release);
        // Wake everyone; losers re-check `try_acquire` and go back to sleep.
        // (Waking one can strand a waiter that was killed meanwhile.)
        self.mutex.waiters.wake_all();
    }
}
