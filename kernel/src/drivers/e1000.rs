//! Intel 8254x (e1000) Ethernet, polled: 32-entry RX and TX descriptor
//! rings, each descriptor with its own 2 KiB DMA buffer.

use alloc::sync::Arc;

use super::mmio::{Mmio, poll};
use super::pci;
use crate::mem::dma::DmaBuffer;
use crate::net::{Mac, Nic};
use crate::sync::IrqSpinLock;

const CTRL: u64 = 0x0000;
const ICR: u64 = 0x00c0;
const IMC: u64 = 0x00d8;
const RCTL: u64 = 0x0100;
const TCTL: u64 = 0x0400;
const TIPG: u64 = 0x0410;
const RDBAL: u64 = 0x2800;
const RDBAH: u64 = 0x2804;
const RDLEN: u64 = 0x2808;
const RDH: u64 = 0x2810;
const RDT: u64 = 0x2818;
const TDBAL: u64 = 0x3800;
const TDBAH: u64 = 0x3804;
const TDLEN: u64 = 0x3808;
const TDH: u64 = 0x3810;
const TDT: u64 = 0x3818;
const MTA: u64 = 0x5200;
const RAL0: u64 = 0x5400;
const RAH0: u64 = 0x5404;

const CTRL_SLU: u32 = 1 << 6;
const CTRL_RST: u32 = 1 << 26;
const RCTL_EN: u32 = 1 << 1;
const RCTL_BAM: u32 = 1 << 15;
const RCTL_SECRC: u32 = 1 << 26; // strip the CRC; BSIZE 00 = 2048
const TCTL_EN: u32 = 1 << 1;
const TCTL_PSP: u32 = 1 << 3;
const TCTL_CT: u32 = 0x10 << 4;
const TCTL_COLD: u32 = 0x40 << 12;

const CMD_EOP: u8 = 1 << 0;
const CMD_IFCS: u8 = 1 << 1;
const CMD_RS: u8 = 1 << 3;
const STA_DD: u8 = 1 << 0;
const STA_EOP: u8 = 1 << 1;

const RING: usize = 32;
const BUF: usize = 2048;
/// Largest frame we hand the NIC (no jumbo frames, CRC added by hardware).
pub const MAX_FRAME: usize = 1514;

/// RX and TX descriptors share this 16-byte layout; only the meaning of
/// bytes 10..12 differs and we do not use them.
#[repr(C)]
#[derive(Clone, Copy)]
struct Desc {
    addr: u64,
    length: u16,
    cso_or_csum: u8,
    cmd_or_csum_hi: u8,
    status: u8,
    errors_or_css: u8,
    special: u16,
}

struct Ring {
    descs: DmaBuffer,
    bufs: DmaBuffer,
    /// RX: next descriptor to look at. TX: next descriptor to fill.
    next: usize,
}

impl Ring {
    fn new() -> Option<Self> {
        let r =
            Self { descs: DmaBuffer::new(RING * 16)?, bufs: DmaBuffer::new(RING * BUF)?, next: 0 };
        for i in 0..RING {
            // SAFETY: in bounds of `descs`; the device is not running yet.
            unsafe { (*r.desc_ptr(i)).addr = r.bufs.phys() + (i * BUF) as u64 };
        }
        Some(r)
    }

    fn desc_ptr(&self, i: usize) -> *mut Desc {
        self.descs.ptr::<Desc>(i * 16)
    }

    /// Reads descriptor `i` as the device last wrote it.
    fn desc(&self, i: usize) -> Desc {
        // SAFETY: in bounds; volatile because the NIC writes it by DMA.
        unsafe { self.desc_ptr(i).read_volatile() }
    }

    fn set_desc(&self, i: usize, d: Desc) {
        // SAFETY: as above; we own the descriptor until we hand it over
        // with a tail write.
        unsafe { self.desc_ptr(i).write_volatile(d) }
    }

    fn buf(&self, i: usize) -> &mut [u8] {
        &mut self.bufs.as_mut_slice()[i * BUF..(i + 1) * BUF]
    }
}

pub struct E1000 {
    regs: Mmio,
    mac: Mac,
    rx: IrqSpinLock<Ring>,
    tx: IrqSpinLock<Ring>,
}

