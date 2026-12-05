//! Pipes: a 4 KiB byte ring shared by a read end and a write end. Each end
//! is reference counted (inherited copies share it); when the last reader
//! goes, writers get a short count, and when the last writer goes, readers
//! see EOF.

use alloc::collections::VecDeque;
use alloc::sync::Arc;

use crate::sched::{Interrupted, WaitQueue};
use crate::sync::IrqSpinLock;

pub const PIPE_BUF: usize = 4096;

struct State {
    buf: VecDeque<u8>,
    readers: usize,
    writers: usize,
}

pub struct Pipe {
    state: IrqSpinLock<State>,
    /// Readers wait for data/EOF, writers for room; any change wakes all.
    changed: WaitQueue,
}

pub struct ReadEnd(Arc<Pipe>);
pub struct WriteEnd(Arc<Pipe>);

/// Creates a pipe and returns its two ends.
pub fn new() -> (Arc<ReadEnd>, Arc<WriteEnd>) {
    let p = Arc::new(Pipe {
        state: IrqSpinLock::new(State {
            buf: VecDeque::with_capacity(PIPE_BUF),
            readers: 1,
            writers: 1,
        }),
        changed: WaitQueue::new(),
    });
    (Arc::new(ReadEnd(p.clone())), Arc::new(WriteEnd(p)))
}

impl ReadEnd {
    /// Blocks until there is data or no writer is left; 0 means EOF.
    pub fn read(&self, out: &mut [u8]) -> Result<usize, Interrupted> {
        let p = &self.0;
        p.changed.wait_until_interruptible(|| {
            let s = p.state.lock();
            !s.buf.is_empty() || s.writers == 0
        })?;
        let mut s = p.state.lock();
        let n = out.len().min(s.buf.len());
        for (dst, src) in out.iter_mut().zip(s.buf.drain(..n)) {
            *dst = src;
        }
        drop(s);
        p.changed.wake_all();
        Ok(n)
    }
}

impl WriteEnd {
    /// Writes as much of `data` as fits, blocking while the pipe is full.
    /// `Ok(0)` when no reader is left.
    pub fn write(&self, data: &[u8]) -> Result<usize, Interrupted> {
        let p = &self.0;
        let mut done = 0;
        while done < data.len() {
            p.changed.wait_until_interruptible(|| {
                let s = p.state.lock();
                s.readers == 0 || s.buf.len() < PIPE_BUF
            })?;
            let mut s = p.state.lock();
            if s.readers == 0 {
                break;
            }
            let n = (PIPE_BUF - s.buf.len()).min(data.len() - done);
            s.buf.extend(&data[done..done + n]);
            drop(s);
            done += n;
            p.changed.wake_all();
        }
        Ok(done)
    }
}

impl Drop for ReadEnd {
    fn drop(&mut self) {
        self.0.state.lock().readers -= 1;
        self.0.changed.wake_all();
    }
}

impl Drop for WriteEnd {
    fn drop(&mut self) {
        self.0.state.lock().writers -= 1;
        self.0.changed.wake_all();
    }
}

fn data_flows_and_eof() {
    let (r, w) = new();
    crate::check_eq!(w.write(b"hello"), Ok(5));
    let mut buf = [0u8; 16];
    crate::check_eq!(r.read(&mut buf), Ok(5));
    crate::check!(&buf[..5] == b"hello");
    // A writer on another thread fills the pipe several times over.
    let w2 = w.clone();
    drop(w);
    let t = crate::sched::spawn("pipe-writer", move || {
        let chunk = [7u8; 1000];
        for _ in 0..20 {
            assert_eq!(w2.write(&chunk), Ok(1000));
        }
    });
    let mut total = 0;
    loop {
        match r.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => total += n,
            Err(_) => break,
        }
    }
    t.join();
    crate::check_eq!(total, 20_000);
    // No reader: writes stop short.
    let (r, w) = new();
    drop(r);
    crate::check_eq!(w.write(b"x"), Ok(0));
}
crate::ktest!("pipe", data_flows_and_eof);
