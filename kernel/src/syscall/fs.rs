//! Path-based file-system calls. Most of them return 0 or -1 (not an
//! errno), as the reference does.

use alloc::string::String;
use alloc::vec::Vec;

use super::io::PATH_MAX;
use super::{Errno, SysResult};
use crate::fs::vfs::{self, Ctx};
use crate::mem::uaccess;
use crate::proc;

/// Upper bound for kernel-side buffers sized by user arguments.
const BUF_MAX: u64 = 64 * 1024;

fn path(p: u64) -> Result<String, Errno> {
    Ok(uaccess::read_cstr(p, PATH_MAX)?)
}

fn zero_or_minus_one<T, E>(r: Result<T, E>) -> SysResult {
    Ok(if r.is_ok() { 0 } else { -1 })
}

#[repr(C, packed)]
#[derive(Clone, Copy, Default)]
struct Stat {
    mode: u16,
    nlink: u16,
    uid: u32,
    gid: u32,
    size: u32,
    mtime: u32,
}
const _: () = assert!(size_of::<Stat>() == 20);

pub fn stat(p: u64, buf: u64) -> SysResult {
    let p = path(p)?;
    let m = vfs::stat(&Ctx::current(), &p).map_err(|_| Errno::ENOENT)?;
    let st = Stat {
        mode: m.mode,
        nlink: m.nlink,
        uid: m.uid,
        gid: m.gid,
        size: m.size as u32,
        mtime: m.mtime,
    };
    uaccess::write_user(buf, &st)?;
    Ok(0)
}

pub fn creat(p: u64) -> SysResult {
    zero_or_minus_one(vfs::creat(&Ctx::current(), &path(p)?))
}

pub fn mkdir(p: u64) -> SysResult {
    zero_or_minus_one(vfs::mkdir(&Ctx::current(), &path(p)?))
}

pub fn unlink(p: u64) -> SysResult {
    zero_or_minus_one(vfs::unlink(&Ctx::current(), &path(p)?))
}

pub fn rmdir(p: u64) -> SysResult {
    zero_or_minus_one(vfs::rmdir(&Ctx::current(), &path(p)?))
}

pub fn rename(from: u64, to: u64) -> SysResult {
    let (a, b) = (path(from)?, path(to)?);
    zero_or_minus_one(vfs::rename(&Ctx::current(), &a, &b))
}

pub fn chdir(p: u64) -> SysResult {
    let p = path(p)?;
    let Some(me) = proc::current() else { return Ok(-1) };
    match vfs::chdir_target(&Ctx::current(), &p) {
        Ok(abs) => {
            *me.cwd.lock() = abs.chars().take(255).collect();
            Ok(0)
        }
        Err(_) => Ok(-1),
    }
}

pub fn getcwd(buf: u64, size: u64) -> SysResult {
    if size == 0 {
        return Ok(-1);
    }
    let cwd = Ctx::current().cwd;
    let len = cwd.len() as u64 + 1;
    if len > size {
        return Err(Errno::ERANGE);
    }
    let mut bytes = cwd.into_bytes();
    bytes.push(0);
    uaccess::copy_to_user(buf, &bytes)?;
    Ok(len as i64 - 1)
}

pub fn chmod(p: u64, mode: u64) -> SysResult {
    let p = path(p)?;
    let ctx = Ctx::current();
    if proc::current().is_none() {
        return Ok(-1);
    }
    let m = vfs::stat_unchecked(&ctx, &p).map_err(|_| Errno::ENOENT)?;
    if !ctx.cred.is_root() && ctx.cred.euid != m.uid {
        return Ok(-1);
    }
    let mut mode = (mode & 0o7777) as u16;
    // An unprivileged chmod may not grant a group's identity it lacks.
    if !ctx.cred.is_root() && ctx.cred.egid != m.gid {
        mode &= !0o2000;
    }
    zero_or_minus_one(vfs::chmod(&ctx, &p, mode))
}

pub fn chown(p: u64, uid: u64, gid: u64) -> SysResult {
    let p = path(p)?;
    let ctx = Ctx::current();
    if proc::current().is_none() || !ctx.cred.is_root() {
        return Ok(-1);
    }
    zero_or_minus_one(vfs::chown(&ctx, &p, uid as u32, gid as u32))
}

pub fn listdir(p: u64, buf: u64, size: u64, flags: u64) -> SysResult {
    let p = path(p)?;
    if !uaccess::range_ok(buf, size as usize) {
        return Err(Errno::EFAULT);
    }
    let size = size.min(BUF_MAX) as usize;
    if size == 0 {
        return Ok(0);
    }
    let mut out: Vec<u8> = Vec::new();
    for name in vfs::listdir(&Ctx::current(), &p, flags & 1 != 0) {
        // Leave room for the terminator, as the reference does.
        if out.len() + name.len() + 1 < size {
            out.extend_from_slice(name.as_bytes());
            out.push(b'\n');
        }
    }
    uaccess::copy_to_user(buf, &out)?;
    Ok(out.len() as i64)
}

pub fn diskinfo(buf: u64) -> SysResult {
    let (total, free) = vfs::usage();
    uaccess::write_user(buf, &[total, free])?;
    Ok(0)
}
