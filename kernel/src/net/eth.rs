//! Ethernet II framing.

use alloc::vec::Vec;

use super::{Mac, arp, ipv4, nic};

pub const TYPE_IPV4: u16 = 0x0800;
pub const TYPE_ARP: u16 = 0x0806;
pub const HEADER: usize = 14;

/// Sends `payload` to `dst` as one frame.
pub fn send(dst: Mac, ethertype: u16, payload: &[u8]) -> bool {
    let Some(nic) = nic() else { return false };
    let mut f = Vec::with_capacity(HEADER + payload.len());
    f.extend_from_slice(&dst.0);
    f.extend_from_slice(&nic.mac().0);
    f.extend_from_slice(&ethertype.to_be_bytes());
    f.extend_from_slice(payload);
    nic.send(&f)
}

/// Handles one received frame.
pub fn input(frame: &[u8]) {
    if frame.len() < HEADER {
        return;
    }
    let payload = &frame[HEADER..];
    match super::be16(frame, 12) {
        TYPE_ARP => arp::input(payload),
        TYPE_IPV4 => ipv4::input(payload),
        _ => {}
    }
}
