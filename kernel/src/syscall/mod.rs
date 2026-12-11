//! System-call dispatch. Numbers, arguments, return values and struct
//! layouts are the reference ABI (see docs/rust-rewrite-plan.md); errors are `-errno` with
//! Linux numbering.

mod fs;
mod io;
mod net;
mod process;

pub use process::prepare_path;

use crate::arch::x86_64::syscall::SyscallFrame;
use crate::mem::uaccess::{self, Fault};
use crate::proc;

#[allow(clippy::upper_case_acronyms)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(i64)]
pub enum Errno {
    EPERM = 1,
    ENOENT = 2,
    ESRCH = 3,
    EINTR = 4,
    EIO = 5,
    E2BIG = 7,
    ENOEXEC = 8,
    EBADF = 9,
    ECHILD = 10,
    EAGAIN = 11,
    ENOMEM = 12,
    EACCES = 13,
    EFAULT = 14,
    EEXIST = 17,
    EXDEV = 18,
    ENOTDIR = 20,
    EISDIR = 21,
    EINVAL = 22,
    EMFILE = 24,
    EFBIG = 27,
    ENOSPC = 28,
    ESPIPE = 29,
    EPIPE = 32,
    ERANGE = 34,
    ENAMETOOLONG = 36,
    ENOSYS = 38,
    ENOTEMPTY = 39,
}

impl From<Fault> for Errno {
    fn from(_: Fault) -> Self {
        Errno::EFAULT
    }
}

pub type SysResult = Result<i64, Errno>;

pub mod nr {
    pub const READ: u64 = 0;
    pub const WRITE: u64 = 1;
    pub const OPEN: u64 = 2;
    pub const CLOSE: u64 = 3;
    pub const STAT: u64 = 4;
    pub const PIPE: u64 = 22;
    pub const SLEEP_MS: u64 = 35;
    pub const GETPID: u64 = 39;
    pub const SOCKET: u64 = 41;
    pub const CONNECT: u64 = 42;
    pub const SEND: u64 = 44;
    pub const RECV: u64 = 45;
    pub const EXIT: u64 = 60;
    pub const WAITPID: u64 = 61;
    pub const KILL: u64 = 62;
    pub const GETCWD: u64 = 79;
    pub const CHDIR: u64 = 80;
    pub const RENAME: u64 = 82;
    pub const MKDIR: u64 = 83;
    pub const RMDIR: u64 = 84;
    pub const UNLINK: u64 = 87;
    pub const CHMOD: u64 = 90;
    pub const CHOWN: u64 = 92;
    pub const GETUID: u64 = 102;
    pub const GETGID: u64 = 104;
    pub const SETUID: u64 = 105;
    pub const SETGID: u64 = 106;
    pub const GETEUID: u64 = 107;
    pub const GETEGID: u64 = 108;
    pub const REBOOT: u64 = 169;
    pub const SPAWN: u64 = 500;
    pub const SPAWN_AS: u64 = 501;
    pub const SETEUID: u64 = 502;
    pub const SETEGID: u64 = 503;
    pub const LISTDIR: u64 = 600;
    pub const CREAT: u64 = 601;
    pub const DNS_RESOLVE: u64 = 602;
    pub const PS_LIST: u64 = 603;
    pub const MEMINFO: u64 = 604;
    pub const DISKINFO: u64 = 605;
}

/// Entered from `syscall_entry` with interrupts enabled, on the thread's
/// kernel stack.
pub extern "sysv64" fn dispatch(f: &mut SyscallFrame) {
    let (a0, a1, a2, a3) = (f.rdi, f.rsi, f.rdx, f.r10);
    let r = match f.rax {
        nr::READ => io::read(a0, a1, a2),
        nr::WRITE => io::write(a0, a1, a2),
        nr::OPEN => io::open(a0, a1),
        nr::CLOSE => io::close(a0),
        nr::STAT => fs::stat(a0, a1),
        nr::PIPE => process::pipe(a0),
        nr::SOCKET => net::socket(),
        nr::CONNECT => net::connect(a0, a1),
        nr::SEND => net::send(a0, a1, a2),
        nr::RECV => net::recv(a0, a1, a2),
        nr::DNS_RESOLVE => net::dns_resolve(a0, a1),
        nr::SLEEP_MS => crate::sched::sleep_ms(a0).map(|_| 0).map_err(|_| Errno::EINTR),
        nr::GETPID => Ok(proc::current().map_or(0, |p| p.pid) as i64),
        nr::EXIT => proc::exit((a0 & 0xff) as i32),
        nr::WAITPID => process::waitpid(a0, a1, a2),
        nr::KILL => process::kill(a0),
        nr::GETCWD => fs::getcwd(a0, a1),
        nr::CHDIR => fs::chdir(a0),
        nr::RENAME => fs::rename(a0, a1),
        nr::MKDIR => fs::mkdir(a0),
        nr::RMDIR => fs::rmdir(a0),
        nr::UNLINK => fs::unlink(a0),
        nr::CHMOD => fs::chmod(a0, a1),
        nr::CHOWN => fs::chown(a0, a1, a2),
        nr::GETUID | nr::GETGID | nr::GETEUID | nr::GETEGID => process::ids(f.rax, 0),
        nr::SETUID | nr::SETGID | nr::SETEUID | nr::SETEGID => process::ids(f.rax, a0),
        nr::REBOOT => process::reboot(a0),
        nr::SPAWN => process::spawn(a0, a1, a2, a3),
        nr::SPAWN_AS => process::spawn_as(a0, a1, a2, a3),
        nr::LISTDIR => fs::listdir(a0, a1, a2, a3),
        nr::CREAT => fs::creat(a0),
        nr::PS_LIST => process::ps_list(a0, a1),
        nr::MEMINFO => process::meminfo(a0),
        nr::DISKINFO => fs::diskinfo(a0),
        n => {
            log::warn!("syscall: unknown nr={n}");
            Err(Errno::ENOSYS)
        }
    };
    f.rax = match r {
        Ok(v) => v as u64,
        Err(e) => (-(e as i64)) as u64,
    };
    // A deferred kill takes effect on the way out. SYSRET to a
    // non-canonical RIP would fault in ring 0 (Intel): never let one through.
    if crate::sched::current().kill_pending() || f.rip >= uaccess::USER_LIMIT {
        proc::exit(proc::KILLED_STATUS);
    }
}
