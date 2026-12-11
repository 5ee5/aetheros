//! spawn, waitpid, kill, credentials, ps/meminfo, reboot.

use alloc::string::String;
use alloc::vec::Vec;
use core::fmt::Write;

use super::io::PATH_MAX;
use super::{Errno, SysResult};
use crate::fs::vfs::{self, Ctx};
use crate::mem::uaccess;
use crate::proc::fd::Fd;
use crate::proc::{self, Prepared, cred};

/// Largest executable spawn will load.
const MAX_IMAGE: u64 = 4 << 20;

/// Loads and prepares (does not start) the program at `path` for the
/// caller: execute permission, setuid, inherited credentials and cwd.
/// Errors are the reference's return values.
pub fn prepare_path(ctx: &Ctx, path: &str, argv: &[&str]) -> Result<Prepared, i64> {
    // One open, and every decision from that same inode.
    let file = vfs::open_read(ctx, path).map_err(|_| -(Errno::ENOENT as i64))?;
    let m = file.metadata().map_err(|_| -(Errno::ENOENT as i64))?;
    if !ctx.cred.permits(m.uid, m.gid, m.mode, cred::X) {
        return Err(-(Errno::EACCES as i64));
    }
    if m.size == 0 || m.size > MAX_IMAGE || m.is_dir() {
        return Err(-(Errno::ENOENT as i64));
    }
    let image = vfs::read_all(&file, MAX_IMAGE).map_err(|_| -(Errno::EIO as i64))?;
    let name = path.rsplit('/').next().unwrap_or(path);
    let prepared = match proc::prepare(&image, argv, Some(name)) {
        Ok(p) => p,
        Err(Errno::ENOEXEC) => return Err(-1),
        Err(_) => return Err(-(Errno::EAGAIN as i64)),
    };
    {
        let mut c = prepared.process.cred.lock();
        *c = ctx.cred;
        if m.mode & 0o4000 != 0 {
            c.euid = m.uid;
            if m.uid == 0 {
                c.egid = 0;
            }
        }
        c.suid = c.euid;
        c.sgid = c.egid;
    }
    *prepared.process.cwd.lock() = ctx.cwd.clone();
    Ok(prepared)
}

/// Copies a NULL-terminated argv (at most 16 strings of up to 255 bytes;
/// anything unreadable ends the list, as in the reference).
fn read_argv(argv: u64) -> Vec<String> {
    let mut out = Vec::new();
    if argv == 0 || argv >= uaccess::USER_LIMIT {
        return out;
    }
    while out.len() < proc::MAX_ARGS {
        let Ok(p) = uaccess::read_user::<u64>(argv + 8 * out.len() as u64) else { break };
        if p == 0 {
            break;
        }
        match uaccess::read_cstr(p, proc::MAX_ARG_LEN) {
            Ok(s) => out.push(s),
            Err(_) => break,
        }
    }
    out
}

fn spawn_common(path: u64, argv: u64) -> Result<Prepared, i64> {
    let path = uaccess::read_cstr(path, PATH_MAX).map_err(|_| -(Errno::EFAULT as i64))?;
    let args = read_argv(argv);
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    prepare_path(&Ctx::current(), &path, &args)
}

/// spawn(path, argv, stdin_fd, stdout_fd): a pipe read end at `stdin_fd`
/// becomes the child's fd 0, a pipe write end at `stdout_fd` its fd 1
/// (only pipe ends are inherited, as in the reference; -1 = none).
pub fn spawn(path: u64, argv: u64, stdin_fd: u64, stdout_fd: u64) -> SysResult {
    let p = match spawn_common(path, argv) {
        Ok(p) => p,
        Err(e) => return Ok(e),
    };
    if let Some(me) = proc::current() {
        let parent = me.fds.lock();
        let mut child = p.process.fds.lock();
        if let Some(Fd::PipeRead(r)) =
            (stdin_fd as i64 >= 0).then(|| parent.get(stdin_fd)).flatten()
        {
            child.set(0, Fd::PipeRead(r));
        }
        if let Some(Fd::PipeWrite(w)) =
            (stdout_fd as i64 >= 0).then(|| parent.get(stdout_fd)).flatten()
        {
            child.set(1, Fd::PipeWrite(w));
        }
    }
    Ok(p.start().pid as i64)
}

