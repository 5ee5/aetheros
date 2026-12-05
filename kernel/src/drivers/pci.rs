//! PCI configuration space through the legacy 0xCF8/0xCFC mechanism, and
//! a one-time enumeration of every function on every bus.

use alloc::vec::Vec;

use crate::arch::x86_64::port::{inl, outl};
use crate::sync::IrqSpinLock;

#[derive(Clone, Copy, Debug)]
pub struct Device {
    pub bus: u8,
    pub dev: u8,
    pub func: u8,
    pub vendor: u16,
    pub device: u16,
    pub class: u8,
    pub subclass: u8,
    pub prog_if: u8,
}

static LOCK: IrqSpinLock<()> = IrqSpinLock::new(());
static DEVICES: spin::Once<Vec<Device>> = spin::Once::new();

fn address(bus: u8, dev: u8, func: u8, off: u8) -> u32 {
    0x8000_0000 | (bus as u32) << 16 | (dev as u32) << 11 | (func as u32) << 8 | (off as u32 & 0xfc)
}

pub fn read32(bus: u8, dev: u8, func: u8, off: u8) -> u32 {
    let _g = LOCK.lock();
    // SAFETY: the PCI configuration ports; serialized by LOCK.
    unsafe {
        outl(0xcf8, address(bus, dev, func, off));
        inl(0xcfc)
    }
}

pub fn write32(bus: u8, dev: u8, func: u8, off: u8, v: u32) {
    let _g = LOCK.lock();
    // SAFETY: as in `read32`.
    unsafe {
        outl(0xcf8, address(bus, dev, func, off));
        outl(0xcfc, v);
    }
}

impl Device {
    pub fn read32(&self, off: u8) -> u32 {
        read32(self.bus, self.dev, self.func, off)
    }
    pub fn write32(&self, off: u8, v: u32) {
        write32(self.bus, self.dev, self.func, off, v)
    }

    /// Physical address of memory BAR `n` (64-bit BARs handled).
    pub fn bar(&self, n: u8) -> u64 {
        let lo = self.read32(0x10 + 4 * n);
        if lo & 1 != 0 {
            return 0; // I/O BAR
        }
        let mut addr = (lo & !0xf) as u64;
        if (lo >> 1) & 3 == 2 {
            addr |= (self.read32(0x14 + 4 * n) as u64) << 32;
        }
        addr
    }

    /// Enables memory decoding and bus mastering (DMA); disables legacy
    /// INTx since every driver here polls.
    pub fn enable(&self) {
        let cmd = self.read32(0x04);
        self.write32(0x04, (cmd & 0xffff) | 0x2 | 0x4 | 0x400);
    }
}

fn scan() -> Vec<Device> {
    let mut out = Vec::new();
    for bus in 0..=255u8 {
        for dev in 0..32u8 {
            for func in 0..8u8 {
                let id = read32(bus, dev, func, 0);
                if id & 0xffff == 0xffff {
                    if func == 0 {
                        break;
                    }
                    continue;
                }
                let class = read32(bus, dev, func, 8);
                out.push(Device {
                    bus,
                    dev,
                    func,
                    vendor: id as u16,
                    device: (id >> 16) as u16,
                    class: (class >> 24) as u8,
                    subclass: (class >> 16) as u8,
                    prog_if: (class >> 8) as u8,
                });
                // Single-function device: skip functions 1..7.
                if func == 0 && (read32(bus, dev, 0, 0x0c) >> 16) & 0x80 == 0 {
                    break;
                }
            }
        }
    }
    out
}

pub fn devices() -> &'static [Device] {
    DEVICES.call_once(|| {
        let d = scan();
        log::info!("pci: {} functions", d.len());
        d
    })
}

/// Functions with the given class/subclass/prog-if.
pub fn find(class: u8, subclass: u8, prog_if: u8) -> impl Iterator<Item = &'static Device> {
    devices()
        .iter()
        .filter(move |d| d.class == class && d.subclass == subclass && d.prog_if == prog_if)
}
