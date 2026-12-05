//! IPv4: 20-byte headers, no options, no fragmentation (we set DF and drop
//! fragments we receive).

use alloc::vec::Vec;
use core::sync::atomic::{AtomicU16, Ordering};

use super::{Ip, arp, checksum, config, eth, icmp, tcp, udp};

pub const PROTO_ICMP: u8 = 1;
pub const PROTO_TCP: u8 = 6;
pub const PROTO_UDP: u8 = 17;
pub const HEADER: usize = 20;
/// Largest payload that fits one Ethernet frame.
pub const MTU_PAYLOAD: usize = 1500 - HEADER;

static NEXT_ID: AtomicU16 = AtomicU16::new(1);

/// Where a packet for `dst` goes first: `dst` itself on the local subnet
/// (or with no gateway), the gateway otherwise.
pub fn next_hop(dst: Ip) -> Ip {
    let c = config();
    let mask = c.netmask.to_u32();
    let local = dst == Ip::BROADCAST || (dst.to_u32() & mask) == (c.ip.to_u32() & mask);
    if local || c.gateway.is_unspecified() { dst } else { c.gateway }
}

/// Sends one datagram. Fails (without blocking) if the next hop's hardware
/// address is not known yet: callers that may block resolve it first with
/// [`arp::resolve`].
pub fn send(dst: Ip, proto: u8, payload: &[u8]) -> bool {
    if payload.len() > MTU_PAYLOAD {
        return false;
    }
    let Some(mac) = arp::lookup(next_hop(dst)) else { return false };
    let src = config().ip;
    let total = (HEADER + payload.len()) as u16;
    let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
    let mut h = [0u8; HEADER];
    h[0] = 0x45;
    h[2..4].copy_from_slice(&total.to_be_bytes());
    h[4..6].copy_from_slice(&id.to_be_bytes());
    h[6] = 0x40; // don't fragment
    h[8] = 64;
    h[9] = proto;
    h[12..16].copy_from_slice(&src.0);
    h[16..20].copy_from_slice(&dst.0);
    let c = checksum(&[&h]);
    h[10..12].copy_from_slice(&c.to_be_bytes());
    let mut pkt = Vec::with_capacity(total as usize);
    pkt.extend_from_slice(&h);
    pkt.extend_from_slice(payload);
    eth::send(mac, eth::TYPE_IPV4, &pkt)
}

pub fn input(p: &[u8]) {
    if p.len() < HEADER || p[0] >> 4 != 4 {
        return;
    }
    let ihl = (p[0] & 0xf) as usize * 4;
    let total = super::be16(p, 2) as usize;
    if ihl < HEADER || total < ihl || total > p.len() || checksum(&[&p[..ihl]]) != 0 {
        return;
    }
    // More-fragments or a fragment offset: we do not reassemble.
    if super::be16(p, 6) & 0x3fff != 0 {
        return;
    }
    let src = Ip([p[12], p[13], p[14], p[15]]);
    let dst = Ip([p[16], p[17], p[18], p[19]]);
    let ours = config().ip;
    // Until DHCP finishes we have no address and take what comes.
    if !ours.is_unspecified() && dst != ours && dst != Ip::BROADCAST {
        return;
    }
    let payload = &p[ihl..total];
    match p[9] {
        PROTO_ICMP => icmp::input(src, payload),
        PROTO_TCP => tcp::input(src, dst, payload),
        PROTO_UDP => udp::input(src, dst, payload),
        _ => {}
    }
}
