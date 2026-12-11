//! Per-process file descriptor table. fds 0–2 with nothing installed fall
//! back to the console; new descriptors are handed out from 3 up, as in the
//! reference (so a file can never be served console input on fd 0).

use alloc::sync::Arc;

use super::pipe::{ReadEnd, WriteEnd};
use crate::fs::vfs::OpenFile;
use crate::net::socket::Socket;

pub const MAX_FDS: usize = 32;

#[derive(Clone)]
pub enum Fd {
    File(Arc<OpenFile>),
    PipeRead(Arc<ReadEnd>),
    PipeWrite(Arc<WriteEnd>),
    Socket(Arc<Socket>),
}

pub struct FdTable {
    slots: [Option<Fd>; MAX_FDS],
}

impl FdTable {
    pub const fn new() -> Self {
        Self { slots: [const { None }; MAX_FDS] }
    }

    pub fn get(&self, fd: u64) -> Option<Fd> {
        self.slots.get(usize::try_from(fd).ok()?)?.clone()
    }

    /// Installs `f` in the lowest free slot from 3.
    pub fn alloc(&mut self, f: Fd) -> Option<usize> {
        let i = (3..MAX_FDS).find(|&i| self.slots[i].is_none())?;
        self.slots[i] = Some(f);
        Some(i)
    }

    pub fn set(&mut self, fd: usize, f: Fd) {
        self.slots[fd] = Some(f);
    }

    pub fn take(&mut self, fd: u64) -> Option<Fd> {
        self.slots.get_mut(usize::try_from(fd).ok()?)?.take()
    }

    /// Empties the table, returning what was open (dropped by the caller
    /// outside any lock).
    pub fn clear(&mut self) -> [Option<Fd>; MAX_FDS] {
        core::mem::replace(&mut self.slots, [const { None }; MAX_FDS])
    }
}
