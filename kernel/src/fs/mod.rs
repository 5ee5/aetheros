//! File systems: the [`FileSystem`] interface, ext2, and the VFS on top.

pub mod ext2;
mod tests;
pub mod vfs;

use alloc::string::String;
use alloc::vec::Vec;

pub type Ino = u32;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FsError {
    NotFound,
    Exists,
    NotDir,
    IsDir,
    NotEmpty,
    NoSpace,
    Io,
    Invalid,
    NameTooLong,
    TooBig,
}

pub type FsResult<T> = Result<T, FsError>;

pub const S_IFMT: u16 = 0xf000;
pub const S_IFDIR: u16 = 0x4000;
pub const S_IFREG: u16 = 0x8000;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Metadata {
    pub mode: u16,
    pub nlink: u16,
    pub uid: u32,
    pub gid: u32,
    pub size: u64,
    pub mtime: u32,
}

impl Metadata {
    pub fn is_dir(&self) -> bool {
        self.mode & S_IFMT == S_IFDIR
    }
}

/// An inode-number based file system. Paths are the VFS's business;
/// operations here take a directory inode and a single name.
pub trait FileSystem: Send + Sync {
    fn root(&self) -> Ino;
    fn lookup(&self, dir: Ino, name: &str) -> FsResult<Ino>;
    fn metadata(&self, ino: Ino) -> FsResult<Metadata>;
    fn read(&self, ino: Ino, offset: u64, buf: &mut [u8]) -> FsResult<usize>;
    fn write(&self, ino: Ino, offset: u64, buf: &[u8]) -> FsResult<usize>;
    fn truncate(&self, ino: Ino) -> FsResult<()>;
    /// Entry names in on-disk order, `.` and `..` included.
    fn list(&self, dir: Ino) -> FsResult<Vec<String>>;
    fn create(&self, dir: Ino, name: &str, uid: u32, gid: u32) -> FsResult<Ino>;
    fn mkdir(&self, dir: Ino, name: &str, uid: u32, gid: u32) -> FsResult<Ino>;
    fn unlink(&self, dir: Ino, name: &str) -> FsResult<()>;
    fn rmdir(&self, dir: Ino, name: &str) -> FsResult<()>;
    fn rename(&self, from_dir: Ino, from: &str, to_dir: Ino, to: &str) -> FsResult<()>;
    fn set_mode(&self, ino: Ino, mode: u16) -> FsResult<()>;
    fn set_owner(&self, ino: Ino, uid: u32, gid: u32) -> FsResult<()>;
    /// (total bytes, free bytes).
    fn usage(&self) -> (u64, u64);
}

/// Probes every block device's GPT for an ext2 partition that looks like
/// our root (has /bin/login or /etc/passwd) and mounts the first one.
/// USB is tried first, then AHCI, then NVMe, as in the reference.
pub fn mount_root() -> bool {
    let mut devs = crate::block::devices();
    let rank = |n: &str| ["usb", "ahci", "nvme"].iter().position(|p| n.starts_with(p)).unwrap_or(9);
    devs.sort_by_key(|d| rank(d.name()));
    for dev in devs {
        for (i, entry) in crate::block::gpt::read(&dev).into_iter().enumerate() {
            if entry.type_guid == crate::block::gpt::ESP_TYPE {
                continue;
            }
            let Some(fs) = ext2::Ext2::mount(entry.partition.clone()) else { continue };
            let has = |dir: &str, name: &str| {
                fs.lookup(fs.root(), dir).and_then(|d| fs.lookup(d, name)).is_ok()
            };
            let looks_like_root = has("bin", "login") || has("etc", "passwd");
            if !looks_like_root {
                continue;
            }
            let label: alloc::string::String =
                dev.name().chars().take_while(|c| c.is_ascii_alphabetic()).collect();
            log::info!(
                "vfs: mounted ext2 root on {label} partition {i} ({} KiB blocks)",
                fs.block_size() / 1024
            );
            vfs::mount_root(fs);
            return true;
        }
    }
    log::info!("vfs: no ext2 root found");
    false
}
