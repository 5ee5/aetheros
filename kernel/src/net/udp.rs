//! UDP: a port table of receive callbacks (run on the receive thread).

use alloc::collections::BTreeMap;
use alloc::sync::Arc;
use alloc::vec::Vec;

use super::{Ip, config, ipv4, pseudo_checksum};
use crate::sync::IrqSpinLock;

pub type Handler = Arc<dyn Fn(Ip, u16, &[u8]) + Send + Sync>;

static PORTS: IrqSpinLock<BTreeMap<u16, Handler>> = IrqSpinLock::new(BTreeMap::new());

/// Delivers datagrams for `port` to `handler` until the returned guard is
/// dropped. `None` if the port is taken.
pub fn bind(
    port: u16,
    handler: impl Fn(Ip, u16, &[u8]) + Send + Sync + 'static,
) -> Option<Binding> {
    let mut t = PORTS.lock();
    if t.contains_key(&port) {
        return None;
    }
    t.insert(port, Arc::new(handler));
    Some(Binding(port))
}

/// Binds the first free port at or above `from`.
pub fn bind_any(
    from: u16,
    handler: impl Fn(Ip, u16, &[u8]) + Send + Sync + 'static,
) -> Option<Binding> {
    let h: Handler = Arc::new(handler);
    let mut t = PORTS.lock();
    let port = (from..=u16::MAX).find(|p| !t.contains_key(p))?;
    t.insert(port, h);
    Some(Binding(port))
}

pub struct Binding(u16);

impl Binding {
    pub fn port(&self) -> u16 {
        self.0
    }
}

impl Drop for Binding {
    fn drop(&mut self) {
        let h = PORTS.lock().remove(&self.0);
        drop(h);
    }
}

pub fn send(dst: Ip, sport: u16, dport: u16, data: &[u8]) -> bool {
    let len = (8 + data.len()) as u16;
    let mut d = Vec::with_capacity(len as usize);
    d.extend_from_slice(&sport.to_be_bytes());
    d.extend_from_slice(&dport.to_be_bytes());
    d.extend_from_slice(&len.to_be_bytes());
    d.extend_from_slice(&[0, 0]);
    d.extend_from_slice(data);
    let c = match pseudo_checksum(config().ip, dst, ipv4::PROTO_UDP, &d) {
        0 => 0xffff,
        c => c,
    };
    d[6..8].copy_from_slice(&c.to_be_bytes());
    ipv4::send(dst, ipv4::PROTO_UDP, &d)
}

pub fn input(src: Ip, dst: Ip, d: &[u8]) {
    if d.len() < 8 {
        return;
    }
    let len = super::be16(d, 4) as usize;
    if len < 8 || len > d.len() {
        return;
    }
    let d = &d[..len];
    // A zero checksum means the sender did not compute one.
    if super::be16(d, 6) != 0 && pseudo_checksum(src, dst, ipv4::PROTO_UDP, d) != 0 {
        return;
    }
    let (sport, dport) = (super::be16(d, 0), super::be16(d, 2));
    let h = PORTS.lock().get(&dport).cloned();
    if let Some(h) = h {
        h(src, sport, &d[8..]);
    }
}
