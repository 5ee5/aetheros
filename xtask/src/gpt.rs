//! Minimal GPT writer (protective MBR + primary/backup header and entries).

use anyhow::{Result, ensure};

pub const SECTOR: u64 = 512;
const ENTRIES: u64 = 128;
const ENTRY_SIZE: u64 = 128;
const ENTRY_SECTORS: u64 = ENTRIES * ENTRY_SIZE / SECTOR; // 32

pub const ESP_TYPE: &str = "C12A7328-F81F-11D2-BA4B-00A0C93EC93B";
pub const LINUX_FS_TYPE: &str = "0FC63DAF-8483-4772-8E79-3D69D8477DE4";

pub struct Partition {
    pub type_guid: &'static str,
    pub name: &'static str,
    pub first_lba: u64,
    pub last_lba: u64, // inclusive
}

/// Encodes a textual GUID in the GPT mixed-endian byte order.
fn guid_bytes(s: &str) -> [u8; 16] {
    let hex: String = s.chars().filter(|c| *c != '-').collect();
    let raw: Vec<u8> =
        (0..16).map(|i| u8::from_str_radix(&hex[2 * i..2 * i + 2], 16).unwrap()).collect();
    let mut out = [0u8; 16];
    out[0..4].copy_from_slice(&[raw[3], raw[2], raw[1], raw[0]]);
    out[4..6].copy_from_slice(&[raw[5], raw[4]]);
    out[6..8].copy_from_slice(&[raw[7], raw[6]]);
    out[8..16].copy_from_slice(&raw[8..16]);
    out
}

/// Deterministic per-partition GUID so images are reproducible.
fn unique_guid(seed: u64) -> [u8; 16] {
    let mut g = [0u8; 16];
    g[..8].copy_from_slice(&0xae7e_4e05_0000_0000u64.wrapping_add(seed).to_le_bytes());
    g[8..].copy_from_slice(&0x5275_7374_4f53_0001u64.wrapping_add(seed).to_le_bytes());
    g[7] = (g[7] & 0x0f) | 0x40; // version 4
    g[8] = (g[8] & 0x3f) | 0x80; // variant
    g
}

/// First usable LBA for partition data.
pub const FIRST_USABLE: u64 = 2 + ENTRY_SECTORS;

/// Writes the partition tables into `disk` (whose length is the disk size).
pub fn write(disk: &mut [u8], parts: &[Partition]) -> Result<()> {
    let total = disk.len() as u64 / SECTOR;
    let last_usable = total - 2 - ENTRY_SECTORS;
    for p in parts {
        ensure!(
            p.first_lba >= FIRST_USABLE && p.last_lba <= last_usable && p.first_lba <= p.last_lba,
            "partition {} out of range",
            p.name
        );
    }

    // Protective MBR.
    let mbr = &mut disk[..512];
    mbr[446..462]
        .copy_from_slice(&[0, 0, 2, 0, 0xee, 0xff, 0xff, 0xff, 1, 0, 0, 0, 0xff, 0xff, 0xff, 0xff]);
    let mbr_len = (total - 1).min(u32::MAX as u64) as u32;
    mbr[458..462].copy_from_slice(&mbr_len.to_le_bytes());
    mbr[510] = 0x55;
    mbr[511] = 0xaa;

    let mut entries = vec![0u8; (ENTRIES * ENTRY_SIZE) as usize];
    for (i, p) in parts.iter().enumerate() {
        let e = &mut entries[i * ENTRY_SIZE as usize..(i + 1) * ENTRY_SIZE as usize];
        e[0..16].copy_from_slice(&guid_bytes(p.type_guid));
        e[16..32].copy_from_slice(&unique_guid(i as u64 + 1));
        e[32..40].copy_from_slice(&p.first_lba.to_le_bytes());
        e[40..48].copy_from_slice(&p.last_lba.to_le_bytes());
        for (j, c) in p.name.encode_utf16().take(36).enumerate() {
            e[56 + 2 * j..58 + 2 * j].copy_from_slice(&c.to_le_bytes());
        }
    }
    let entries_crc = crc32fast::hash(&entries);

    let header = |my_lba: u64, alt_lba: u64, entries_lba: u64| {
        let mut h = vec![0u8; 92];
        h[0..8].copy_from_slice(b"EFI PART");
        h[8..12].copy_from_slice(&0x0001_0000u32.to_le_bytes());
        h[12..16].copy_from_slice(&92u32.to_le_bytes());
        h[24..32].copy_from_slice(&my_lba.to_le_bytes());
        h[32..40].copy_from_slice(&alt_lba.to_le_bytes());
        h[40..48].copy_from_slice(&FIRST_USABLE.to_le_bytes());
        h[48..56].copy_from_slice(&last_usable.to_le_bytes());
        h[56..72].copy_from_slice(&unique_guid(0));
        h[72..80].copy_from_slice(&entries_lba.to_le_bytes());
        h[80..84].copy_from_slice(&(ENTRIES as u32).to_le_bytes());
        h[84..88].copy_from_slice(&(ENTRY_SIZE as u32).to_le_bytes());
        h[88..92].copy_from_slice(&entries_crc.to_le_bytes());
        let crc = crc32fast::hash(&h);
        h[16..20].copy_from_slice(&crc.to_le_bytes());
        h
    };

    let put = |disk: &mut [u8], lba: u64, bytes: &[u8]| {
        let off = (lba * SECTOR) as usize;
        disk[off..off + bytes.len()].copy_from_slice(bytes);
    };
    put(disk, 1, &header(1, total - 1, 2));
    put(disk, 2, &entries);
    put(disk, total - 1 - ENTRY_SECTORS, &entries);
    put(disk, total - 1, &header(total - 1, 1, total - 1 - ENTRY_SECTORS));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn esp_guid_encoding() {
        // Known on-disk bytes of the ESP type GUID.
        assert_eq!(
            guid_bytes(ESP_TYPE),
            [
                0x28, 0x73, 0x2a, 0xc1, 0x1f, 0xf8, 0xd2, 0x11, 0xba, 0x4b, 0x00, 0xa0, 0xc9, 0x3e,
                0xc9, 0x3b
            ]
        );
    }
}
