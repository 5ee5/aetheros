//! Synchronization primitives.
//!
//! - [`IrqSpinLock`]: spinning, disables interrupts; usable from interrupt
//!   handlers. Keep critical sections short.
//! - [`Mutex`]: sleeping lock for thread context; waiters block on a wait
//!   queue instead of spinning.
mod irq_lock;
mod mutex;

pub use irq_lock::{IrqSpinLock, IrqSpinLockGuard};
pub use mutex::Mutex;
