//! USB mass storage, Bulk-Only Transport with SCSI commands, as a block
//! device of 512-byte sectors.

use alloc::string::String;
use alloc::sync::Arc;

use super::xhci::{DeviceId, Xhci};
use super::{EndpointKind, Interface, Setup, endpoint_index};
use crate::block::{self, BlockDevice, IoError, SECTOR};
use crate::mem::dma::DmaBuffer;
use crate::sync::Mutex;

const CBW_SIGNATURE: u32 = 0x4342_5355; // "USBC"
const CSW_SIGNATURE: u32 = 0x5342_5355; // "USBS"
const BOUNCE: usize = 32 * 1024;
const MAX_SECTORS: usize = BOUNCE / SECTOR;

const TEST_UNIT_READY: u8 = 0x00;
const REQUEST_SENSE: u8 = 0x03;
const READ_CAPACITY_10: u8 = 0x25;
const READ_10: u8 = 0x28;
const WRITE_10: u8 = 0x2a;

struct Inner {
    /// CBW at 0, CSW at 64, small replies at 128.
    scratch: DmaBuffer,
    bounce: DmaBuffer,
    tag: u32,
}

pub struct UsbDisk {
    name: String,
    xhci: &'static Xhci,
    dev: DeviceId,
    bulk_in: usize,
    bulk_out: usize,
    /// Endpoint addresses, for CLEAR_FEATURE(ENDPOINT_HALT).
    in_address: u8,
    out_address: u8,
    sectors: u64,
    inner: Mutex<Inner>,
}

/// Attached disks, for the tests.
static DISKS: Mutex<alloc::vec::Vec<Arc<UsbDisk>>> = Mutex::new(alloc::vec::Vec::new());

#[derive(Clone, Copy, PartialEq, Eq)]
enum Dir {
    None,
    In,
    Out,
}

impl UsbDisk {
    /// One BOT command: CBW, optional data stage from/to `data` (a DMA
    /// address), CSW. True if the device reports success.
    fn command(&self, inner: &mut Inner, cdb: &[u8], dir: Dir, data: u64, len: u32) -> bool {
        inner.tag = inner.tag.wrapping_add(1);
        let s = inner.scratch.as_mut_slice();
        s[..31].fill(0);
        s[0..4].copy_from_slice(&CBW_SIGNATURE.to_le_bytes());
        s[4..8].copy_from_slice(&inner.tag.to_le_bytes());
        s[8..12].copy_from_slice(&len.to_le_bytes());
        s[12] = if dir == Dir::In { 0x80 } else { 0 };
        s[14] = cdb.len() as u8;
        s[15..15 + cdb.len()].copy_from_slice(cdb);
        let base = inner.scratch.phys();
        if self.xhci.bulk(self.dev, self.bulk_out, base, 31).is_err() {
            self.recover(false);
            return false;
        }
        if dir != Dir::None && len > 0 {
            let ep = if dir == Dir::In { self.bulk_in } else { self.bulk_out };
            if self.xhci.bulk(self.dev, ep, data, len).is_err() {
                // A stalled data stage is followed by the CSW (BOT 6.7.2).
                self.recover(dir == Dir::In);
            }
        }
        inner.scratch.as_mut_slice()[64..77].fill(0);
        if self.xhci.bulk(self.dev, self.bulk_in, base + 64, 13).is_err() {
            self.recover(true);
            return false;
        }
        let c = &inner.scratch.as_mut_slice()[64..77];
        let sig = u32::from_le_bytes([c[0], c[1], c[2], c[3]]);
        let tag = u32::from_le_bytes([c[4], c[5], c[6], c[7]]);
        sig == CSW_SIGNATURE && tag == inner.tag && c[12] == 0
    }

    /// Un-halts a bulk endpoint after a failed transfer, on the controller
    /// and the device, so that the next command can use it.
    fn recover(&self, input: bool) {
        let (ep, address) =
            if input { (self.bulk_in, self.in_address) } else { (self.bulk_out, self.out_address) };
        if let Err(e) = self.xhci.reset_endpoint(self.dev, ep) {
            log::warn!("usb-msc: {}: endpoint reset failed: {e:?}", self.name);
        }
        let clear_halt =
            Setup { request_type: 0x02, request: 1, value: 0, index: address as u16, length: 0 };
        let _ = self.xhci.control(self.dev, clear_halt, None);
    }

    fn rw(&self, inner: &mut Inner, write: bool, lba: u64, count: usize) -> Result<(), IoError> {
        let lba = u32::try_from(lba).map_err(|_| IoError::OutOfRange)?;
        let mut cdb = [0u8; 10];
        cdb[0] = if write { WRITE_10 } else { READ_10 };
        cdb[2..6].copy_from_slice(&lba.to_be_bytes());
        cdb[7..9].copy_from_slice(&(count as u16).to_be_bytes());
        let dir = if write { Dir::Out } else { Dir::In };
        let phys = inner.bounce.phys();
        if self.command(inner, &cdb, dir, phys, (count * SECTOR) as u32) {
            Ok(())
        } else {
            Err(IoError::Device)
        }
    }
}

