//! NVMe: admin queue plus one I/O queue pair per controller, polled, with
//! an 8 KiB bounce buffer (two PRP entries, no PRP lists).

use alloc::format;
use alloc::string::String;
use alloc::sync::Arc;

use super::mmio::{Mmio, poll};
use super::pci;
use crate::block::{self, BlockDevice, IoError, SECTOR};
use crate::mem::dma::DmaBuffer;
use crate::sync::Mutex;

const CAP: u64 = 0x00;
const CC: u64 = 0x14;
const CSTS: u64 = 0x1c;
const AQA: u64 = 0x24;
const ASQ: u64 = 0x28;
const ACQ: u64 = 0x30;

const QSIZE: u16 = 16;
const BOUNCE: usize = 8192;
const MAX_SECTORS: usize = BOUNCE / SECTOR;
const TIMEOUT_MS: u64 = 5000;

const ADMIN_CREATE_SQ: u8 = 0x01;
const ADMIN_CREATE_CQ: u8 = 0x05;
const ADMIN_IDENTIFY: u8 = 0x06;
const IO_WRITE: u8 = 0x01;
const IO_READ: u8 = 0x02;

struct Queue {
    qid: u16,
    sq: DmaBuffer,
    cq: DmaBuffer,
    tail: u16,
    head: u16,
    phase: bool,
    cid: u16,
    /// The last command timed out; the device may still act on it.
    timed_out: bool,
}

impl Queue {
    fn new(qid: u16) -> Option<Self> {
        Some(Self {
            qid,
            sq: DmaBuffer::new(64 * QSIZE as usize)?,
            cq: DmaBuffer::new(16 * QSIZE as usize)?,
            tail: 0,
            head: 0,
            phase: true,
            cid: 0,
            timed_out: false,
        })
    }
}

struct Ctrl {
    regs: Mmio,
    stride: u64,
}

impl Ctrl {
    fn sq_doorbell(&self, qid: u16) -> u64 {
        0x1000 + (2 * qid as u64) * self.stride
    }
    fn cq_doorbell(&self, qid: u16) -> u64 {
        0x1000 + (2 * qid as u64 + 1) * self.stride
    }

    /// Submits a command (`cdw[0]` is filled with opcode/cid) and polls for
    /// its completion. Returns the status field.
    fn submit(
        &self,
        q: &mut Queue,
        opcode: u8,
        nsid: u32,
        prp: [u64; 2],
        cdw: [u32; 6],
    ) -> Result<(), IoError> {
        q.cid = q.cid.wrapping_add(1);
        let mut e = [0u32; 16];
        e[0] = opcode as u32 | (q.cid as u32) << 16;
        e[1] = nsid;
        e[6] = prp[0] as u32;
        e[7] = (prp[0] >> 32) as u32;
        e[8] = prp[1] as u32;
        e[9] = (prp[1] >> 32) as u32;
        e[10..16].copy_from_slice(&cdw);
        // SAFETY: slot `tail` lies in the SQ buffer, which we own.
        unsafe { q.sq.ptr::<[u32; 16]>(64 * q.tail as usize).write_volatile(e) };
        q.tail = (q.tail + 1) % QSIZE;
        core::sync::atomic::fence(core::sync::atomic::Ordering::SeqCst);
        self.regs.write32(self.sq_doorbell(q.qid), q.tail as u32);

        // Completions are matched by command ID: one that arrives after its
        // command timed out is consumed and skipped, never taken as ours.
        let status = loop {
            let slot = 16 * q.head as usize;
            // SAFETY: CQ slot inside our buffer; the device writes it (volatile).
            let dw3 = || unsafe { q.cq.ptr::<u32>(slot + 12).read_volatile() };
            if !poll(TIMEOUT_MS, || (dw3() >> 16) & 1 == q.phase as u32) {
                log::warn!("nvme: command {opcode:#x} timed out");
                q.timed_out = true;
                return Err(IoError::Device);
            }
            let dw3 = dw3();
            q.head = (q.head + 1) % QSIZE;
            if q.head == 0 {
                q.phase = !q.phase;
            }
            self.regs.write32(self.cq_doorbell(q.qid), q.head as u32);
            let cid = dw3 as u16;
            if cid == q.cid {
                break (dw3 >> 17) & 0x7fff;
            }
            log::warn!("nvme: skipping late completion for command id {cid}");
        };
        if status != 0 {
            log::warn!("nvme: command {opcode:#x} failed, status {status:#x}");
            return Err(IoError::Device);
        }
        Ok(())
    }
}

struct Inner {
    io: Queue,
    bounce: DmaBuffer,
}

pub struct NvmeNamespace {
    name: String,
    ctrl: Ctrl,
    nsid: u32,
    sectors: u64,
    inner: Mutex<Inner>,
}

