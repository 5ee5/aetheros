//! TCP, active open only (we are always the client). Sends are
//! stop-and-wait: one segment at a time, at most the peer's window, resent
//! with a doubling timeout until acknowledged. Received data goes into a
//! 32 KiB buffer whose free space is the window we advertise, so nothing
//! the peer sends is ever dropped for lack of room.

use alloc::collections::VecDeque;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU16, Ordering};

use super::{Ip, arp, config, ipv4, pseudo_checksum};
use crate::arch::x86_64::time;
use crate::sched::{Interrupted, WaitQueue};
use crate::sync::IrqSpinLock;

const FIN: u8 = 0x01;
const SYN: u8 = 0x02;
const RST: u8 = 0x04;
const PSH: u8 = 0x08;
const ACK: u8 = 0x10;

const HEADER: usize = 20;
pub const MSS: usize = 1460;
const RX_BUF: usize = 32 * 1024;
const RTO_MS: u64 = 300;
const RETRIES: u32 = 6;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum State {
    SynSent,
    Established,
    /// The peer sent FIN; we may still send.
    CloseWait,
    Closed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TcpError {
    /// No route / no answer to ARP or SYN.
    Unreachable,
    Refused,
    Reset,
    Timeout,
    NotConnected,
    Interrupted,
}

impl From<Interrupted> for TcpError {
    fn from(_: Interrupted) -> Self {
        TcpError::Interrupted
    }
}

/// `a >= b` in sequence space (which wraps).
pub fn seq_ge(a: u32, b: u32) -> bool {
    a.wrapping_sub(b) as i32 >= 0
}

fn seq_gt(a: u32, b: u32) -> bool {
    a != b && seq_ge(a, b)
}

struct Tcb {
    state: State,
    /// Oldest unacknowledged and next sequence number to send.
    snd_una: u32,
    snd_nxt: u32,
    /// The peer's advertised window.
    snd_wnd: u16,
    rcv_nxt: u32,
    rx: VecDeque<u8>,
    /// Window we last advertised (to know when to send an update).
    adv_wnd: u16,
    peer_fin: bool,
    reset: bool,
}

impl Tcb {
    fn window(&self) -> u16 {
        (RX_BUF - self.rx.len()).min(u16::MAX as usize) as u16
    }
}

pub struct Conn {
    remote: Ip,
    rport: u16,
    lport: u16,
    tcb: IrqSpinLock<Tcb>,
    /// Woken on every state change, ACK, and arrival of data.
    changed: WaitQueue,
}

static CONNS: IrqSpinLock<Vec<Arc<Conn>>> = IrqSpinLock::new(Vec::new());
static NEXT_PORT: AtomicU16 = AtomicU16::new(49152);

fn alloc_port(conns: &[Arc<Conn>]) -> u16 {
    loop {
        let p = NEXT_PORT.fetch_add(1, Ordering::Relaxed);
        if p < 49152 {
            NEXT_PORT.store(49152, Ordering::Relaxed);
            continue;
        }
        if !conns.iter().any(|c| c.lport == p) {
            return p;
        }
    }
}

/// The header fields of an outgoing segment.
pub struct Segment {
    pub src: Ip,
    pub dst: Ip,
    pub sport: u16,
    pub dport: u16,
    pub seq: u32,
    pub ack: u32,
    pub flags: u8,
    pub window: u16,
}

impl Segment {
    /// Header (with an MSS option on SYNs), then `data`, checksummed.
    pub fn build(&self, data: &[u8]) -> Vec<u8> {
        let opts: &[u8] =
            if self.flags & SYN != 0 { &[2, 4, (MSS >> 8) as u8, MSS as u8] } else { &[] };
        let hlen = HEADER + opts.len();
        let mut s = Vec::with_capacity(hlen + data.len());
        s.extend_from_slice(&self.sport.to_be_bytes());
        s.extend_from_slice(&self.dport.to_be_bytes());
        s.extend_from_slice(&self.seq.to_be_bytes());
        s.extend_from_slice(&self.ack.to_be_bytes());
        s.push(((hlen / 4) as u8) << 4);
        s.push(self.flags);
        s.extend_from_slice(&self.window.to_be_bytes());
        s.extend_from_slice(&[0, 0, 0, 0]); // checksum, urgent
        s.extend_from_slice(opts);
        s.extend_from_slice(data);
        let c = pseudo_checksum(self.src, self.dst, ipv4::PROTO_TCP, &s);
        s[16..18].copy_from_slice(&c.to_be_bytes());
        s
    }
}

impl Conn {
    /// Sends one segment at `seq` with the current ACK and window.
    fn emit(&self, t: &mut Tcb, seq: u32, flags: u8, data: &[u8]) {
        let flags = if t.state == State::SynSent { flags } else { flags | ACK };
        t.adv_wnd = t.window();
        let s = Segment {
            src: config().ip,
            dst: self.remote,
            sport: self.lport,
            dport: self.rport,
            seq,
            ack: t.rcv_nxt,
            flags,
            window: t.adv_wnd,
        }
        .build(data);
        ipv4::send(self.remote, ipv4::PROTO_TCP, &s);
    }

    pub fn state(&self) -> State {
        self.tcb.lock().state
    }

    /// Sends `data`, returning how much the peer acknowledged. Fails only
    /// if nothing at all got through.
    pub fn send(&self, data: &[u8]) -> Result<usize, TcpError> {
        let mut done = 0;
        while done < data.len() {
            match self.send_segment(&data[done..]) {
                Ok(n) => done += n,
                Err(e) if done == 0 => return Err(e),
                Err(_) => break,
            }
        }
        Ok(done)
    }

    /// Sends (and resends) one segment's worth of `data` until it is
    /// acknowledged.
    fn send_segment(&self, data: &[u8]) -> Result<usize, TcpError> {
        // Wait (bounded) for the peer to open its window.
        self.changed.wait_timeout_ms(30_000, || {
            let t = self.tcb.lock();
            t.snd_wnd > 0 || !matches!(t.state, State::Established | State::CloseWait)
        })?;
        let (start, len) = {
            let t = self.tcb.lock();
            match t.state {
                State::Established | State::CloseWait => {}
                _ if t.reset => return Err(TcpError::Reset),
                _ => return Err(TcpError::NotConnected),
            }
            if t.snd_wnd == 0 {
                return Err(TcpError::Timeout);
            }
            (t.snd_nxt, data.len().min(MSS).min(t.snd_wnd as usize))
        };
        let end = start.wrapping_add(len as u32);
        for attempt in 0..RETRIES {
            {
                let mut t = self.tcb.lock();
                self.emit(&mut t, start, PSH, &data[..len]);
                t.snd_nxt = end;
            }
            let acked = self.changed.wait_timeout_ms(RTO_MS << attempt, || {
                let t = self.tcb.lock();
                seq_ge(t.snd_una, end) || t.reset || t.state == State::Closed
            })?;
            let t = self.tcb.lock();
            if seq_ge(t.snd_una, end) {
                return Ok(len);
            }
            if t.reset {
                return Err(TcpError::Reset);
            }
            if acked {
                return Err(TcpError::NotConnected);
            }
        }
        Err(TcpError::Timeout)
    }

    /// Waits up to `timeout_ms` for data. `Ok(0)` is end of stream.
    pub fn recv(&self, out: &mut [u8], timeout_ms: u64) -> Result<usize, TcpError> {
        let ready = self.changed.wait_timeout_ms(timeout_ms, || {
            let t = self.tcb.lock();
            !t.rx.is_empty() || t.peer_fin || t.reset || t.state == State::Closed
        })?;
        let mut t = self.tcb.lock();
        if t.rx.is_empty() {
            return match () {
                _ if t.reset => Err(TcpError::Reset),
                _ if t.peer_fin || t.state == State::Closed => Ok(0),
                _ if !ready => Err(TcpError::Timeout),
                _ => Ok(0),
            };
        }
        let n = out.len().min(t.rx.len());
        for (dst, src) in out.iter_mut().zip(t.rx.drain(..n)) {
            *dst = src;
        }
        // Reopen a window we had nearly closed rather than wait for the
        // peer's persist timer.
        if (t.adv_wnd as usize) < MSS && t.window() as usize >= RX_BUF / 2 && !t.peer_fin {
            let seq = t.snd_nxt;
            self.emit(&mut t, seq, 0, &[]);
        }
        Ok(n)
    }

    /// Sends FIN (if still connected) and forgets the connection. Late
    /// segments from the peer are then ignored.
    pub fn close(&self) {
        {
            let mut t = self.tcb.lock();
            if matches!(t.state, State::Established | State::CloseWait) {
                let seq = t.snd_nxt;
                self.emit(&mut t, seq, FIN, &[]);
                t.snd_nxt = seq.wrapping_add(1);
            }
            t.state = State::Closed;
        }
        CONNS.lock().retain(|c| !core::ptr::eq(&**c, self));
        self.changed.wake_all();
    }
}

/// Opens a connection to `remote:port`: SYN resent with a doubling
/// timeout, about 19 s in all before giving up.
pub fn connect(remote: Ip, port: u16) -> Result<Arc<Conn>, TcpError> {
    if config().ip.is_unspecified() {
        return Err(TcpError::Unreachable);
    }
    if arp::resolve(ipv4::next_hop(remote))?.is_none() {
        return Err(TcpError::Unreachable);
    }
    let isn = time::rdtsc() as u32;
    let conn = {
        let mut conns = CONNS.lock();
        let c = Arc::new(Conn {
            remote,
            rport: port,
            lport: alloc_port(&conns),
            tcb: IrqSpinLock::new(Tcb {
                state: State::SynSent,
                snd_una: isn,
                snd_nxt: isn.wrapping_add(1),
                snd_wnd: 0,
                rcv_nxt: 0,
                rx: VecDeque::new(),
                adv_wnd: 0,
                peer_fin: false,
                reset: false,
            }),
            changed: WaitQueue::new(),
        });
        conns.push(c.clone());
        c
    };
    let mut result = Err(TcpError::Timeout);
    for attempt in 0..RETRIES {
        {
            let mut t = conn.tcb.lock();
            conn.emit(&mut t, isn, SYN, &[]);
        }
        let woke =
            conn.changed.wait_timeout_ms(RTO_MS << attempt, || conn.state() != State::SynSent);
        if let Err(e) = woke {
            result = Err(e.into());
            break;
        }
        let t = conn.tcb.lock();
        match t.state {
            State::SynSent => continue,
            State::Established | State::CloseWait => {
                drop(t);
                return Ok(conn);
            }
            State::Closed => {
                result = Err(if t.reset { TcpError::Refused } else { TcpError::NotConnected });
                break;
            }
        }
    }
    conn.close();
    result
}

/// Handles one received segment (receive thread).
pub fn input(src: Ip, dst: Ip, s: &[u8]) {
    if s.len() < HEADER || pseudo_checksum(src, dst, ipv4::PROTO_TCP, s) != 0 {
        return;
    }
    let off = (s[12] >> 4) as usize * 4;
    if off < HEADER || off > s.len() {
        return;
    }
    let (sport, dport) = (super::be16(s, 0), super::be16(s, 2));
    let (seq, ack) = (super::be32(s, 4), super::be32(s, 8));
    let flags = s[13];
    let window = super::be16(s, 14);
    let data = &s[off..];

    let conn = CONNS
        .lock()
        .iter()
        .find(|c| c.remote == src && c.rport == sport && c.lport == dport)
        .cloned();
    let Some(c) = conn else { return };
    let mut t = c.tcb.lock();
    match t.state {
        State::SynSent => {
            if flags & RST != 0 {
                // Only an RST acknowledging our SYN is believed.
                if flags & ACK != 0 && ack == t.snd_nxt {
                    t.reset = true;
                    t.state = State::Closed;
                }
            } else if flags & (SYN | ACK) == SYN | ACK && ack == t.snd_nxt {
                t.rcv_nxt = seq.wrapping_add(1);
                t.snd_una = ack;
                t.snd_wnd = window;
                t.state = State::Established;
                let n = t.snd_nxt;
                c.emit(&mut t, n, 0, &[]);
            }
        }
        State::Established | State::CloseWait => {
            if flags & RST != 0 {
                // Accept a reset only if it is in our receive window.
                if seq.wrapping_sub(t.rcv_nxt) <= t.window() as u32 {
                    t.reset = true;
                    t.state = State::Closed;
                }
            } else {
                if flags & ACK != 0 && seq_gt(ack, t.snd_una) && seq_ge(t.snd_nxt, ack) {
                    t.snd_una = ack;
                }
                if flags & ACK != 0 && seq_ge(ack, t.snd_una) {
                    t.snd_wnd = window;
                }
                let mut need_ack = false;
                if !data.is_empty() || flags & FIN != 0 {
                    need_ack = true;
                    // Drop what we already have from the front of the segment.
                    let skip = t.rcv_nxt.wrapping_sub(seq) as usize;
                    if seq_ge(t.rcv_nxt, seq) && skip <= data.len() && t.state == State::Established
                    {
                        let fresh = &data[skip..];
                        let take = fresh.len().min(t.window() as usize);
                        t.rx.extend(&fresh[..take]);
                        t.rcv_nxt = t.rcv_nxt.wrapping_add(take as u32);
                        // A FIN counts only once everything before it is in.
                        if flags & FIN != 0 && take == fresh.len() {
                            t.rcv_nxt = t.rcv_nxt.wrapping_add(1);
                            t.peer_fin = true;
                            t.state = State::CloseWait;
                        }
                    }
                }
                if need_ack {
                    let n = t.snd_nxt;
                    c.emit(&mut t, n, 0, &[]);
                }
            }
        }
        State::Closed => {}
    }
    drop(t);
    c.changed.wake_all();
}
