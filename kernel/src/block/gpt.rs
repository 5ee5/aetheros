//! GUID partition table (primary header only).

use alloc::sync::Arc;
use alloc::vec::Vec;

use super::{BlockDevice, Partition, SECTOR};

/// EFI system partition type GUID, as stored on disk.
pub const ESP_TYPE: [u8; 16] = [
    0x28, 0x73, 0x2a, 0xc1, 0x1f, 0xf8, 0xd2, 0x11, 0xba, 0x4b, 0x00, 0xa0, 0xc9, 0x3e, 0xc9, 0x3b,
];

pub struct Entry {
    pub type_guid: [u8; 16],
    pub partition: Arc<Partition>,
}

/// Reads the partition entries of `dev` (empty if it has no GPT).
pub fn read(dev: &Arc<dyn BlockDevice>) -> Vec<Entry> {
    let mut hdr = [0u8; SECTOR];
    if dev.read(1, &mut hdr).is_err() || &hdr[..8] != b"EFI PART" {
        return Vec::new();
    }
    let u32_at = |o: usize| u32::from_le_bytes(hdr[o..o + 4].try_into().unwrap());
    let entries_lba = u64::from_le_bytes(hdr[72..80].try_into().unwrap());
    let count = u32_at(80).min(128) as usize;
    let size = u32_at(84) as usize;
    if !(128..=SECTOR).contains(&size) || !SECTOR.is_multiple_of(size) {
        return Vec::new();
    }
    let mut table = alloc::vec![0u8; (count * size).next_multiple_of(SECTOR)];
    if dev.read(entries_lba, &mut table).is_err() {
        return Vec::new();
    }
    let mut out = Vec::new();
    for (i, e) in table.chunks(size).take(count).enumerate() {
        let type_guid: [u8; 16] = e[..16].try_into().unwrap();
        let first = u64::from_le_bytes(e[32..40].try_into().unwrap());
        let last = u64::from_le_bytes(e[40..48].try_into().unwrap());
        if type_guid == [0; 16] || last < first || last >= dev.sectors() {
            continue;
        }
        out.push(Entry {
            type_guid,
            partition: Arc::new(Partition::new(dev.clone(), i, first, last - first + 1)),
        });
    }
    out
}
