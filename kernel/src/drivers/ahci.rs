//! AHCI SATA disks: one command slot per port, polled, DMA through a
//! 64 KiB bounce buffer below 4 GiB.

use alloc::format;
use alloc::string::String;
use alloc::sync::Arc;

use super::mmio::{Mmio, poll};
use super::pci;
use crate::block::{self, BlockDevice, IoError, SECTOR};
use crate::mem::dma::DmaBuffer;
use crate::sync::Mutex;

// HBA registers.
const GHC: u64 = 0x04;
const PI: u64 = 0x0c;
const GHC_AE: u32 = 1 << 31;
// Port registers (relative to 0x100 + 0x80 * port).
const P_CLB: u64 = 0x00;
const P_FB: u64 = 0x08;
const P_IS: u64 = 0x10;
const P_IE: u64 = 0x14;
const P_CMD: u64 = 0x18;
const P_TFD: u64 = 0x20;
const P_SIG: u64 = 0x24;
const P_SSTS: u64 = 0x28;
const P_SERR: u64 = 0x30;
const P_CI: u64 = 0x38;
const CMD_ST: u32 = 1 << 0;
const CMD_FRE: u32 = 1 << 4;
const CMD_FR: u32 = 1 << 14;
const CMD_CR: u32 = 1 << 15;
const TFD_ERR: u32 = 1 << 0;
const TFD_BUSY: u32 = (1 << 7) | (1 << 3);
const SIG_ATA: u32 = 0x0000_0101;

const ATA_IDENTIFY: u8 = 0xec;
const ATA_READ_DMA_EXT: u8 = 0x25;
const ATA_WRITE_DMA_EXT: u8 = 0x35;

const BOUNCE: usize = 64 * 1024;
const MAX_SECTORS: usize = BOUNCE / SECTOR;
const TIMEOUT_MS: u64 = 5000;

/// Per-port DMA memory: command list (1 KiB) at 0, received FIS (256 B) at
/// 0x400, command table at 0x800 (CFIS + one PRD at 0x80).
struct PortMem {
    tables: DmaBuffer,
    bounce: DmaBuffer,
}

pub struct AhciDisk {
    name: String,
    hba: Mmio,
    port: u64,
    sectors: u64,
    mem: Mutex<PortMem>,
}

impl AhciDisk {
    fn reg(&self, r: u64) -> u64 {
        0x100 + 0x80 * self.port + r
    }

    /// Issues one command on slot 0 and waits for it.
    fn command(
        &self,
        mem: &PortMem,
        cmd: u8,
        lba: u64,
        count: usize,
        write: bool,
    ) -> Result<(), IoError> {
        let t = &mem.tables;
        let bytes = if cmd == ATA_IDENTIFY { 512 } else { count * SECTOR };
        // Command header 0: CFL = 5 dwords, W, PRDTL = 1.
        let dw0 = 5 | if write { 1 << 6 } else { 0 } | 1 << 16;
        let ctba = t.phys() + 0x800;
        // SAFETY: offsets inside the table buffer, which we own (port lock).
        unsafe {
            t.ptr::<u32>(0).write_volatile(dw0);
            t.ptr::<u32>(4).write_volatile(0);
            t.ptr::<u32>(8).write_volatile(ctba as u32);
            t.ptr::<u32>(12).write_volatile((ctba >> 32) as u32);
            let fis = t.ptr::<[u8; 64]>(0x800);
            let mut f = [0u8; 64];
            f[0] = 0x27; // H2D register FIS
            f[1] = 0x80; // command
            f[2] = cmd;
            f[4] = lba as u8;
            f[5] = (lba >> 8) as u8;
            f[6] = (lba >> 16) as u8;
            f[7] = 1 << 6; // LBA mode
            f[8] = (lba >> 24) as u8;
            f[9] = (lba >> 32) as u8;
            f[10] = (lba >> 40) as u8;
            f[12] = count as u8;
            f[13] = (count >> 8) as u8;
            fis.write_volatile(f);
            // PRD 0: the bounce buffer.
            let prd = 0x880;
            t.ptr::<u32>(prd).write_volatile(mem.bounce.phys() as u32);
            t.ptr::<u32>(prd + 4).write_volatile((mem.bounce.phys() >> 32) as u32);
            t.ptr::<u32>(prd + 8).write_volatile(0);
            t.ptr::<u32>(prd + 12).write_volatile((bytes - 1) as u32);
        }
        let hba = self.hba;
        if !poll(TIMEOUT_MS, || hba.read32(self.reg(P_TFD)) & TFD_BUSY == 0) {
            return Err(IoError::Device);
        }
        hba.write32(self.reg(P_IS), u32::MAX);
        core::sync::atomic::fence(core::sync::atomic::Ordering::SeqCst);
        hba.write32(self.reg(P_CI), 1);
        let done = poll(TIMEOUT_MS, || {
            hba.read32(self.reg(P_CI)) & 1 == 0 || hba.read32(self.reg(P_TFD)) & TFD_ERR != 0
        });
        if !done || hba.read32(self.reg(P_TFD)) & TFD_ERR != 0 {
            log::warn!(
                "{}: command {cmd:#x} lba {lba} failed (tfd {:#x})",
                self.name,
                hba.read32(self.reg(P_TFD))
            );
            return Err(IoError::Device);
        }
        Ok(())
    }
}

