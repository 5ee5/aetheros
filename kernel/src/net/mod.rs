//! TCP/IPv4 over Ethernet: ARP, IPv4 (no fragments), ICMP echo, UDP, DHCP,
//! a DNS stub resolver and a small TCP. One kernel thread ("net-rx")
//! drains the NIC and runs every input handler; senders run on the
//! calling thread and wait for replies on wait queues.

pub mod arp;
pub mod dhcp;
pub mod dns;
pub mod eth;
pub mod icmp;
pub mod ipv4;
pub mod socket;
pub mod tcp;
pub mod udp;

mod tests;

use alloc::sync::Arc;
use core::fmt;

use crate::sync::IrqSpinLock;

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Default)]
pub struct Mac(pub [u8; 6]);

impl Mac {
    pub const BROADCAST: Mac = Mac([0xff; 6]);
}

impl fmt::Display for Mac {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let m = self.0;
        write!(f, "{:02x}:{:02x}:{:02x}:{:02x}:{:02x}:{:02x}", m[0], m[1], m[2], m[3], m[4], m[5])
    }
}

/// An IPv4 address, stored in network byte order (as on the wire and as
/// `sockaddr_in.sin_addr` holds it).
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Default)]
pub struct Ip(pub [u8; 4]);

impl Ip {
    pub const UNSPECIFIED: Ip = Ip([0; 4]);
    pub const BROADCAST: Ip = Ip([255; 4]);

    pub fn is_unspecified(self) -> bool {
        self == Self::UNSPECIFIED
    }

    pub fn to_u32(self) -> u32 {
        u32::from_be_bytes(self.0)
    }

    /// Parses dotted-quad notation ("10.0.2.2").
    pub fn parse(s: &str) -> Option<Ip> {
        let mut out = [0u8; 4];
        let mut parts = s.split('.');
        for b in &mut out {
            let p = parts.next()?;
            if p.is_empty() || p.len() > 3 || !p.bytes().all(|c| c.is_ascii_digit()) {
                return None;
            }
            *b = p.parse().ok()?;
        }
        parts.next().is_none().then_some(Ip(out))
    }
}

impl fmt::Display for Ip {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let [a, b, c, d] = self.0;
        write!(f, "{a}.{b}.{c}.{d}")
    }
}

impl fmt::Debug for Ip {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
}

/// A network interface driver.
pub trait Nic: Send + Sync {
    fn mac(&self) -> Mac;
    /// Queues one Ethernet frame (without CRC). False if it could not.
    fn send(&self, frame: &[u8]) -> bool;
    /// Copies the next received frame into `buf`, if there is one.
    fn recv(&self, buf: &mut [u8]) -> Option<usize>;
}

/// Addresses learned from DHCP.
#[derive(Clone, Copy, Default, Debug)]
pub struct Config {
    pub ip: Ip,
    pub netmask: Ip,
    pub gateway: Ip,
    pub dns: Ip,
}

static NIC: spin::Once<Arc<dyn Nic>> = spin::Once::new();
static CONFIG: IrqSpinLock<Config> = IrqSpinLock::new(Config {
    ip: Ip::UNSPECIFIED,
    netmask: Ip::UNSPECIFIED,
    gateway: Ip::UNSPECIFIED,
    dns: Ip::UNSPECIFIED,
});

pub fn nic() -> Option<&'static Arc<dyn Nic>> {
    NIC.get()
}

pub fn config() -> Config {
    *CONFIG.lock()
}

fn set_config(c: Config) {
    *CONFIG.lock() = c;
}

/// Internet checksum (RFC 1071) over `chunks`, as if concatenated. Every
/// chunk but the last must have even length.
pub fn checksum(chunks: &[&[u8]]) -> u16 {
    let mut sum = 0u32;
    for c in chunks {
        let (words, rest) = c.as_chunks::<2>();
        for w in words {
            sum += u16::from_be_bytes(*w) as u32;
        }
        if let [b] = rest {
            sum += (*b as u32) << 8;
        }
    }
    while sum > 0xffff {
        sum = (sum & 0xffff) + (sum >> 16);
    }
    !(sum as u16)
}

/// Checksum over the TCP/UDP pseudo header and `segment`.
pub fn pseudo_checksum(src: Ip, dst: Ip, proto: u8, segment: &[u8]) -> u16 {
    let len = (segment.len() as u16).to_be_bytes();
    let pseudo = [
        src.0[0], src.0[1], src.0[2], src.0[3], dst.0[0], dst.0[1], dst.0[2], dst.0[3], 0, proto,
        len[0], len[1],
    ];
    checksum(&[&pseudo, segment])
}

/// Finds the NIC, starts the receive thread and configures the interface
/// with DHCP. Without a NIC networking simply stays off.
pub fn init() {
    let Some(nic) = crate::drivers::e1000::probe() else {
        log::info!("net: no NIC found");
        return;
    };
    NIC.call_once(|| nic);
    crate::sched::spawn("net-rx", rx_thread);
    match dhcp::configure() {
        Some(c) => {
            log::info!(
                "net: dhcp lease {} netmask {} gateway {} dns {}",
                c.ip,
                c.netmask,
                c.gateway,
                c.dns
            );
            set_config(c);
        }
        None => log::warn!("net: DHCP failed (continuing without an address)"),
    }
}

/// Drains the NIC every millisecond and runs the protocol input handlers.
fn rx_thread() {
    let nic = nic().expect("rx thread without NIC").clone();
    let mut buf = alloc::vec![0u8; 2048];
    loop {
        while let Some(n) = nic.recv(&mut buf) {
            eth::input(&buf[..n]);
        }
        let _ = crate::sched::sleep_ms(1);
    }
}

/// Big-endian field access for header parsing.
pub(crate) fn be16(b: &[u8], at: usize) -> u16 {
    u16::from_be_bytes([b[at], b[at + 1]])
}

pub(crate) fn be32(b: &[u8], at: usize) -> u32 {
    u32::from_be_bytes([b[at], b[at + 1], b[at + 2], b[at + 3]])
}
