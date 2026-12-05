//! USB: the xHCI host controller and the two class drivers we need, Bulk-
//! Only mass storage (as a block device) and a boot-protocol keyboard.

pub mod hid;
pub mod msc;
pub mod xhci;

mod tests;

use alloc::vec::Vec;

/// A control request's SETUP packet.
#[derive(Clone, Copy, Debug)]
pub struct Setup {
    pub request_type: u8,
    pub request: u8,
    pub value: u16,
    pub index: u16,
    pub length: u16,
}

impl Setup {
    pub fn to_u64(self) -> u64 {
        self.request_type as u64
            | (self.request as u64) << 8
            | (self.value as u64) << 16
            | (self.index as u64) << 32
            | (self.length as u64) << 48
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TransferError {
    NoDevice,
    Stall,
    Timeout,
    /// The controller's completion code.
    Failed(u32),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EndpointKind {
    BulkIn,
    BulkOut,
    InterruptIn,
}

impl EndpointKind {
    pub fn is_in(self) -> bool {
        self != EndpointKind::BulkOut
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Endpoint {
    pub address: u8,
    pub kind: EndpointKind,
    pub max_packet: u16,
    pub interval: u8,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Interface {
    pub number: u8,
    pub class: u8,
    pub subclass: u8,
    pub protocol: u8,
    pub endpoints: Vec<Endpoint>,
}

/// Parses a configuration descriptor (with everything that follows it)
/// into its value and interfaces. Only bulk and interrupt-IN endpoints are
/// kept; alternate settings other than 0 are skipped.
pub fn parse_configuration(d: &[u8]) -> Option<(u8, Vec<Interface>)> {
    if d.len() < 9 || d[1] != 2 {
        return None;
    }
    let value = d[5];
    let mut out: Vec<Interface> = Vec::new();
    let mut in_alt = false;
    let mut i = 0;
    while i + 2 <= d.len() {
        let (len, ty) = (d[i] as usize, d[i + 1]);
        if len < 2 || i + len > d.len() {
            break;
        }
        let desc = &d[i..i + len];
        match ty {
            4 if len >= 9 => {
                in_alt = desc[3] != 0;
                if !in_alt {
                    out.push(Interface {
                        number: desc[2],
                        class: desc[5],
                        subclass: desc[6],
                        protocol: desc[7],
                        endpoints: Vec::new(),
                    });
                }
            }
            5 if len >= 7 && !in_alt => {
                let address = desc[2];
                let input = address & 0x80 != 0;
                let kind = match (desc[3] & 3, input) {
                    (2, true) => Some(EndpointKind::BulkIn),
                    (2, false) => Some(EndpointKind::BulkOut),
                    (3, true) => Some(EndpointKind::InterruptIn),
                    _ => None,
                };
                if let (Some(kind), Some(iface)) = (kind, out.last_mut()) {
                    iface.endpoints.push(Endpoint {
                        address,
                        kind,
                        max_packet: u16::from_le_bytes([desc[4], desc[5]]) & 0x7ff,
                        interval: desc[6],
                    });
                }
            }
            _ => {}
        }
        i += len;
    }
    (!out.is_empty()).then_some((value, out))
}

/// Brings up USB: the controller, then a driver for each device we know.
pub fn init() {
    let Some((xhci, devices)) = xhci::probe() else { return };
    for dev in devices {
        for iface in &dev.interfaces {
            match (iface.class, iface.subclass, iface.protocol) {
                (0x08, 0x06, 0x50) => msc::attach(xhci, dev.id, iface),
                (0x03, 0x01, 0x01) => hid::attach(xhci, dev.id, iface),
                _ => {}
            }
        }
    }
}

/// Index of the device's endpoint with this address (the order of
/// [`xhci::Xhci::endpoints`]).
pub fn endpoint_index(xhci: &xhci::Xhci, dev: xhci::DeviceId, address: u8) -> Option<usize> {
    xhci.endpoints(dev).iter().position(|e| e.address == address)
}