pub fn pipe(fds_out: u64) -> SysResult {
    if !uaccess::range_ok(fds_out, 8) {
        return Err(Errno::EFAULT);
    }
    let me = proc::current().ok_or(Errno::EBADF)?;
    let (r, w) = proc::pipe::new();
    let (rfd, wfd) = {
        let mut t = me.fds.lock();
        let Some(rfd) = t.alloc(Fd::PipeRead(r)) else { return Err(Errno::EMFILE) };
        let Some(wfd) = t.alloc(Fd::PipeWrite(w)) else {
            t.take(rfd as u64);
            return Err(Errno::EMFILE);
        };
        (rfd, wfd)
    };
    if uaccess::write_user(fds_out, &[rfd as i32, wfd as i32]).is_err() {
        let mut t = me.fds.lock();
        t.take(rfd as u64);
        t.take(wfd as u64);
        return Err(Errno::EFAULT);
    }
    Ok(0)
}

pub fn spawn_as(path: u64, argv: u64, uid: u64, gid: u64) -> SysResult {
    if !proc::current().is_some_and(|p| p.cred.lock().is_root()) {
        return Ok(-1);
    }
    match spawn_common(path, argv) {
        Ok(p) => {
            *p.process.cred.lock() = cred::Cred::new(uid as u32, gid as u32);
            Ok(p.start().pid as i64)
        }
        Err(e) => Ok(e),
    }
}

pub fn waitpid(pid: u64, status_ptr: u64, options: u64) -> SysResult {
    const WNOHANG: u64 = 1;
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

pub fn kill(pid: u64) -> SysResult {
    let Some(me) = proc::current() else { return Ok(-1) };
    let victim = u32::try_from(pid).ok().and_then(proc::find).filter(|p| !p.has_exited());
    let Some(victim) = victim else { return Err(Errno::ESRCH) };
    let mine = *me.cred.lock();
    if !mine.is_root() && mine.uid != victim.cred.lock().uid {
        return Ok(-1);
    }
    victim.kill(proc::Signal::Kill);
    Ok(0)
}

/// get*id / set*id. `which`: the syscall number.
pub fn ids(which: u64, arg: u64) -> SysResult {
    use super::nr;
    let Some(p) = proc::current() else { return Ok(if which >= nr::SETUID { -1 } else { 0 }) };
    let mut c = p.cred.lock();
    let id = arg as u32;
    let ok = |b: bool| Ok(if b { 0 } else { -1 });
    match which {
        nr::GETUID => Ok(c.uid as i64),
        nr::GETGID => Ok(c.gid as i64),
        nr::GETEUID => Ok(c.euid as i64),
        nr::GETEGID => Ok(c.egid as i64),
        nr::SETUID => ok(c.setuid(id)),
        nr::SETGID => ok(c.setgid(id)),
        nr::SETEUID => ok(c.seteuid(id)),
        nr::SETEGID => ok(c.setegid(id)),
        _ => Err(Errno::ENOSYS),
    }
}

/// The reference's `ps` text: header, then "%5u %5u  name" per process,
/// NUL-terminated; only the bytes written (with the NUL) are copied.
pub fn ps_list(buf: u64, size: u64) -> SysResult {
    if !uaccess::range_ok(buf, size as usize) {
        return Err(Errno::EFAULT);
    }
    if size == 0 {
        return Ok(0);
    }
    let size = size.min(64 * 1024) as usize;
    let mut out = String::from("  PID   UID  NAME\n");
    out.truncate(size - 1);
    for p in proc::list() {
        if out.len() + 48 >= size {
            break;
        }
        let uid = p.cred.lock().uid;
        let _ = write!(out, "{:5} {:5}  ", p.pid, uid);
        let room = size - 1 - out.len();
        out.extend(p.name.chars().take(room.saturating_sub(1)));
        out.push('\n');
    }
    let mut bytes = out.into_bytes();
    bytes.truncate(size - 1);
    bytes.push(0);
    uaccess::copy_to_user(buf, &bytes)?;
    Ok(0)
}

pub fn meminfo(buf: u64) -> SysResult {
    let (total, free) = crate::mem::pmm::stats();
    uaccess::write_user(buf, &[total, free])?;
    Ok(0)
}

pub fn reboot(how: u64) -> SysResult {
    if !proc::current().is_some_and(|p| p.cred.lock().is_root()) {
        return Ok(-1);
    }
    if how == 0 {
        crate::acpi::poweroff();
        // Still here: the firmware did not power off.
        Err(Errno::EIO)
    } else {
        crate::acpi::reboot();
    }
}