impl E1000 {
    fn init(dev: &pci::Device) -> Option<Self> {
        dev.enable();
        let regs = Mmio::map(dev.bar(0), 128 * 1024)?;
        regs.write32(CTRL, regs.read32(CTRL) | CTRL_RST);
        crate::arch::x86_64::time::spin_us(100);
        if !poll(100, || regs.read32(CTRL) & CTRL_RST == 0) {
            log::warn!("e1000: reset timed out");
            return None;
        }
        regs.write32(CTRL, regs.read32(CTRL) | CTRL_SLU);
        regs.write32(IMC, u32::MAX);
        regs.read32(ICR);
        for i in 0..128 {
            regs.write32(MTA + 4 * i, 0);
        }
        let (ral, rah) = (regs.read32(RAL0), regs.read32(RAH0));
        let mut mac = [0u8; 6];
        mac[..4].copy_from_slice(&ral.to_le_bytes());
        mac[4..].copy_from_slice(&rah.to_le_bytes()[..2]);

        let rx = Ring::new()?;
        regs.write32(RDBAL, rx.descs.phys() as u32);
        regs.write32(RDBAH, (rx.descs.phys() >> 32) as u32);
        regs.write32(RDLEN, (RING * 16) as u32);
        regs.write32(RDH, 0);
        // Every descriptor but one belongs to the device (head == tail
        // would mean "ring empty").
        regs.write32(RDT, (RING - 1) as u32);
        regs.write32(RCTL, RCTL_EN | RCTL_BAM | RCTL_SECRC);

        let tx = Ring::new()?;
        // Mark every TX descriptor done so the first lap finds them free.
        for i in 0..RING {
            let mut d = tx.desc(i);
            d.status = STA_DD;
            tx.set_desc(i, d);
        }
        regs.write32(TDBAL, tx.descs.phys() as u32);
        regs.write32(TDBAH, (tx.descs.phys() >> 32) as u32);
        regs.write32(TDLEN, (RING * 16) as u32);
        regs.write32(TDH, 0);
        regs.write32(TDT, 0);
        regs.write32(TCTL, TCTL_EN | TCTL_PSP | TCTL_CT | TCTL_COLD);
        regs.write32(TIPG, 0x0060_200a);

        Some(Self { regs, mac: Mac(mac), rx: IrqSpinLock::new(rx), tx: IrqSpinLock::new(tx) })
    }
}

impl Nic for E1000 {
    fn mac(&self) -> Mac {
        self.mac
    }

    fn send(&self, frame: &[u8]) -> bool {
        if frame.len() > MAX_FRAME {
            return false;
        }
        let mut tx = self.tx.lock();
        let i = tx.next;
        // The slot is free once the device has reported it done; with 32
        // slots in flight that is almost always already the case.
        if !poll(10, || tx.desc(i).status & STA_DD != 0) {
            return false;
        }
        tx.buf(i)[..frame.len()].copy_from_slice(frame);
        let mut d = tx.desc(i);
        d.length = frame.len() as u16;
        d.cmd_or_csum_hi = CMD_EOP | CMD_IFCS | CMD_RS;
        d.status = 0;
        tx.set_desc(i, d);
        tx.next = (i + 1) % RING;
        self.regs.write32(TDT, tx.next as u32);
        true
    }

    fn recv(&self, out: &mut [u8]) -> Option<usize> {
        let mut rx = self.rx.lock();
        loop {
            let i = rx.next;
            let mut d = rx.desc(i);
            if d.status & STA_DD == 0 {
                return None;
            }
            // Frames never span descriptors at this MTU; drop any that do.
            let n = if d.status & STA_EOP != 0 && d.errors_or_css == 0 {
                let n = (d.length as usize).min(out.len()).min(BUF);
                out[..n].copy_from_slice(&rx.buf(i)[..n]);
                Some(n)
            } else {
                None
            };
            d.status = 0;
            rx.set_desc(i, d);
            rx.next = (i + 1) % RING;
            // Hand the descriptor back: the tail is the last one we own.
            self.regs.write32(RDT, i as u32);
            if n.is_some() {
                return n;
            }
        }
    }
}

/// Finds the first Ethernet controller and brings it up.
pub fn probe() -> Option<Arc<dyn Nic>> {
    let dev = pci::devices().iter().find(|d| d.class == 0x02 && d.subclass == 0x00)?;
    if dev.vendor != 0x8086 {
        log::info!("net: ethernet {:04x}:{:04x} is not an e1000", dev.vendor, dev.device);
        return None;
    }
    let nic = E1000::init(dev)?;
    log::info!("e1000: {:02x}:{:02x}.{} mac {}", dev.bus, dev.dev, dev.func, nic.mac);
    Some(Arc::new(nic))
}
