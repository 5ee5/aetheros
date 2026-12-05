//! System-call dispatch. Numbers, arguments, return values and struct
//! layouts are the reference ABI (see PLAN.md); errors are `-errno` with
//! Linux numbering.

mod console;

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

/// waitpid option: don't block.
const WNOHANG: u64 = 1;

/// Entered from `syscall_entry` with interrupts enabled, on the thread's
/// kernel stack.
pub extern "sysv64" fn dispatch(f: &mut SyscallFrame) {
    let (a0, a1, a2) = (f.rdi, f.rsi, f.rdx);
    let r = match f.rax {
        nr::READ => console::read(a0, a1, a2),
        nr::WRITE => console::write(a0, a1, a2),
        nr::EXIT => proc::exit((a0 & 0xff) as i32),
        nr::GETPID => Ok(proc::current().map_or(0, |p| p.pid) as i64),
        nr::WAITPID => sys_waitpid(a0, a1, a2),
        nr::SLEEP_MS => crate::sched::sleep_ms(a0).map(|_| 0).map_err(|_| Errno::EINTR),
        nr::KILL => sys_kill(a0),
        _ => Err(Errno::ENOSYS),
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

fn sys_waitpid(pid: u64, status_ptr: u64, options: u64) -> SysResult {
    let pid32 = u32::try_from(pid).map_err(|_| Errno::ECHILD)?;
    match proc::waitpid(pid32, options & WNOHANG != 0)? {
        None => Ok(0),
        Some(status) => {
            if status_ptr != 0 {
                // Best-effort, as the reference.
                let _ = uaccess::write_user(status_ptr, &((status & 0xff) << 8));
            }
            Ok(pid as i64)
        }
    }
}

fn sys_kill(pid: u64) -> SysResult {
    let p = u32::try_from(pid).ok().and_then(proc::find).ok_or(Errno::ESRCH)?;
    if p.has_exited() {
        return Err(Errno::ESRCH);
    }
    p.kill();
    Ok(0)
}
