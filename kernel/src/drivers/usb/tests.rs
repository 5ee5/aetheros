use alloc::vec::Vec;

use super::*;
use crate::{check, check_eq};

fn configuration_descriptors() {
    // QEMU usb-storage: one interface, bulk in + bulk out.
    let d = [
        9, 2, 32, 0, 1, 1, 0, 0xc0, 0, //
        9, 4, 0, 0, 2, 8, 6, 0x50, 0, //
        7, 5, 0x81, 2, 0, 2, 0, //
        7, 5, 0x02, 2, 0, 2, 0,
    ];
    let (value, ifs) = parse_configuration(&d).unwrap();
    check_eq!(value, 1);
    check_eq!(ifs.len(), 1);
    check_eq!((ifs[0].class, ifs[0].subclass, ifs[0].protocol), (8, 6, 0x50));
    check_eq!(ifs[0].endpoints[0].kind, EndpointKind::BulkIn);
    check_eq!(ifs[0].endpoints[1].kind, EndpointKind::BulkOut);
    check_eq!(ifs[0].endpoints[0].max_packet, 512);
    // A HID descriptor between interface and endpoint is skipped; an
    // alternate setting's endpoints are ignored; truncation stops parsing.
    let d = [
        9, 2, 41, 0, 1, 1, 0, 0xa0, 50, //
        9, 4, 0, 0, 1, 3, 1, 1, 0, //
        9, 0x21, 0x11, 1, 0, 1, 0x22, 63, 0, //
        7, 5, 0x81, 3, 8, 0, 10, //
        9, 4, 0, 1, 1, 3, 1, 1, 0, //
        7, 5, 0x82, 3, 8,
    ];
    let (_, ifs) = parse_configuration(&d).unwrap();
    check_eq!(ifs.len(), 1);
    check_eq!(ifs[0].endpoints.len(), 1);
    check_eq!(ifs[0].endpoints[0].interval, 10);
    check!(parse_configuration(&[9, 1, 0, 0]).is_none());
}
crate::ktest!("usb", configuration_descriptors);

fn setup_packet() {
    let s = Setup { request_type: 0x80, request: 6, value: 0x0200, index: 0, length: 9 };
    check_eq!(s.to_u64(), 0x0009_0000_0200_0680);
}
crate::ktest!("usb", setup_packet);

fn keyboard_reports() {
    let mut k = hid::Keyboard::default();
    let mut out = Vec::new();
    let mut press = |k: &mut hid::Keyboard, mods: u8, keys: &[u8]| {
        let mut r = [0u8; 8];
        r[0] = mods;
        r[2..2 + keys.len()].copy_from_slice(keys);
        k.report(&r, &mut out);
    };
    press(&mut k, 0, &[0x0b]); // h
    press(&mut k, 0, &[0x0b]); // held: no repeat
    press(&mut k, 0, &[0x0b, 0x0c]); // + i
    press(&mut k, 0, &[]);
    press(&mut k, 0x02, &[0x1e]); // shift+1
    press(&mut k, 0, &[]);
    press(&mut k, 0x01, &[0x06]); // ctrl+c
    press(&mut k, 0, &[0x39]); // caps lock
    press(&mut k, 0, &[0x04]); // A
    press(&mut k, 0, &[0x28, 0x52]); // enter, up
    check_eq!(out.as_slice(), b"hi!\x03A\n\x1b[A".as_slice());
}
crate::ktest!("usb", keyboard_reports);

fn intel_port_routing() {
    use super::xhci::intel_switchable;
    check!(intel_switchable(0x8086, 0x8c31)); // Lynx Point (C220 / X99-QD4)
    check!(intel_switchable(0x8086, 0x1e31)); // Panther Point
    check!(!intel_switchable(0x8086, 0xa36d)); // Cannon Lake: no EHCI
    check!(!intel_switchable(0x1b36, 0x000d)); // QEMU xHCI
}
crate::ktest!("usb", intel_port_routing);
