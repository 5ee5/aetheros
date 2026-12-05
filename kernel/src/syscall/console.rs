//! fd 0/1/2 on the console (until file descriptors arrive with the VFS).

use super::{Errno, SysResult};
use crate::console::input;
use crate::mem::uaccess;

const CHUNK: usize = 512;

pub fn write(fd: u64, buf: u64, len: u64) -> SysResult {
    if fd != 1 && fd != 2 {
        return Err(Errno::EBADF);
    }
    if !uaccess::range_ok(buf, len as usize) {
        return Err(Errno::EFAULT);
    }
    let mut done = 0u64;
    let mut kbuf = [0u8; CHUNK];
    while done < len {
        let n = ((len - done) as usize).min(CHUNK);
        if uaccess::copy_from_user(&mut kbuf[..n], buf + done).is_err() {
            return if done > 0 { Ok(done as i64) } else { Err(Errno::EFAULT) };
        }
        crate::console::write_bytes(&kbuf[..n]);
        done += n as u64;
    }
    Ok(done as i64)
}

/// Line-based console read: returns at a newline (`\r` becomes `\n`),
/// when `len` bytes are in, or 0 on Ctrl+D at the start of a line.
pub fn read(fd: u64, buf: u64, len: u64) -> SysResult {
    if fd != 0 {
        return Err(Errno::EBADF);
    }
    if !uaccess::range_ok(buf, len as usize) {
        return Err(Errno::EFAULT);
    }
    let len = (len as usize).min(4096);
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
