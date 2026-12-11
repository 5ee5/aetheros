//! read/write/open/close: descriptors from the process table, with the
//! console as the fallback for an empty fd 0/1/2.

use super::{Errno, SysResult};
use crate::console::input;
use crate::fs::vfs::{self, Ctx, OpenError};
use crate::mem::uaccess;
use crate::proc::{self, cred, fd::Fd};

const CHUNK: usize = 512;
pub const PATH_MAX: usize = 511;

fn lookup_fd(fd: u64) -> Option<Fd> {
    if fd >= proc::fd::MAX_FDS as u64 {
        return None;
    }
    proc::current()?.fds.lock().get(fd)
}

pub fn write(fd: u64, buf: u64, len: u64) -> SysResult {
    if fd >= proc::fd::MAX_FDS as u64 {
        return Err(Errno::EBADF);
    }
    if !uaccess::range_ok(buf, len as usize) {
        return Err(Errno::EFAULT);
    }
    let sink = lookup_fd(fd);
    if sink.is_none() && fd != 1 && fd != 2 {
        return Err(Errno::EBADF);
    }
    match &sink {
        Some(Fd::File(f)) if !f.writable => return Err(Errno::EBADF),
        Some(Fd::PipeRead(_)) => return Err(Errno::EBADF),
        _ => {}
    }
    let mut done = 0u64;
    let mut kbuf = [0u8; CHUNK];
    while done < len {
        let n = ((len - done) as usize).min(CHUNK);
        if uaccess::copy_from_user(&mut kbuf[..n], buf + done).is_err() {
            return if done > 0 { Ok(done as i64) } else { Err(Errno::EFAULT) };
        }
        let wrote = match &sink {
            None => {
                crate::console::write_bytes(&kbuf[..n]);
                n
            }
            Some(Fd::File(f)) => match f.write(&kbuf[..n]) {
                Ok(w) => w,
                Err(_) if done > 0 => return Ok(done as i64),
                Err(_) => return Err(Errno::ENOSPC),
            },
            // Killed while blocked on a full pipe: report what got through.
            Some(Fd::PipeWrite(p)) => p.write(&kbuf[..n]).unwrap_or(0),
            Some(Fd::Socket(s)) => match s.send(&kbuf[..n]) {
                Ok(w) => w,
                Err(_) if done > 0 => return Ok(done as i64),
                Err(_) => return Err(Errno::EPERM),
            },
            Some(Fd::PipeRead(_)) => unreachable!(),
        };
        done += wrote as u64;
        if wrote < n {
            break;
        }
    }
    Ok(done as i64)
}

/// Line-based console read: returns at a newline (`\r` becomes `\n`),
/// when `len` bytes are in, or 0 on Ctrl+D at the start of a line.
fn read_console(buf: u64, len: usize) -> SysResult {
    // While we read, Ctrl+C is input for us, not a kill for our parent.
    let me = proc::current();
    if let Some(p) = &me {
        p.in_console_read.store(true, core::sync::atomic::Ordering::Release);
    }
    let r = read_console_line(buf, len);
    if let Some(p) = &me {
        p.in_console_read.store(false, core::sync::atomic::Ordering::Release);
    }
    r
}

fn read_console_line(buf: u64, len: usize) -> SysResult {
    let len = len.min(CHUNK);
    let mut line = alloc::vec::Vec::with_capacity(len);
    while line.len() < len {
        let mut c = input::wait_byte().map_err(|_| Errno::EINTR)?;
        if c == b'\r' {
            c = b'\n';
        }
        if c == 4 {
            if line.is_empty() {
                return Ok(0);
            }
            break;
        }
        line.push(c);
        if c == b'\n' {
            break;
        }
    }
    uaccess::copy_to_user(buf, &line)?;
    Ok(line.len() as i64)
}

pub fn read(fd: u64, buf: u64, len: u64) -> SysResult {
    if fd >= proc::fd::MAX_FDS as u64 {
        return Err(Errno::EBADF);
    }
    if !uaccess::range_ok(buf, len as usize) {
        return Err(Errno::EFAULT);
    }
    if len == 0 {
        return Ok(0);
    }
    match lookup_fd(fd) {
        None if fd == 0 => read_console(buf, len as usize),
        None | Some(Fd::PipeWrite(_)) => Err(Errno::EBADF),
        Some(Fd::PipeRead(p)) => {
            let mut kbuf = [0u8; CHUNK];
            let part = (len as usize).min(CHUNK);
            let n = p.read(&mut kbuf[..part]).map_err(|_| Errno::EINTR)?;
            uaccess::copy_to_user(buf, &kbuf[..n])?;
            Ok(n as i64)
        }
        Some(Fd::Socket(s)) => super::net::recv_into(&s, buf, len),
        Some(Fd::File(f)) => {
            if !f.readable {
                return Err(Errno::EBADF);
            }
            let mut done = 0u64;
            let mut kbuf = [0u8; CHUNK];
            while done < len {
                let part = ((len - done) as usize).min(CHUNK);
                let n = match f.read(&mut kbuf[..part]) {
                    Ok(n) => n,
                    Err(_) => break,
                };
                if n == 0 {
                    break;
                }
                if uaccess::copy_to_user(buf + done, &kbuf[..n]).is_err() {
                    return if done > 0 { Ok(done as i64) } else { Err(Errno::EFAULT) };
                }
                done += n as u64;
                if n < part {
                    break;
                }
            }
            Ok(done as i64)
        }
    }
}

pub fn open(path: u64, flags: u64) -> SysResult {
    let path = uaccess::read_cstr(path, PATH_MAX)?;
    let p = proc::current().ok_or(Errno::EBADF)?;
    let ctx = Ctx::current();
    let flags = flags as u32;
    let acc = flags & vfs::O_ACCMODE;
    // Permission check on an existing file (the reference does it here
    // too, before the VFS repeats it).
    if let Ok(m) = vfs::stat_unchecked(&ctx, &path) {
        let need = match acc {
            vfs::O_WRONLY => cred::W,
            vfs::O_RDWR => cred::R | cred::W,
            _ => cred::R,
        };
        if !ctx.cred.permits(m.uid, m.gid, m.mode, need) {
            return Err(Errno::EACCES);
        }
        // Writable descriptors never keep setuid/setgid bits alive for
        // unprivileged writers.
        if acc != 0 && m.mode & 0o6000 != 0 && !ctx.cred.is_root() {
            let _ = vfs::chmod(&ctx, &path, m.mode & !0o6000);
        }
    }
    let file = vfs::open(&ctx, &path, flags).map_err(|e| match e {
        OpenError::NotFound => Errno::ENOENT,
        OpenError::Access => Errno::EACCES,
        OpenError::IsDir => Errno::EISDIR,
    })?;
    let fd = p.fds.lock().alloc(Fd::File(file)).ok_or(Errno::EMFILE)?;
    Ok(fd as i64)
}

pub fn close(fd: u64) -> SysResult {
    if fd >= proc::fd::MAX_FDS as u64 {
        return Err(Errno::EBADF);
    }
    let p = proc::current().ok_or(Errno::EBADF)?;
    let old = p.fds.lock().take(fd);
    match old {
        Some(f) => {
            drop(f);
            Ok(0)
        }
        None => Err(Errno::EBADF),
    }
}
