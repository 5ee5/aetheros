//! Disk image assembly: GPT with an ESP (FAT, loader + kernel + cmdline)
//! and, once the kernel has a filesystem, an ext2 root partition.

use std::fs::{self, File, OpenOptions};
use std::io::{Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};

use crate::gpt::{self, Partition, SECTOR};

pub const ESP_MIB: u64 = 64;

pub struct BootFiles {
    pub loader: PathBuf,
    pub kernel: PathBuf,
}

/// Formats a FAT ESP image file containing the boot files.
fn build_esp(path: &Path, files: &BootFiles, cmdline: &str) -> Result<()> {
    let file = OpenOptions::new().read(true).write(true).create(true).truncate(true).open(path)?;
    file.set_len(ESP_MIB << 20)?;
    fatfs::format_volume(&file, fatfs::FormatVolumeOptions::new().volume_label(*b"AETHEROS   "))?;
    let fs = fatfs::FileSystem::new(&file, fatfs::FsOptions::new())?;
    let root = fs.root_dir();
    let put = |dir: &fatfs::Dir<&File>, name: &str, data: &[u8]| -> Result<()> {
        let mut f = dir.create_file(name)?;
        f.truncate()?;
        f.write_all(data)?;
        Ok(())
    };
    let efi = root.create_dir("EFI")?;
    put(&efi.create_dir("BOOT")?, "BOOTX64.EFI", &fs::read(&files.loader)?)?;
    let os = efi.create_dir("OS")?;
    put(&os, "KERNEL.ELF", &fs::read(&files.kernel)?)?;
    put(&os, "CMDLINE", cmdline.as_bytes())?;
    Ok(())
}

/// Builds `out`: GPT, partition 1 = ESP, partition 2 = optional root image.
/// Returns the root partition's byte offset and length (0, 0 without one).
pub fn build_disk(
    out: &Path,
    files: &BootFiles,
    cmdline: &str,
    root: Option<&Path>,
) -> Result<(u64, u64)> {
    let esp_path = out.with_extension("esp");
    build_esp(&esp_path, files, cmdline).context("building ESP")?;

    let mib = 1 << 20;
    let esp_first = mib / SECTOR; // 1 MiB aligned
    let esp_sectors = (ESP_MIB << 20) / SECTOR;
    let mut parts = vec![Partition {
        type_guid: gpt::ESP_TYPE,
        name: "EFI System",
        first_lba: esp_first,
        last_lba: esp_first + esp_sectors - 1,
    }];
    let root_len = match root {
        Some(r) => fs::metadata(r)?.len(),
        None => 0,
    };
    let root_first = esp_first + esp_sectors;
    if root.is_some() {
        parts.push(Partition {
            type_guid: gpt::LINUX_FS_TYPE,
            name: "AetherOS root",
            first_lba: root_first,
            last_lba: root_first + root_len.div_ceil(SECTOR) - 1,
        });
    }
    // Trailing 1 MiB holds the backup GPT.
    let total = (root_first * SECTOR + root_len.next_multiple_of(mib) + mib) as usize;

    let mut table = vec![0u8; total];
    gpt::write(&mut table, &parts)?;
    let mut img = File::create(out)?;
    img.write_all(&table)?;
    img.seek(SeekFrom::Start(esp_first * SECTOR))?;
    img.write_all(&fs::read(&esp_path)?)?;
    if let Some(r) = root {
        img.seek(SeekFrom::Start(root_first * SECTOR))?;
        img.write_all(&fs::read(r)?)?;
    }
    fs::remove_file(&esp_path)?;
    Ok(if root.is_some() { (root_first * SECTOR, root_len) } else { (0, 0) })
}
