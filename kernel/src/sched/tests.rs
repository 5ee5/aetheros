//! Scheduler, wait queue and mutex tests.

use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use super::thread::State;
use super::{Interrupted, WaitQueue, sleep_ms, spawn, yield_now};
use crate::arch::x86_64::time;
use crate::sync::Mutex;
use crate::{check, check_eq};

fn counters_across_threads() {
    let counter = Arc::new(AtomicU64::new(0));
    let threads: Vec<_> = (0..8)
        .map(|_| {
            let c = counter.clone();
            spawn("counter", move || {
                for i in 0..1000 {
                    c.fetch_add(1, Ordering::Relaxed);
                    if i % 100 == 0 {
                        yield_now();
                    }
                }
            })
        })
        .collect();
    threads.iter().for_each(|t| t.join());
    check_eq!(counter.load(Ordering::Relaxed), 8000);
    check!(threads.iter().all(|t| t.state() == State::Dead));
}
crate::ktest!("sched", counters_across_threads);

fn preemption_without_yield() {
    let flag = Arc::new(AtomicBool::new(false));
    let f = flag.clone();
    let t = spawn("setter", move || f.store(true, Ordering::Release));
    // Busy-wait without yielding: only a timer preemption lets `setter` run.
    let deadline = time::now_ms() + 2000;
    while !flag.load(Ordering::Acquire) && time::now_ms() < deadline {
        core::hint::spin_loop();
    }
    check!(flag.load(Ordering::Acquire));
    t.join();
}
crate::ktest!("sched", preemption_without_yield);

fn mutex_excludes() {
    struct Shared {
        inside: bool,
        overlaps: u64,
        count: u64,
    }
    let m = Arc::new(Mutex::new(Shared { inside: false, overlaps: 0, count: 0 }));
    let threads: Vec<_> = (0..4)
        .map(|_| {
            let m = m.clone();
            spawn("mutex", move || {
                for _ in 0..200 {
                    let mut g = m.lock();
                    if g.inside {
                        g.overlaps += 1;
                    }
                    g.inside = true;
                    yield_now(); // invite others to contend while held
                    g.count += 1;
                    g.inside = false;
                }
            })
        })
        .collect();
    threads.iter().for_each(|t| t.join());
    let g = m.lock();
    check_eq!(g.overlaps, 0);
    check_eq!(g.count, 800);
    check!(!m.try_lock().is_some()); // held by us right now
}
crate::ktest!("sched", mutex_excludes);

fn sleep_is_accurate() {
    let start = time::now_ms();
    check_eq!(sleep_ms(30), Ok(()));
    let elapsed = time::now_ms() - start;
    check!((30..200).contains(&elapsed));
}
crate::ktest!("sched", sleep_is_accurate);

fn kill_interrupts_sleep() {
    let result = Arc::new(Mutex::new(None));
    let r = result.clone();
    let t = spawn("sleeper", move || {
        *r.lock() = Some(sleep_ms(60_000));
    });
    sleep_ms(10).unwrap();
    let start = time::now_ms();
    t.kill();
    t.join();
    check!(time::now_ms() - start < 1000);
    check_eq!(*result.lock(), Some(Err(Interrupted)));
    check_eq!(t.state(), State::Dead);
    super::wake(&t); // waking a dead thread must not revive it
    check_eq!(t.state(), State::Dead);
}
crate::ktest!("sched", kill_interrupts_sleep);

fn wait_queue_handoff() {
    let wq = Arc::new(WaitQueue::new());
    let items = Arc::new(Mutex::new(Vec::new()));
    let produced = Arc::new(AtomicU64::new(0));
    let consumer = {
        let (wq, items, produced) = (wq.clone(), items.clone(), produced.clone());
        spawn("consumer", move || {
            let mut got = 0;
            while got < 50 {
                wq.wait_until(|| produced.load(Ordering::Acquire) > got);
                got = produced.load(Ordering::Acquire);
            }
            items.lock().push(got);
        })
    };
    for _ in 0..50 {
        produced.fetch_add(1, Ordering::Release);
        wq.wake_all();
        if produced.load(Ordering::Relaxed).is_multiple_of(7) {
            sleep_ms(1).unwrap();
        }
    }
    consumer.join();
    check_eq!(items.lock().as_slice(), &[50]);
}
crate::ktest!("sched", wait_queue_handoff);

fn heap_under_contention() {
    let threads: Vec<_> = (0..6)
        .map(|n| {
            spawn("heap-stress", move || {
                let mut keep = Vec::new();
                for i in 0..300usize {
                    let v: Vec<u64> = (0..(i % 64 + n) as u64).collect();
                    keep.push(v);
                    if keep.len() > 20 {
                        keep.remove(i % 20);
                    }
                    if i % 50 == 0 {
                        yield_now();
                    }
                }
                assert!(keep.iter().all(|v| v.iter().enumerate().all(|(i, &x)| x == i as u64)));
            })
        })
        .collect();
    threads.iter().for_each(|t| t.join());
    check!(threads.iter().all(|t| t.state() == State::Dead));
}
crate::ktest!("sched", heap_under_contention);
