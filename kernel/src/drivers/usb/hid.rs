//! Boot-protocol USB keyboard: 8-byte reports [modifiers, 0, keys x 6],
//! turned into console input on each key-down edge. Ctrl+letter gives the
//! control character (so Ctrl+C works as on PS/2 and serial).

use alloc::vec::Vec;

use super::xhci::{DeviceId, Xhci};
use super::{EndpointKind, Interface, Setup, endpoint_index};
use crate::mem::dma::DmaBuffer;

/// Usage IDs 0x04.. (US layout), unshifted and shifted.
const PLAIN: &[u8; 0x39] =
    b"\0\0\0\0abcdefghijklmnopqrstuvwxyz1234567890\n\x1b\x08\t -=[]\\\0;'`,./";
const SHIFTED: &[u8; 0x39] =
    b"\0\0\0\0ABCDEFGHIJKLMNOPQRSTUVWXYZ!@#$%^&*()\n\x1b\x08\t _+{}|\0:\"~<>?";
const CAPS_LOCK: u8 = 0x39;
const CTRL: u8 = 0x11;
const SHIFT: u8 = 0x22;

/// Keyboard state between reports.
#[derive(Default)]
pub struct Keyboard {
    prev: [u8; 6],
    caps: bool,
}

impl Keyboard {
    /// Appends the bytes typed by `report` to `out`.
    pub fn report(&mut self, report: &[u8; 8], out: &mut Vec<u8>) {
        let mods = report[0];
        let keys: [u8; 6] = report[2..8].try_into().unwrap_or([0; 6]);
        // All-ones means "too many keys": keep the previous state.
        if keys.iter().all(|&k| k == 1) {
            return;
        }
        for &k in keys.iter().filter(|&&k| k > 3 && !self.prev.contains(&k)) {
            match k {
                CAPS_LOCK => self.caps = !self.caps,
                0x4f..=0x52 => {
                    let dir = b"CDBA"[(k - 0x4f) as usize];
                    out.extend_from_slice(&[0x1b, b'[', dir]);
                }
                _ if (k as usize) < PLAIN.len() => {
                    let shift = mods & SHIFT != 0;
                    let mut c = if shift { SHIFTED[k as usize] } else { PLAIN[k as usize] };
                    if c.is_ascii_alphabetic() && self.caps {
                        c ^= 0x20;
                    }
                    if mods & CTRL != 0 && c.is_ascii_alphabetic() {
                        c = c.to_ascii_lowercase() - b'a' + 1;
                    }
                    if c != 0 {
                        out.push(c);
                    }
                }
                _ => {}
            }
        }
        self.prev = keys;
    }
}

/// Starts a polling thread for a boot keyboard interface.
pub fn attach(xhci: &'static Xhci, dev: DeviceId, iface: &Interface) {
    let Some(ep) = iface.endpoints.iter().find(|e| e.kind == EndpointKind::InterruptIn) else {
        return;
    };
    let Some(index) = endpoint_index(xhci, dev, ep.address) else { return };
    let Some(buf) = DmaBuffer::new(64) else { return };
    let iface_no = iface.number as u16;
    // SET_PROTOCOL(boot) and SET_IDLE(0): report only on changes.
    let class_request =
        |request| Setup { request_type: 0x21, request, value: 0, index: iface_no, length: 0 };
    let _ = xhci.control(dev, class_request(0x0b), None);
    let _ = xhci.control(dev, class_request(0x0a), None);
    let len = (ep.max_packet as u32).clamp(8, 64);
    // CLEAR_FEATURE(ENDPOINT_HALT) on the interrupt-IN endpoint.
    let clear_halt =
        Setup { request_type: 0x02, request: 1, value: 0, index: ep.address as u16, length: 0 };
    crate::sched::spawn("usb-kbd", move || {
        let mut kbd = Keyboard::default();
        let mut out = Vec::new();
        loop {
            let Ok(trb) = xhci.interrupt_arm(dev, index, buf.phys(), len) else { return };
            loop {
                match xhci.interrupt_result(trb, len) {
                    Ok(None) => {
                        let _ = crate::sched::sleep_ms(4);
                    }
                    Ok(Some(n)) if n >= 8 => {
                        let mut r = [0u8; 8];
                        r.copy_from_slice(&buf.as_mut_slice()[..8]);
                        kbd.report(&r, &mut out);
                        if !out.is_empty() {
                            crate::console::input::push(&out);
                            out.clear();
                        }
                        break;
                    }
                    Ok(Some(_)) => break,
                    Err(e) => {
                        // The error halted the endpoint: un-halt it on both
                        // sides before re-arming, or no report ever arrives.
                        log::warn!("usb-hid: transfer failed: {e:?}, resetting the endpoint");
                        if let Err(e) = xhci.reset_endpoint(dev, index) {
                            log::warn!("usb-hid: endpoint reset failed: {e:?}");
                        }
                        let _ = xhci.control(dev, clear_halt, None);
                        let _ = crate::sched::sleep_ms(100);
                        break;
                    }
                }
            }
        }
    });
    log::info!("usb-hid: keyboard ready");
}
