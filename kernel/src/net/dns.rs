//! Stub resolver: one A query to the DHCP-supplied server over UDP.
//! Dotted-quad names resolve to themselves without a query.

use alloc::sync::Arc;
use alloc::vec::Vec;

use super::{Ip, arp, config, ipv4, udp};
use crate::sched::{Interrupted, WaitQueue};
use crate::sync::IrqSpinLock;

const PORT: u16 = 53;
const TYPE_A: u16 = 1;
const CLASS_IN: u16 = 1;

/// Source ports are picked at random from here up.
const EPHEMERAL: u16 = 49152;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DnsError {
    BadName,
    NoServer,
    Timeout,
    NotFound,
    Interrupted,
}

impl From<Interrupted> for DnsError {
    fn from(_: Interrupted) -> Self {
        DnsError::Interrupted
    }
}

/// Builds a recursive A query for `name`.
pub fn query(id: u16, name: &str) -> Result<Vec<u8>, DnsError> {
    let name = name.strip_suffix('.').unwrap_or(name);
    if name.is_empty() || name.len() > 253 {
        return Err(DnsError::BadName);
    }
    let mut q = Vec::with_capacity(18 + name.len());
    q.extend_from_slice(&id.to_be_bytes());
    q.extend_from_slice(&0x0100u16.to_be_bytes()); // RD
    q.extend_from_slice(&[0, 1, 0, 0, 0, 0, 0, 0]); // 1 question
    for label in name.split('.') {
        if label.is_empty() || label.len() > 63 {
            return Err(DnsError::BadName);
        }
        q.push(label.len() as u8);
        q.extend_from_slice(label.as_bytes());
    }
    q.push(0);
    q.extend_from_slice(&TYPE_A.to_be_bytes());
    q.extend_from_slice(&CLASS_IN.to_be_bytes());
    Ok(q)
}

/// Offset just past the (possibly compressed) name at `at`.
fn skip_name(m: &[u8], mut at: usize) -> Option<usize> {
    loop {
        let len = *m.get(at)?;
        match len {
            0 => return Some(at + 1),
            l if l & 0xc0 == 0xc0 => return Some(at + 2),
            l if l & 0xc0 == 0 => at += 1 + l as usize,
            _ => return None,
        }
    }
}

/// Extracts the first A record from a response to `query` (as built by
/// [`query`]). The response must carry the query's ID and repeat its
/// question exactly. `Ok(None)`: a valid answer without an address
/// (NXDOMAIN, or only CNAMEs).
pub fn parse(m: &[u8], query: &[u8]) -> Option<Option<Ip>> {
    let question = query.get(12..)?;
    if m.len() < 12
        || m[0..2] != query[0..2]
        || super::be16(m, 2) & 0x8000 == 0
        || super::be16(m, 4) != 1
        || m.get(12..12 + question.len())? != question
    {
        return None;
    }
    let an = super::be16(m, 6);
    let mut at = 12 + question.len();
    for _ in 0..an {
        at = skip_name(m, at)?;
        let rr = m.get(at..at + 10)?;
        let (ty, class, rdlen) =
            (super::be16(rr, 0), super::be16(rr, 2), super::be16(rr, 8) as usize);
        at += 10;
        let rdata = m.get(at..at + rdlen)?;
        if ty == TYPE_A && class == CLASS_IN && rdlen == 4 {
            return Some(Some(Ip([rdata[0], rdata[1], rdata[2], rdata[3]])));
        }
        at += rdlen;
    }
    Some(None)
}

/// Binds a random ephemeral port, so that a forged reply has to guess it
/// as well as the query ID.
fn bind_random(
    handler: impl Fn(Ip, u16, &[u8]) + Send + Sync + Clone + 'static,
) -> Option<udp::Binding> {
    for _ in 0..16 {
        let port = EPHEMERAL + (crate::arch::x86_64::cpu::random_u64() % (1 << 14)) as u16;
        if let Some(b) = udp::bind(port, handler.clone()) {
            return Some(b);
        }
    }
    udp::bind_any(EPHEMERAL, handler)
}

/// Resolves `name` to an IPv4 address: three tries, a second each.
pub fn resolve(name: &str) -> Result<Ip, DnsError> {
    if let Some(ip) = Ip::parse(name) {
        return Ok(ip);
    }
    let server = config().dns;
    if server.is_unspecified() {
        return Err(DnsError::NoServer);
    }
    let q = Arc::new(query(crate::arch::x86_64::cpu::random_u64() as u16, name)?);
    let answer: Arc<IrqSpinLock<Option<Option<Ip>>>> = Arc::new(IrqSpinLock::new(None));
    let arrived = Arc::new(WaitQueue::new());
    let binding = {
        let (answer, arrived, q) = (answer.clone(), arrived.clone(), q.clone());
        let handler = move |src, sport, data: &[u8]| {
            if src == server
                && sport == PORT
                && let Some(a) = parse(data, &q)
            {
                *answer.lock() = Some(a);
                arrived.wake_all();
            }
        };
        bind_random(handler).ok_or(DnsError::NoServer)?
    };
    if arp::resolve(ipv4::next_hop(server))?.is_none() {
        return Err(DnsError::Timeout);
    }
    for _ in 0..3 {
        udp::send(server, binding.port(), PORT, &q);
        if arrived.wait_timeout_ms(1000, || answer.lock().is_some())? {
            break;
        }
    }
    let result = *answer.lock();
    match result {
        Some(Some(ip)) => Ok(ip),
        Some(None) => Err(DnsError::NotFound),
        None => Err(DnsError::Timeout),
    }
}
