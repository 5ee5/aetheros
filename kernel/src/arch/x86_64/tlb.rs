//! Cross-CPU TLB shootdown.
//!
//! One round at a time: the initiator publishes the address and a new
//! generation, broadcasts an IPI, and waits until every other online CPU
//! has flushed. Every CPU that spins here (for the lock or for acks) keeps
//! servicing requests itself, so two CPUs shooting down at the same time
//! with interrupts disabled cannot deadlock.

use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};

use super::interrupts::TrapFrame;
use super::{cpu, irq, lapic, percpu, regs, vectors};
use crate::mem::addr::Page;

/// Flush everything instead of one page.
const FULL: u64 = u64::MAX;

static LOCK: AtomicBool = AtomicBool::new(false);
static GENERATION: AtomicU64 = AtomicU64::new(0);
static ADDRESS: AtomicU64 = AtomicU64::new(0);
static PENDING: AtomicU32 = AtomicU32::new(0);
/// CPUs that take part in shootdowns.
static PARTICIPANTS: AtomicU32 = AtomicU32::new(1);
/// Last generation each CPU (by index) has flushed.
static SEEN: [AtomicU64; percpu::MAX_CPUS] = [const { AtomicU64::new(0) }; percpu::MAX_CPUS];

fn flush_local(addr: u64) {
    if addr == FULL {
        // SAFETY: reloading CR3 flushes non-global TLB entries.
        unsafe { regs::write_cr3(regs::cr3()) };
    } else {
        regs::invlpg(addr);
    }
}

/// Handles an outstanding request for this CPU, if any. Anything that
/// spins with interrupts disabled must call this, or a shootdown started
/// elsewhere waits for it forever.
pub fn service() {
    if !percpu::installed() {
        return;
    }
    let me = &SEEN[percpu::this().index as usize];
    let g = GENERATION.load(Ordering::Acquire);
    if me.load(Ordering::Relaxed) < g {
        flush_local(ADDRESS.load(Ordering::Acquire));
        me.store(g, Ordering::Relaxed);
        PENDING.fetch_sub(1, Ordering::AcqRel);
    }
}

fn acquire() {
    while LOCK.compare_exchange_weak(false, true, Ordering::Acquire, Ordering::Relaxed).is_err() {
        service();
        core::hint::spin_loop();
    }
}

/// Flushes `addr` here and on every other CPU. The local flush happens with
/// interrupts already off: a thread that migrated between a local flush and
/// the broadcast would leave its new CPU out of both.
fn shoot(addr: u64) {
    let was = cpu::interrupts_enabled();
    cpu::disable_interrupts();
    flush_local(addr);
    if PARTICIPANTS.load(Ordering::Acquire) <= 1 || !percpu::installed() {
        if was {
            cpu::enable_interrupts();
        }
        return;
    }
    acquire();
    let others = PARTICIPANTS.load(Ordering::Acquire) - 1;
    ADDRESS.store(addr, Ordering::Release);
    PENDING.store(others, Ordering::Release);
    let g = GENERATION.fetch_add(1, Ordering::AcqRel) + 1;
    SEEN[percpu::this().index as usize].store(g, Ordering::Relaxed);
    // All-excluding-self shorthand, fixed delivery.
    lapic::send_ipi(0, (3 << 18) | vectors::TLB_SHOOTDOWN as u32);
    while PENDING.load(Ordering::Acquire) != 0 {
        core::hint::spin_loop();
    }
    LOCK.store(false, Ordering::Release);
    if was {
        cpu::enable_interrupts();
    }
}

/// Invalidates `page` on every CPU, this one included.
pub fn shootdown(page: Page) {
    shoot(page.addr().as_u64());
}

/// Flushes all non-global entries on every CPU, this one included.
pub fn shootdown_all() {
    shoot(FULL);
}

fn handle(_: &mut TrapFrame) {
    service();
}

pub fn init() {
    irq::register(vectors::TLB_SHOOTDOWN, handle);
}

/// Called by an AP before it counts as online: from the next round on it
/// is expected to acknowledge.
pub fn join() {
    let was = cpu::interrupts_enabled();
    cpu::disable_interrupts();
    acquire();
    SEEN[percpu::this().index as usize]
        .store(GENERATION.load(Ordering::Acquire), Ordering::Relaxed);
    PARTICIPANTS.fetch_add(1, Ordering::AcqRel);
    LOCK.store(false, Ordering::Release);
    if was {
        cpu::enable_interrupts();
    }
}
