//! ICMP: answers echo requests, and `ping` for in-kernel checks.

use alloc::vec::Vec;
use core::sync::atomic::{AtomicU16, AtomicU32, Ordering};

use super::{Ip, arp, checksum, ipv4};
use crate::sched::{Interrupted, WaitQueue};

const ECHO_REPLY: u8 = 0;
const ECHO_REQUEST: u8 = 8;

/// (identifier << 16 | sequence) of the last echo reply seen.
static LAST_REPLY: AtomicU32 = AtomicU32::new(0);
static REPLIES: WaitQueue = WaitQueue::new();
static NEXT_SEQ: AtomicU16 = AtomicU16::new(1);

fn echo(kind: u8, id: u16, seq: u16, data: &[u8]) -> Vec<u8> {
    let mut m = Vec::with_capacity(8 + data.len());
    m.extend_from_slice(&[kind, 0, 0, 0]);
    m.extend_from_slice(&id.to_be_bytes());
    m.extend_from_slice(&seq.to_be_bytes());
    m.extend_from_slice(data);
    let c = checksum(&[&m]);
    m[2..4].copy_from_slice(&c.to_be_bytes());
    m
}

pub fn input(src: Ip, m: &[u8]) {
    if m.len() < 8 || checksum(&[m]) != 0 {
        return;
    }
    let (id, seq) = (super::be16(m, 4), super::be16(m, 6));
    match m[0] {
        ECHO_REQUEST => {
            ipv4::send(src, ipv4::PROTO_ICMP, &echo(ECHO_REPLY, id, seq, &m[8..]));
        }
        ECHO_REPLY => {
            LAST_REPLY.store((id as u32) << 16 | seq as u32, Ordering::Release);
            REPLIES.wake_all();
        }
        _ => {}
    }
}

/// Sends one echo request and waits up to `timeout_ms` for the reply.
pub fn ping(dst: Ip, timeout_ms: u64) -> Result<bool, Interrupted> {
    if arp::resolve(ipv4::next_hop(dst))?.is_none() {
        return Ok(false);
    }
    let (id, seq) = (0xae7u16, NEXT_SEQ.fetch_add(1, Ordering::Relaxed));
    let want = (id as u32) << 16 | seq as u32;
    ipv4::send(dst, ipv4::PROTO_ICMP, &echo(ECHO_REQUEST, id, seq, b"aetheros ping"));
    REPLIES.wait_timeout_ms(timeout_ms, || LAST_REPLY.load(Ordering::Acquire) == want)
}
