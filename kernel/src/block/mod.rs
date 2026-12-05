//! Block devices (512-byte sectors) and partitions.

pub mod gpt;

use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;

use crate::sync::IrqSpinLock;

pub const SECTOR: usize = 512;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IoError {
    /// The device reported an error or timed out.
    Device,
    /// Request outside the device.
    OutOfRange,
}

pub trait BlockDevice: Send + Sync {
    fn name(&self) -> &str;
    fn sectors(&self) -> u64;
    /// Reads `buf.len() / 512` sectors starting at `lba`.
    fn read(&self, lba: u64, buf: &mut [u8]) -> Result<(), IoError>;
    /// Writes `buf.len() / 512` sectors starting at `lba`.
    fn write(&self, lba: u64, buf: &[u8]) -> Result<(), IoError>;
}

fn check(dev: &dyn BlockDevice, lba: u64, len: usize) -> Result<(), IoError> {
    assert!(len.is_multiple_of(SECTOR), "unaligned block request");
    match lba.checked_add((len / SECTOR) as u64) {
        Some(end) if end <= dev.sectors() => Ok(()),
        _ => Err(IoError::OutOfRange),
    }
}

/// A slice of a device.
pub struct Partition {
    name: String,
    dev: Arc<dyn BlockDevice>,
    first: u64,
    count: u64,
}

impl Partition {
    pub fn new(dev: Arc<dyn BlockDevice>, index: usize, first: u64, count: u64) -> Self {
        Self { name: alloc::format!("{}p{index}", dev.name()), dev, first, count }
    }
    pub fn device(&self) -> &Arc<dyn BlockDevice> {
        &self.dev
    }
}

impl BlockDevice for Partition {
    fn name(&self) -> &str {
        &self.name
    }
    fn sectors(&self) -> u64 {
        self.count
    }
    fn read(&self, lba: u64, buf: &mut [u8]) -> Result<(), IoError> {
        check(self, lba, buf.len())?;
        self.dev.read(self.first + lba, buf)
    }
    fn write(&self, lba: u64, buf: &[u8]) -> Result<(), IoError> {
        check(self, lba, buf.len())?;
        self.dev.write(self.first + lba, buf)
    }
}

/// Splits a request into chunks of at most `max` sectors.
pub fn chunked(
    lba: u64,
    len: usize,
    max_sectors: usize,
    mut f: impl FnMut(u64, core::ops::Range<usize>) -> Result<(), IoError>,
) -> Result<(), IoError> {
    let mut done = 0;
    while done < len {
        let n = (len - done).min(max_sectors * SECTOR);
        f(lba + (done / SECTOR) as u64, done..done + n)?;
        done += n;
    }
    Ok(())
}

static DEVICES: IrqSpinLock<Vec<Arc<dyn BlockDevice>>> = IrqSpinLock::new(Vec::new());

pub fn register(dev: Arc<dyn BlockDevice>) {
    log::info!("block: {} ({} MiB)", dev.name(), (dev.sectors() * SECTOR as u64) >> 20);
    DEVICES.lock().push(dev);
}

pub fn devices() -> Vec<Arc<dyn BlockDevice>> {
    DEVICES.lock().clone()
}

pub(crate) fn check_request(dev: &dyn BlockDevice, lba: u64, len: usize) -> Result<(), IoError> {
    check(dev, lba, len)
}