impl BlockDevice for UsbDisk {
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
            self.rw(&mut inner, false, lba, r.len() / SECTOR)?;
            buf[r.clone()].copy_from_slice(&inner.bounce.as_mut_slice()[..r.len()]);
            Ok(())
        })
    }
    fn write(&self, lba: u64, buf: &[u8]) -> Result<(), IoError> {
        block::check_request(self, lba, buf.len())?;
        let mut inner = self.inner.lock();
        block::chunked(lba, buf.len(), MAX_SECTORS, |lba, r| {
            inner.bounce.as_mut_slice()[..r.len()].copy_from_slice(&buf[r.clone()]);
            self.rw(&mut inner, true, lba, r.len() / SECTOR)
        })
    }
}

/// Sets up a mass-storage interface and registers it as `usbN`.
pub fn attach(xhci: &'static Xhci, dev: DeviceId, iface: &Interface) {
    let find = |kind| iface.endpoints.iter().find(|e| e.kind == kind);
    let (Some(bin), Some(bout)) = (find(EndpointKind::BulkIn), find(EndpointKind::BulkOut)) else {
        log::warn!("usb-msc: interface without bulk endpoints");
        return;
    };
    let (Some(bulk_in), Some(bulk_out)) =
        (endpoint_index(xhci, dev, bin.address), endpoint_index(xhci, dev, bout.address))
    else {
        return;
    };
    let (Some(scratch), Some(bounce)) = (DmaBuffer::new(4096), DmaBuffer::new(BOUNCE)) else {
        return;
    };
    static NEXT: core::sync::atomic::AtomicUsize = core::sync::atomic::AtomicUsize::new(0);
    let mut disk = UsbDisk {
        name: alloc::format!("usb{}", NEXT.fetch_add(1, core::sync::atomic::Ordering::Relaxed)),
        xhci,
        dev,
        bulk_in,
        bulk_out,
        in_address: bin.address,
        out_address: bout.address,
        sectors: 0,
        inner: Mutex::new(Inner { scratch, bounce, tag: 0 }),
    };
    let mut inner = disk.inner.lock();
    // The medium may report "not ready" or a unit attention at first;
    // REQUEST SENSE clears the latter.
    let reply = inner.scratch.phys() + 128;
    let ready = (0..20).any(|_| {
        if disk.command(&mut inner, &[TEST_UNIT_READY, 0, 0, 0, 0, 0], Dir::None, 0, 0) {
            return true;
        }
        disk.command(&mut inner, &[REQUEST_SENSE, 0, 0, 0, 18, 0], Dir::In, reply, 18);
        let _ = crate::sched::sleep_ms(10);
        false
    });
    if !ready {
        log::warn!("usb-msc: unit not ready");
        return;
    }
    let mut cdb = [0u8; 10];
    cdb[0] = READ_CAPACITY_10;
    if !disk.command(&mut inner, &cdb, Dir::In, reply, 8) {
        log::warn!("usb-msc: read capacity failed");
        return;
    }
    let r = &inner.scratch.as_mut_slice()[128..136];
    let last = u32::from_be_bytes([r[0], r[1], r[2], r[3]]);
    let block_size = u32::from_be_bytes([r[4], r[5], r[6], r[7]]);
    if block_size as usize != SECTOR {
        log::warn!("usb-msc: {block_size}-byte blocks are not supported");
        return;
    }
    drop(inner);
    disk.sectors = last as u64 + 1;
    log::info!("usb-msc: {} on slot {}, {} sectors", disk.name, dev.slot, disk.sectors);
    let disk = Arc::new(disk);
    DISKS.lock().push(disk.clone());
    block::register(disk);
}

/// A halted bulk endpoint is recovered and the disk keeps working.
fn stall_recovery() {
    let Some(disk) = DISKS.lock().first().cloned() else { return };
    let mut inner = disk.inner.lock();
    let csw = inner.scratch.phys() + 64;
    // A bulk IN with no command outstanding: the device stalls it.
    let r = disk.xhci.bulk(disk.dev, disk.bulk_in, csw, 13);
    crate::check!(matches!(r, Err(super::TransferError::Failed(_))));
    disk.recover(true);
    let ready = &[TEST_UNIT_READY, 0, 0, 0, 0, 0];
    crate::check!(disk.command(&mut inner, ready, Dir::None, 0, 0));
    let data = inner.bounce.phys();
    let mut cdb = [0u8; 10];
    cdb[0] = READ_10;
    cdb[8] = 1;
    crate::check!(disk.command(&mut inner, &cdb, Dir::In, data, SECTOR as u32));
}
crate::ktest!("usb_msc", stall_recovery);
