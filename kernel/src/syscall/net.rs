//! socket/connect/send/recv/dns_resolve, with the reference's results:
//! failures of the network itself are a bare -1, a silent peer makes a
//! read give up with -EAGAIN after 30 s, and end of stream is 0.

use super::{Errno, SysResult};
use crate::mem::uaccess;
use crate::net::socket::Socket;
use crate::net::tcp::TcpError;
use crate::net::{Ip, dns};
use crate::proc::{self, fd::Fd};

const CHUNK: usize = 512;

fn socket_fd(fd: u64) -> Result<alloc::sync::Arc<Socket>, Errno> {
    if fd >= proc::fd::MAX_FDS as u64 {
        return Err(Errno::EBADF);
    }
    match proc::current().ok_or(Errno::EBADF)?.fds.lock().get(fd) {
        Some(Fd::Socket(s)) => Ok(s),
        _ => Err(Errno::EBADF),
    }
}

pub fn socket() -> SysResult {
    let p = proc::current().ok_or(Errno::EBADF)?;
    let fd = p.fds.lock().alloc(Fd::Socket(Socket::new())).ok_or(Errno::EMFILE)?;
    Ok(fd as i64)
}

/// `struct sockaddr_in`: family u16, port u16 (big endian), addr (network
/// order), 8 bytes of padding.
pub fn connect(fd: u64, addr: u64) -> SysResult {
    let s = socket_fd(fd)?;
    let mut sa = [0u8; 16];
    uaccess::copy_from_user(&mut sa, addr)?;
    let port = u16::from_be_bytes([sa[2], sa[3]]);
    let ip = Ip([sa[4], sa[5], sa[6], sa[7]]);
    match s.connect(ip, port) {
        Ok(()) => Ok(0),
        Err(TcpError::Interrupted) => Err(Errno::EINTR),
        Err(_) => Err(Errno::EPERM),
    }
}

pub fn send(fd: u64, buf: u64, len: u64) -> SysResult {
    if !uaccess::range_ok(buf, len as usize) {
        return Err(Errno::EFAULT);
    }
    let s = socket_fd(fd)?;
    let mut done = 0u64;
    let mut kbuf = [0u8; CHUNK];
    while done < len {
        let n = ((len - done) as usize).min(CHUNK);
        if uaccess::copy_from_user(&mut kbuf[..n], buf + done).is_err() {
            return if done > 0 { Ok(done as i64) } else { Err(Errno::EFAULT) };
        }
        match s.send(&kbuf[..n]) {
            Ok(w) => {
                done += w as u64;
                if w < n {
                    break;
                }
            }
            Err(_) if done > 0 => break,
            Err(TcpError::Interrupted) => return Err(Errno::EINTR),
            Err(_) => return Err(Errno::EPERM),
        }
    }
    Ok(done as i64)
}

pub fn recv(fd: u64, buf: u64, len: u64) -> SysResult {
    if !uaccess::range_ok(buf, len as usize) {
        return Err(Errno::EFAULT);
    }
    if len == 0 {
        return Ok(0);
    }
    recv_into(&*socket_fd(fd)?, buf, len)
}

/// One chunk from the socket into user memory (also `read` on a socket).
pub fn recv_into(s: &Socket, buf: u64, len: u64) -> SysResult {
    let mut kbuf = [0u8; CHUNK];
    let n = (len as usize).min(CHUNK);
    match s.recv(&mut kbuf[..n]) {
        Ok(n) => {
            uaccess::copy_to_user(buf, &kbuf[..n])?;
            Ok(n as i64)
        }
        Err(TcpError::Timeout) => Err(Errno::EAGAIN),
        Err(TcpError::Interrupted) => Err(Errno::EINTR),
        // A reset or vanished connection reads as end of stream.
        Err(_) => Ok(0),
    }
}

pub fn dns_resolve(host: u64, ip_out: u64) -> SysResult {
    let name = uaccess::read_cstr(host, 255).map_err(|_| Errno::EFAULT)?;
    if !uaccess::range_ok(ip_out, 4) {
        return Err(Errno::EFAULT);
    }
    match dns::resolve(&name) {
        Ok(ip) => {
            uaccess::copy_to_user(ip_out, &ip.0)?;
            Ok(0)
        }
        Err(dns::DnsError::Interrupted) => Err(Errno::EINTR),
        Err(_) => Err(Errno::EPERM),
    }
}
