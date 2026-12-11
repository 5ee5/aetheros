//! ARP for IPv4 over Ethernet: a small cache that never expires (fine for
//! the one-gateway networks we run on), replies for our own address, and a
//! blocking resolve for senders.
//!
//! Following RFC 826, a sender is added to the cache only when the packet is
//! addressed to us; other traffic just refreshes entries we already hold.
//! The cache is capped, and the gateway's entry is never the one evicted, so
//! a flood of ARP packets can neither grow the kernel heap without bound nor
//! push the gateway out.

use alloc::collections::BTreeMap;

use super::{Ip, Mac, config, eth, nic};
use crate::sched::{Interrupted, WaitQueue};
use crate::sync::IrqSpinLock;

const OP_REQUEST: u16 = 1;
const OP_REPLY: u16 = 2;

/// Most addresses the cache holds.
const CACHE_MAX: usize = 64;

static CACHE: IrqSpinLock<BTreeMap<Ip, Mac>> = IrqSpinLock::new(BTreeMap::new());
static LEARNED: WaitQueue = WaitQueue::new();

fn packet(op: u16, target_mac: Mac, target_ip: Ip) -> [u8; 28] {
    let me = nic().map(|n| n.mac()).unwrap_or_default();
    let mut p = [0u8; 28];
    p[0..2].copy_from_slice(&1u16.to_be_bytes()); // Ethernet
    p[2..4].copy_from_slice(&eth::TYPE_IPV4.to_be_bytes());
    p[4] = 6;
    p[5] = 4;
    p[6..8].copy_from_slice(&op.to_be_bytes());
    p[8..14].copy_from_slice(&me.0);
    p[14..18].copy_from_slice(&config().ip.0);
    p[18..24].copy_from_slice(&target_mac.0);
    p[24..28].copy_from_slice(&target_ip.0);
    p
}

fn request(ip: Ip) {
    eth::send(Mac::BROADCAST, eth::TYPE_ARP, &packet(OP_REQUEST, Mac::default(), ip));
}

pub fn input(p: &[u8]) {
    if p.len() < 28 || super::be16(p, 0) != 1 || super::be16(p, 2) != eth::TYPE_IPV4 {
        return;
    }
    let mut sender_mac = Mac::default();
    sender_mac.0.copy_from_slice(&p[8..14]);
    let sender_ip = Ip([p[14], p[15], p[16], p[17]]);
    let target_ip = Ip([p[24], p[25], p[26], p[27]]);
    let cfg = config();
    let ours = cfg.ip;
    let for_us = !ours.is_unspecified() && target_ip == ours;
    if !sender_ip.is_unspecified() && learn(sender_ip, sender_mac, for_us, cfg.gateway) {
        LEARNED.wake_all();
    }
    if super::be16(p, 6) == OP_REQUEST && for_us {
        eth::send(sender_mac, eth::TYPE_ARP, &packet(OP_REPLY, sender_mac, sender_ip));
    }
}

/// Records `ip` → `mac` if `ip` is already cached or the packet was
/// addressed to us, evicting some entry other than `gateway` when full.
/// Returns whether the cache changed.
fn learn(ip: Ip, mac: Mac, for_us: bool, gateway: Ip) -> bool {
    let mut cache = CACHE.lock();
    if let Some(m) = cache.get_mut(&ip) {
        *m = mac;
        return true;
    }
    if !for_us {
        return false;
    }
    if cache.len() >= CACHE_MAX {
        let victim = cache.keys().copied().find(|&k| k != gateway);
        if let Some(v) = victim {
            cache.remove(&v);
        }
    }
    cache.insert(ip, mac);
    true
}

/// The cached hardware address of `ip`; if unknown, asks for it and
/// returns `None` (never blocks: safe on the receive thread).
pub fn lookup(ip: Ip) -> Option<Mac> {
    if ip == Ip::BROADCAST {
        return Some(Mac::BROADCAST);
    }
    let m = CACHE.lock().get(&ip).copied();
    if m.is_none() {
        request(ip);
    }
    m
}

/// Resolves `ip`, asking up to three times, half a second apart.
pub fn resolve(ip: Ip) -> Result<Option<Mac>, Interrupted> {
    for _ in 0..3 {
        if let Some(m) = lookup(ip) {
            return Ok(Some(m));
        }
        if LEARNED.wait_timeout_ms(500, || CACHE.lock().contains_key(&ip))? {
            return Ok(CACHE.lock().get(&ip).copied());
        }
    }
    Ok(None)
}
