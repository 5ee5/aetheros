//! DHCP client (RFC 2131): DISCOVER, OFFER, REQUEST, ACK, once at boot.
//! The lease is not renewed: QEMU's leases outlive any test run.

use alloc::sync::Arc;
use alloc::vec::Vec;

use super::{Config, Ip, nic, udp};
use crate::sched::WaitQueue;
use crate::sync::IrqSpinLock;

const CLIENT_PORT: u16 = 68;
const SERVER_PORT: u16 = 67;
const MAGIC: [u8; 4] = [99, 130, 83, 99];

const DISCOVER: u8 = 1;
const OFFER: u8 = 2;
const REQUEST: u8 = 3;
const ACK: u8 = 5;
const NAK: u8 = 6;

const OPT_NETMASK: u8 = 1;
const OPT_ROUTER: u8 = 3;
const OPT_DNS: u8 = 6;
const OPT_REQUESTED_IP: u8 = 50;
const OPT_MSG_TYPE: u8 = 53;
const OPT_SERVER_ID: u8 = 54;
const OPT_PARAMS: u8 = 55;
const OPT_END: u8 = 255;

fn message(xid: u32, kind: u8, extra: &[(u8, &[u8])]) -> Vec<u8> {
    let mut m = alloc::vec![0u8; 236];
    m[0] = 1; // BOOTREQUEST
    m[1] = 1; // Ethernet
    m[2] = 6;
    m[4..8].copy_from_slice(&xid.to_be_bytes());
    m[10] = 0x80; // ask for broadcast replies: we have no address yet
    if let Some(n) = nic() {
        m[28..34].copy_from_slice(&n.mac().0);
    }
    m.extend_from_slice(&MAGIC);
    m.extend_from_slice(&[OPT_MSG_TYPE, 1, kind]);
    for (code, data) in extra {
        m.push(*code);
        m.push(data.len() as u8);
        m.extend_from_slice(data);
    }
    m.extend_from_slice(&[OPT_PARAMS, 3, OPT_NETMASK, OPT_ROUTER, OPT_DNS, OPT_END]);
    m
}

/// A parsed server reply.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Reply {
    pub kind: u8,
    pub yiaddr: Ip,
    pub server: Ip,
    pub netmask: Ip,
    pub router: Ip,
    pub dns: Ip,
}

/// Parses a BOOTREPLY for transaction `xid`.
pub fn parse(m: &[u8], xid: u32) -> Option<Reply> {
    if m.len() < 240 || m[0] != 2 || super::be32(m, 4) != xid || m[236..240] != MAGIC {
        return None;
    }
    let ip_at = |o: usize| Ip([m[o], m[o + 1], m[o + 2], m[o + 3]]);
    let mut r = Reply { yiaddr: ip_at(16), ..Reply::default() };
    let mut i = 240;
    while i < m.len() {
        let code = m[i];
        if code == OPT_END {
            break;
        }
        if code == 0 {
            i += 1;
            continue;
        }
        let len = *m.get(i + 1)? as usize;
        let data = m.get(i + 2..i + 2 + len)?;
        let first_ip = || (len >= 4).then(|| Ip([data[0], data[1], data[2], data[3]]));
        match code {
            OPT_MSG_TYPE if len == 1 => r.kind = data[0],
            OPT_SERVER_ID => r.server = first_ip().unwrap_or_default(),
            OPT_NETMASK => r.netmask = first_ip().unwrap_or_default(),
            OPT_ROUTER => r.router = first_ip().unwrap_or_default(),
            OPT_DNS => r.dns = first_ip().unwrap_or_default(),
            _ => {}
        }
        i += 2 + len;
    }
    (r.kind != 0).then_some(r)
}

/// Runs the exchange (three tries, two seconds each) and returns the lease.
pub fn configure() -> Option<Config> {
    let xid = crate::arch::x86_64::time::rdtsc() as u32 ^ 0xae70_5000;
    let replies: Arc<IrqSpinLock<Vec<Reply>>> = Arc::new(IrqSpinLock::new(Vec::new()));
    let arrived = Arc::new(WaitQueue::new());
    let _binding = {
        let (replies, arrived) = (replies.clone(), arrived.clone());
        udp::bind(CLIENT_PORT, move |_, _, data| {
            if let Some(r) = parse(data, xid) {
                replies.lock().push(r);
                arrived.wake_all();
            }
        })?
    };
    let wait_for = |kinds: &[u8]| -> Option<Reply> {
        let mut found = None;
        let _ = arrived.wait_timeout_ms(2000, || {
            let mut q = replies.lock();
            if let Some(i) = q.iter().position(|r| kinds.contains(&r.kind)) {
                found = Some(q.remove(i));
            }
            found.is_some()
        });
        found
    };
    for _ in 0..3 {
        udp::send(Ip::BROADCAST, CLIENT_PORT, SERVER_PORT, &message(xid, DISCOVER, &[]));
        let Some(offer) = wait_for(&[OFFER]) else { continue };
        let req = message(
            xid,
            REQUEST,
            &[(OPT_REQUESTED_IP, &offer.yiaddr.0), (OPT_SERVER_ID, &offer.server.0)],
        );
        udp::send(Ip::BROADCAST, CLIENT_PORT, SERVER_PORT, &req);
        match wait_for(&[ACK, NAK]) {
            Some(ack) if ack.kind == ACK => {
                return Some(Config {
                    ip: ack.yiaddr,
                    netmask: if ack.netmask.is_unspecified() { offer.netmask } else { ack.netmask },
                    gateway: if ack.router.is_unspecified() { offer.router } else { ack.router },
                    dns: if ack.dns.is_unspecified() { offer.dns } else { ack.dns },
                });
            }
            _ => continue,
        }
    }
    None
}
