//! Spinlock that disables interrupts while held.
//!
//! Safe to use from both thread and interrupt context. The guard restores
//! the interrupt flag that was in effect when the lock was taken, so nested
//! guards must be dropped in LIFO order (which Rust scoping gives us).

use core::cell::UnsafeCell;
use core::hint::spin_loop;
use core::ops::{Deref, DerefMut};
use core::sync::atomic::{AtomicBool, Ordering};

use crate::arch::x86_64::cpu;

pub struct IrqSpinLock<T: ?Sized> {
    locked: AtomicBool,
    data: UnsafeCell<T>,
}

// SAFETY: access to `data` is serialized by `locked`.
unsafe impl<T: ?Sized + Send> Sync for IrqSpinLock<T> {}
unsafe impl<T: ?Sized + Send> Send for IrqSpinLock<T> {}

pub struct IrqSpinLockGuard<'a, T: ?Sized> {
    lock: &'a IrqSpinLock<T>,
    irq_was_enabled: bool,
}

impl<T> IrqSpinLock<T> {
    pub const fn new(value: T) -> Self {
        Self { locked: AtomicBool::new(false), data: UnsafeCell::new(value) }
    }
}

impl<T: ?Sized> IrqSpinLock<T> {
    #[track_caller]
    pub fn lock(&self) -> IrqSpinLockGuard<'_, T> {
        let irq_was_enabled = cpu::interrupts_enabled();
        cpu::disable_interrupts();
        let mut spins = 0u64;
        while self
            .locked
            .compare_exchange_weak(false, true, Ordering::Acquire, Ordering::Relaxed)
            .is_err()
        {
            while self.locked.load(Ordering::Relaxed) {
                // With interrupts off we would never see a shootdown IPI.
                crate::arch::x86_64::tlb::service();
                spin_loop();
                spins += 1;
                if spins == 1 << 30 {
                    report_stuck(self as *const Self as *const u8, core::panic::Location::caller());
                }
            }
        }
        IrqSpinLockGuard { lock: self, irq_was_enabled }
    }

    pub fn try_lock(&self) -> Option<IrqSpinLockGuard<'_, T>> {
        let irq_was_enabled = cpu::interrupts_enabled();
        cpu::disable_interrupts();
        if self.locked.compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed).is_ok() {
            Some(IrqSpinLockGuard { lock: self, irq_was_enabled })
        } else {
            if irq_was_enabled {
                cpu::enable_interrupts();
            }
            None
        }
    }

    pub fn is_locked(&self) -> bool {
        self.locked.load(Ordering::Relaxed)
    }

    /// Forcibly releases the lock. Only for the panic path, where the holder
    /// will never run again.
    ///
    /// # Safety
    /// No guard for this lock may be used afterwards.
    pub unsafe fn force_unlock(&self) {
        self.locked.store(false, Ordering::Release);
    }
}

impl<T: ?Sized> Deref for IrqSpinLockGuard<'_, T> {
    type Target = T;
    fn deref(&self) -> &T {
        // SAFETY: we hold the lock.
        unsafe { &*self.lock.data.get() }
    }
}

impl<T: ?Sized> DerefMut for IrqSpinLockGuard<'_, T> {
    fn deref_mut(&mut self) -> &mut T {
        // SAFETY: we hold the lock exclusively.
        unsafe { &mut *self.lock.data.get() }
    }
}

impl<T: ?Sized> Drop for IrqSpinLockGuard<'_, T> {
    fn drop(&mut self) {
        self.lock.locked.store(false, Ordering::Release);
        if self.irq_was_enabled {
            cpu::enable_interrupts();
        }
    }
}

/// A lock spun on for a very long time is almost certainly deadlocked:
/// say where (lock-free, as the console lock may be the one involved).
#[cold]
fn report_stuck(lock: *const u8, at: &core::panic::Location<'_>) {
    use core::fmt::Write;
    let _ = writeln!(
        crate::console::serial::PanicWriter,
        "irqlock: cpu {} stuck on lock {:p} taken at {}",
        crate::arch::x86_64::percpu::this().index,
        lock,
        at
    );
}