impl BlockDevice for AhciDisk {
    fn name(&self) -> &str {
        &self.name
    }
    fn sectors(&self) -> u64 {
        self.sectors
    }
    fn read(&self, lba: u64, buf: &mut [u8]) -> Result<(), IoError> {
        block::check_request(self, lba, buf.len())?;
        let mem = self.mem.lock();
        block::chunked(lba, buf.len(), MAX_SECTORS, |lba, r| {
            self.command(&mem, ATA_READ_DMA_EXT, lba, r.len() / SECTOR, false)?;
            buf[r.clone()].copy_from_slice(&mem.bounce.as_mut_slice()[..r.len()]);
            Ok(())
        })
    }
    fn write(&self, lba: u64, buf: &[u8]) -> Result<(), IoError> {
        block::check_request(self, lba, buf.len())?;
        let mem = self.mem.lock();
        block::chunked(lba, buf.len(), MAX_SECTORS, |lba, r| {
            mem.bounce.as_mut_slice()[..r.len()].copy_from_slice(&buf[r.clone()]);
            self.command(&mem, ATA_WRITE_DMA_EXT, lba, r.len() / SECTOR, true)
        })
    }
}

fn start_port(hba: Mmio, base: u64, mem: &PortMem) -> bool {
    let reg = |r| base + r;
    // Stop the command engine before reprogramming it.
    hba.write32(reg(P_CMD), hba.read32(reg(P_CMD)) & !CMD_ST);
    if !poll(500, || hba.read32(reg(P_CMD)) & CMD_CR == 0) {
        return false;
    }
    hba.write32(reg(P_CMD), hba.read32(reg(P_CMD)) & !CMD_FRE);
    if !poll(500, || hba.read32(reg(P_CMD)) & CMD_FR == 0) {
        return false;
    }
    hba.write64(reg(P_CLB), mem.tables.phys());
    hba.write64(reg(P_FB), mem.tables.phys() + 0x400);
    hba.write32(reg(P_SERR), u32::MAX);
    hba.write32(reg(P_IS), u32::MAX);
    hba.write32(reg(P_IE), 0);
    hba.write32(reg(P_CMD), hba.read32(reg(P_CMD)) | CMD_FRE);
    hba.write32(reg(P_CMD), hba.read32(reg(P_CMD)) | CMD_ST);
    true
}

fn probe(dev: &pci::Device, index: &mut usize) {
    dev.enable();
    let abar = dev.bar(5);
    let Some(hba) = Mmio::map(abar, 0x1100) else { return };
    hba.write32(GHC, hba.read32(GHC) | GHC_AE);
    let implemented = hba.read32(PI);
    for port in 0..32u64 {
        if implemented & (1 << port) == 0 {
            continue;
        }
        let base = 0x100 + 0x80 * port;
        let det = hba.read32(base + P_SSTS) & 0xf;
        if det != 3 || hba.read32(base + P_SIG) != SIG_ATA {
            continue;
        }
        let (Some(tables), Some(bounce)) = (DmaBuffer::new(4096), DmaBuffer::new(BOUNCE)) else {
            return;
        };
        let mem = PortMem { tables, bounce };
        if !start_port(hba, base, &mem) {
            log::warn!("ahci: port {port} does not stop");
            continue;
        }
        let mut disk =
            AhciDisk { name: format!("ahci{index}"), hba, port, sectors: 0, mem: Mutex::new(mem) };
        let sectors = {
            let mem = disk.mem.lock();
            if disk.command(&mem, ATA_IDENTIFY, 0, 0, false).is_err() {
                continue;
            }
            let id = &mem.bounce.as_mut_slice()[..512];
            let word = |w: usize| u16::from_le_bytes([id[2 * w], id[2 * w + 1]]) as u64;
            let lba48 = word(100) | word(101) << 16 | word(102) << 32 | word(103) << 48;
            if lba48 != 0 { lba48 } else { word(60) | word(61) << 16 }
        };
        disk.sectors = sectors;
        *index += 1;
        block::register(Arc::new(disk));
    }
}

pub fn init() {
    let mut index = 0;
    for dev in pci::find(0x01, 0x06, 0x01) {
        probe(dev, &mut index);
    }
}