impl NvmeNamespace {
    fn rw(&self, inner: &mut Inner, opcode: u8, lba: u64, count: usize) -> Result<(), IoError> {
        let p = inner.bounce.phys();
        let prp2 = if count * SECTOR > 4096 { p + 4096 } else { 0 };
        let cdw = [lba as u32, (lba >> 32) as u32, (count - 1) as u32, 0, 0, 0];
        let r = self.ctrl.submit(&mut inner.io, opcode, self.nsid, [p, prp2], cdw);
        if inner.io.timed_out {
            inner.io.timed_out = false;
            retire(&mut inner.bounce);
        }
        r
    }
}

/// Swaps in a fresh bounce buffer after a timeout and leaks the old one.
/// The device may still carry out the timed-out command: a late read would
/// overwrite whatever the buffer held next, and a late write would store
/// it to the old LBA. Leaked, the old buffer only ever holds its own data.
fn retire(bounce: &mut DmaBuffer) {
    match DmaBuffer::new(BOUNCE) {
        Some(fresh) => core::mem::forget(core::mem::replace(bounce, fresh)),
        None => log::warn!("nvme: no memory to replace the bounce buffer after a timeout"),
    }
}

impl BlockDevice for NvmeNamespace {
    fn name(&self) -> &str {
        &self.name
    }
    fn sectors(&self) -> u64 {
        self.sectors
    }
    fn read(&self, lba: u64, buf: &mut [u8]) -> Result<(), IoError> {
        block::check_request(self, lba, buf.len())?;
        let mut inner = self.inner.lock();
        block::chunked(lba, buf.len(), MAX_SECTORS, |lba, r| {
            self.rw(&mut inner, IO_READ, lba, r.len() / SECTOR)?;
            buf[r.clone()].copy_from_slice(&inner.bounce.as_mut_slice()[..r.len()]);
            Ok(())
        })
    }
    fn write(&self, lba: u64, buf: &[u8]) -> Result<(), IoError> {
        block::check_request(self, lba, buf.len())?;
        let mut inner = self.inner.lock();
        block::chunked(lba, buf.len(), MAX_SECTORS, |lba, r| {
            inner.bounce.as_mut_slice()[..r.len()].copy_from_slice(&buf[r.clone()]);
            self.rw(&mut inner, IO_WRITE, lba, r.len() / SECTOR)
        })
    }
}

fn probe(dev: &pci::Device, index: usize) -> Option<()> {
    dev.enable();
    let regs = Mmio::map(dev.bar(0), 0x2000)?;
    let cap = regs.read64(CAP);
    let stride = 4u64 << ((cap >> 32) & 0xf);
    let ready_ms = ((cap >> 24) & 0xff) * 500 + 500;
    let ctrl = Ctrl { regs, stride };

    // Reset, program the admin queues, enable.
    regs.write32(CC, regs.read32(CC) & !1);
    if !poll(ready_ms, || regs.read32(CSTS) & 1 == 0) {
        return None;
    }
    let mut admin = Queue::new(0)?;
    regs.write32(AQA, (QSIZE as u32 - 1) << 16 | (QSIZE as u32 - 1));
    regs.write64(ASQ, admin.sq.phys());
    regs.write64(ACQ, admin.cq.phys());
    regs.write32(CC, (4 << 20) | (6 << 16) | 1); // IOCQES 16 B, IOSQES 64 B, 4 KiB pages
    if !poll(ready_ms, || regs.read32(CSTS) & 3 == 1) {
        log::warn!("nvme: controller does not become ready");
        return None;
    }

    // Namespace 1: size and LBA format.
    let ident = DmaBuffer::new(4096)?;
    ctrl.submit(&mut admin, ADMIN_IDENTIFY, 1, [ident.phys(), 0], [0, 0, 0, 0, 0, 0]).ok()?;
    let id = ident.as_mut_slice();
    let nsze = u64::from_le_bytes(id[0..8].try_into().unwrap());
    let flbas = (id[26] & 0xf) as usize;
    let lbads = id[128 + 4 * flbas + 2];
    if lbads != 9 {
        log::warn!("nvme: unsupported sector size 2^{lbads}");
        return None;
    }

    let io = Queue::new(1)?;
    let qs = (QSIZE as u32 - 1) << 16 | 1;
    ctrl.submit(&mut admin, ADMIN_CREATE_CQ, 0, [io.cq.phys(), 0], [qs, 1, 0, 0, 0, 0]).ok()?;
    ctrl.submit(&mut admin, ADMIN_CREATE_SQ, 0, [io.sq.phys(), 0], [qs, 1 << 16 | 1, 0, 0, 0, 0])
        .ok()?;

    let ns = NvmeNamespace {
        name: format!("nvme{index}n1"),
        ctrl,
        nsid: 1,
        sectors: nsze,
        inner: Mutex::new(Inner { io, bounce: DmaBuffer::new(BOUNCE)? }),
    };
    core::mem::forget(admin); // the controller keeps using the admin queue memory
    block::register(Arc::new(ns));
    Some(())
}

pub fn init() {
    for (i, dev) in pci::find(0x01, 0x08, 0x02).enumerate() {
        if probe(dev, i).is_none() {
            log::warn!("nvme: controller {i} failed to initialize");
        }
    }
}
