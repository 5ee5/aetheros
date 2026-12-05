//! ext2 (revision 0 and 1, 1–4 KiB blocks), read and write.
//!
//! Metadata is kept as raw on-disk bytes with typed accessors, so fields
//! this driver does not know about survive a write-back untouched. All
//! operations run under one mutex; blocks go through a small write-through
//! cache.

use alloc::collections::BTreeMap;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec;
use alloc::vec::Vec;

use super::{FileSystem, FsError, FsResult, Ino, Metadata, S_IFDIR, S_IFMT, S_IFREG};
use crate::arch::x86_64::rtc;
use crate::block::{BlockDevice, SECTOR};
use crate::sync::Mutex;

const MAGIC: u16 = 0xef53;
const ROOT_INO: Ino = 2;
const INCOMPAT_FILETYPE: u32 = 0x2;
const SUPPORTED_INCOMPAT: u32 = INCOMPAT_FILETYPE;
/// Hashed-directory flag: we write directories linearly, so it is cleared
/// whenever we change one (the linear format stays valid underneath).
const INDEX_FL: u32 = 0x1000;
const FT_REG: u8 = 1;
const FT_DIR: u8 = 2;
const NAME_MAX: usize = 255;
const CACHE_BLOCKS: usize = 256;

fn get16(b: &[u8], o: usize) -> u16 {
    u16::from_le_bytes([b[o], b[o + 1]])
}
fn get32(b: &[u8], o: usize) -> u32 {
    u32::from_le_bytes(b[o..o + 4].try_into().unwrap())
}
fn put16(b: &mut [u8], o: usize, v: u16) {
    b[o..o + 2].copy_from_slice(&v.to_le_bytes());
}
fn put32(b: &mut [u8], o: usize, v: u32) {
    b[o..o + 4].copy_from_slice(&v.to_le_bytes());
}

/// An inode as stored on disk (`inode_size` bytes).
#[derive(Clone)]
struct Inode(Vec<u8>);

impl Inode {
    fn mode(&self) -> u16 {
        get16(&self.0, 0)
    }
    fn set_mode(&mut self, v: u16) {
        put16(&mut self.0, 0, v)
    }
    fn uid(&self) -> u32 {
        get16(&self.0, 2) as u32 | (get16(&self.0, 120) as u32) << 16
    }
    fn gid(&self) -> u32 {
        get16(&self.0, 24) as u32 | (get16(&self.0, 122) as u32) << 16
    }
    fn set_owner(&mut self, uid: u32, gid: u32) {
        put16(&mut self.0, 2, uid as u16);
        put16(&mut self.0, 120, (uid >> 16) as u16);
        put16(&mut self.0, 24, gid as u16);
        put16(&mut self.0, 122, (gid >> 16) as u16);
    }
    fn size(&self) -> u64 {
        // The high half is i_dir_acl for directories in revision 0.
        let hi = if self.is_dir() { 0 } else { get32(&self.0, 108) as u64 };
        get32(&self.0, 4) as u64 | hi << 32
    }
    fn set_size(&mut self, v: u64) {
        put32(&mut self.0, 4, v as u32);
        if !self.is_dir() {
            put32(&mut self.0, 108, (v >> 32) as u32);
        }
    }
    fn links(&self) -> u16 {
        get16(&self.0, 26)
    }
    fn set_links(&mut self, v: u16) {
        put16(&mut self.0, 26, v)
    }
    fn sectors(&self) -> u32 {
        get32(&self.0, 28)
    }
    fn set_sectors(&mut self, v: u32) {
        put32(&mut self.0, 28, v)
    }
    fn flags(&self) -> u32 {
        get32(&self.0, 32)
    }
    fn set_flags(&mut self, v: u32) {
        put32(&mut self.0, 32, v)
    }
    fn mtime(&self) -> u32 {
        get32(&self.0, 16)
    }
    fn set_dtime(&mut self, v: u32) {
        put32(&mut self.0, 20, v)
    }
    /// Sets ctime and mtime (and atime when `access`).
    fn touch(&mut self, now: u32, access: bool) {
        if access {
            put32(&mut self.0, 8, now);
        }
        put32(&mut self.0, 12, now);
        put32(&mut self.0, 16, now);
    }
    fn block(&self, i: usize) -> u32 {
        get32(&self.0, 40 + 4 * i)
    }
    fn set_block(&mut self, i: usize, v: u32) {
        put32(&mut self.0, 40 + 4 * i, v)
    }
    fn is_dir(&self) -> bool {
        self.mode() & S_IFMT == S_IFDIR
    }
}

/// One directory record, located in a directory block.
struct Dirent {
    ino: Ino,
    rec_len: usize,
    name_len: usize,
}

fn parse_dirent(block: &[u8], off: usize, filetype: bool) -> Option<Dirent> {
    if off + 8 > block.len() {
        return None;
    }
    let rec_len = get16(block, off + 4) as usize;
    let name_len = if filetype { block[off + 6] as usize } else { get16(block, off + 6) as usize };
    if rec_len < 8
        || !rec_len.is_multiple_of(4)
        || off + rec_len > block.len()
        || 8 + name_len > rec_len
    {
        return None;
    }
    Some(Dirent { ino: get32(block, off), rec_len, name_len })
}

fn dirent_size(name_len: usize) -> usize {
    (8 + name_len).next_multiple_of(4)
}

struct Cache {
    blocks: BTreeMap<u32, (Vec<u8>, u64)>,
    clock: u64,
}

struct Inner {
    dev: Arc<dyn BlockDevice>,
    bs: usize,
    sb: Vec<u8>,
    groups: u32,
    inodes_per_group: u32,
    blocks_per_group: u32,
    inode_size: usize,
    first_data_block: u32,
    gdt_block: u32,
    filetype: bool,
    cache: Cache,
}

pub struct Ext2 {
    inner: Mutex<Inner>,
}

impl Inner {
    // ------------------------------------------------------------ blocks

    fn read_block(&mut self, b: u32) -> FsResult<Vec<u8>> {
        self.cache.clock += 1;
        let now = self.cache.clock;
        if let Some((data, used)) = self.cache.blocks.get_mut(&b) {
            *used = now;
            return Ok(data.clone());
        }
        let mut data = vec![0u8; self.bs];
        let spb = (self.bs / SECTOR) as u64;
        self.dev.read(b as u64 * spb, &mut data).map_err(|_| FsError::Io)?;
        self.cache_put(b, data.clone());
        Ok(data)
    }

    fn write_block(&mut self, b: u32, data: &[u8]) -> FsResult<()> {
        debug_assert_eq!(data.len(), self.bs);
        let spb = (self.bs / SECTOR) as u64;
        self.dev.write(b as u64 * spb, data).map_err(|_| FsError::Io)?;
        self.cache_put(b, data.to_vec());
        Ok(())
    }

    fn cache_put(&mut self, b: u32, data: Vec<u8>) {
        self.cache.clock += 1;
        if self.cache.blocks.len() >= CACHE_BLOCKS && !self.cache.blocks.contains_key(&b) {
            let oldest =
                self.cache.blocks.iter().min_by_key(|(_, (_, used))| *used).map(|(k, _)| *k);
            if let Some(k) = oldest {
                self.cache.blocks.remove(&k);
            }
        }
        let now = self.cache.clock;
        self.cache.blocks.insert(b, (data, now));
    }

    fn write_super(&mut self) -> FsResult<()> {
        // The superblock lives at byte 1024 whatever the block size.
        let mut sectors = vec![0u8; 1024];
        sectors.copy_from_slice(&self.sb);
        self.dev.write(2, &sectors).map_err(|_| FsError::Io)?;
        // Keep a cached copy of the block holding it coherent.
        let (blk, off) = if self.bs == 1024 { (1, 0) } else { (0, 1024) };
        if let Some((data, _)) = self.cache.blocks.get_mut(&blk) {
            data[off..off + 1024].copy_from_slice(&self.sb);
        }
        Ok(())
    }

    // ------------------------------------------------- group descriptors

    fn bgd_location(&self, g: u32) -> (u32, usize) {
        let per_block = (self.bs / 32) as u32;
        (self.gdt_block + g / per_block, (g % per_block) as usize * 32)
    }

    fn bgd(&mut self, g: u32) -> FsResult<[u8; 32]> {
        let (b, off) = self.bgd_location(g);
        Ok(self.read_block(b)?[off..off + 32].try_into().unwrap())
    }

    fn set_bgd(&mut self, g: u32, d: &[u8; 32]) -> FsResult<()> {
        let (b, off) = self.bgd_location(g);
        let mut block = self.read_block(b)?;
        block[off..off + 32].copy_from_slice(d);
        self.write_block(b, &block)
    }

    // ------------------------------------------------------------ inodes

    fn inode_location(&mut self, ino: Ino) -> FsResult<(u32, usize)> {
        if ino == 0 || ino > get32(&self.sb, 0) {
            return Err(FsError::Invalid);
        }
        let g = (ino - 1) / self.inodes_per_group;
        let index = ((ino - 1) % self.inodes_per_group) as usize;
        let table = get32(&self.bgd(g)?, 8);
        let byte = index * self.inode_size;
        Ok((table + (byte / self.bs) as u32, byte % self.bs))
    }

    fn inode(&mut self, ino: Ino) -> FsResult<Inode> {
        let (b, off) = self.inode_location(ino)?;
        Ok(Inode(self.read_block(b)?[off..off + self.inode_size].to_vec()))
    }

    fn set_inode(&mut self, ino: Ino, inode: &Inode) -> FsResult<()> {
        let (b, off) = self.inode_location(ino)?;
        let mut block = self.read_block(b)?;
        block[off..off + self.inode_size].copy_from_slice(&inode.0);
        self.write_block(b, &block)
    }

    // -------------------------------------------------------- allocation

    /// Finds and sets a clear bit in a block or inode bitmap; updates the
    /// free counts in the group descriptor and the superblock.
    fn alloc_bit(&mut self, inodes: bool, dir: bool) -> FsResult<u32> {
        let (bitmap_field, count_field, sb_count, per_group, total) = if inodes {
            (4, 14, 16, self.inodes_per_group, get32(&self.sb, 0))
        } else {
            (0, 12, 12, self.blocks_per_group, get32(&self.sb, 4))
        };
        for g in 0..self.groups {
            let mut d = self.bgd(g)?;
            if get16(&d, count_field) == 0 {
                continue;
            }
            let bitmap_block = get32(&d, bitmap_field);
            let mut bitmap = self.read_block(bitmap_block)?;
            let first = if inodes { 1 } else { self.first_data_block };
            // Inodes are numbered from 1 but counted from 0; blocks below
            // first_data_block count towards the total.
            let base = if inodes { 0 } else { first };
            let limit = per_group.min(total.saturating_sub(base + g * per_group));
            let Some(bit) = (0..limit).find(|&i| bitmap[(i / 8) as usize] & (1 << (i % 8)) == 0)
            else {
                continue;
            };
            bitmap[(bit / 8) as usize] |= 1 << (bit % 8);
            self.write_block(bitmap_block, &bitmap)?;
            let c = get16(&d, count_field);
            put16(&mut d, count_field, c - 1);
            if inodes && dir {
                let c = get16(&d, 16);
                put16(&mut d, 16, c + 1);
            }
            self.set_bgd(g, &d)?;
            let free = get32(&self.sb, sb_count);
            put32(&mut self.sb, sb_count, free - 1);
            self.write_super()?;
            return Ok(first + g * per_group + bit);
        }
        Err(FsError::NoSpace)
    }

    fn free_bit(&mut self, inodes: bool, n: u32, dir: bool) -> FsResult<()> {
        let (bitmap_field, count_field, sb_count, per_group) = if inodes {
            (4, 14, 16, self.inodes_per_group)
        } else {
            (0, 12, 12, self.blocks_per_group)
        };
        let first = if inodes { 1 } else { self.first_data_block };
        let g = (n - first) / per_group;
        let bit = (n - first) % per_group;
        let mut d = self.bgd(g)?;
        let bitmap_block = get32(&d, bitmap_field);
        let mut bitmap = self.read_block(bitmap_block)?;
        if bitmap[(bit / 8) as usize] & (1 << (bit % 8)) == 0 {
            log::warn!("ext2: freeing free {} {n}", if inodes { "inode" } else { "block" });
            return Ok(());
        }
        bitmap[(bit / 8) as usize] &= !(1 << (bit % 8));
        self.write_block(bitmap_block, &bitmap)?;
        let c = get16(&d, count_field);
        put16(&mut d, count_field, c + 1);
        if inodes && dir {
            let c = get16(&d, 16);
            put16(&mut d, 16, c - 1);
        }
        self.set_bgd(g, &d)?;
        let free = get32(&self.sb, sb_count);
        put32(&mut self.sb, sb_count, free + 1);
        self.write_super()
    }

    fn alloc_block(&mut self) -> FsResult<u32> {
        let b = self.alloc_bit(false, false)?;
        let zero = vec![0u8; self.bs];
        self.write_block(b, &zero)?;
        Ok(b)
    }

    // ------------------------------------------------------ block mapping

    fn ptrs_per_block(&self) -> usize {
        self.bs / 4
    }

    /// Physical block of file block `index` (0 = hole). With `alloc`,
    /// missing data and indirect blocks are allocated (and counted in the
    /// inode, which the caller writes back).
    fn bmap(&mut self, inode: &mut Inode, index: usize, alloc: bool) -> FsResult<u32> {
        let p = self.ptrs_per_block();
        let (slot, path): (usize, Vec<usize>) = if index < 12 {
            (index, vec![])
        } else if index < 12 + p {
            (12, vec![index - 12])
        } else if index < 12 + p + p * p {
            let i = index - 12 - p;
            (13, vec![i / p, i % p])
        } else if index < 12 + p + p * p + p * p * p {
            let i = index - 12 - p - p * p;
            (14, vec![i / (p * p), (i / p) % p, i % p])
        } else {
            return Err(FsError::TooBig);
        };
        let spb = (self.bs / SECTOR) as u32;
        let mut cur = inode.block(slot);
        if cur == 0 {
            if !alloc {
                return Ok(0);
            }
            cur = self.alloc_block()?;
            inode.set_block(slot, cur);
            inode.set_sectors(inode.sectors() + spb);
        }
        for i in path {
            let mut table = self.read_block(cur)?;
            let mut next = get32(&table, 4 * i);
            if next == 0 {
                if !alloc {
                    return Ok(0);
                }
                next = self.alloc_block()?;
                put32(&mut table, 4 * i, next);
                self.write_block(cur, &table)?;
                inode.set_sectors(inode.sectors() + spb);
            }
            cur = next;
        }
        Ok(cur)
    }

    /// Frees every block of `inode` (data and indirect) and empties it.
    fn free_blocks(&mut self, inode: &mut Inode) -> FsResult<()> {
        fn free_tree(fs: &mut Inner, b: u32, depth: u32) -> FsResult<()> {
            if b == 0 {
                return Ok(());
            }
            if depth > 0 {
                let table = fs.read_block(b)?;
                for i in 0..fs.ptrs_per_block() {
                    free_tree(fs, get32(&table, 4 * i), depth - 1)?;
                }
            }
            fs.cache.blocks.remove(&b);
            fs.free_bit(false, b, false)
        }
        for slot in 0..15usize {
            let depth = slot.saturating_sub(11) as u32;
            free_tree(self, inode.block(slot), depth)?;
            inode.set_block(slot, 0);
        }
        inode.set_sectors(0);
        inode.set_size(0);
        Ok(())
    }

    // --------------------------------------------------------- file data

    fn read_data(&mut self, ino: Ino, offset: u64, buf: &mut [u8]) -> FsResult<usize> {
        let mut inode = self.inode(ino)?;
        let size = inode.size();
        if offset >= size {
            return Ok(0);
        }
        let len = buf.len().min((size - offset) as usize);
        let mut done = 0;
        while done < len {
            let pos = offset + done as u64;
            let index = (pos / self.bs as u64) as usize;
            let within = (pos % self.bs as u64) as usize;
            let n = (self.bs - within).min(len - done);
            let b = self.bmap(&mut inode, index, false)?;
            if b == 0 {
                buf[done..done + n].fill(0);
            } else {
                let data = self.read_block(b)?;
                buf[done..done + n].copy_from_slice(&data[within..within + n]);
            }
            done += n;
        }
        Ok(len)
    }

    fn write_data(&mut self, ino: Ino, offset: u64, buf: &[u8]) -> FsResult<usize> {
        let mut inode = self.inode(ino)?;
        if offset.checked_add(buf.len() as u64).is_none_or(|e| e > u32::MAX as u64) {
            return Err(FsError::TooBig);
        }
        let mut done = 0;
        let mut result = Ok(());
        while done < buf.len() {
            let pos = offset + done as u64;
            let index = (pos / self.bs as u64) as usize;
            let within = (pos % self.bs as u64) as usize;
            let n = (self.bs - within).min(buf.len() - done);
            let b = match self.bmap(&mut inode, index, true) {
                Ok(b) => b,
                Err(e) => {
                    result = Err(e);
                    break;
                }
            };
            let mut data = if n == self.bs { vec![0u8; self.bs] } else { self.read_block(b)? };
            data[within..within + n].copy_from_slice(&buf[done..done + n]);
            self.write_block(b, &data)?;
            done += n;
            if pos + n as u64 > inode.size() {
                inode.set_size(pos + n as u64);
            }
        }
        inode.touch(rtc::unix_time() as u32, false);
        self.set_inode(ino, &inode)?;
        match result {
            Err(e) if done == 0 => Err(e),
            _ => Ok(done),
        }
    }

    // -------------------------------------------------------- directories

    /// Calls `f(block_index, block, offset, entry)` for every record until
    /// it returns `Some`.
    fn scan_dir<R>(
        &mut self,
        dir: &mut Inode,
        mut f: impl FnMut(usize, &[u8], usize, &Dirent) -> Option<R>,
    ) -> FsResult<Option<R>> {
        if !dir.is_dir() {
            return Err(FsError::NotDir);
        }
        let blocks = (dir.size() as usize).div_ceil(self.bs);
        for i in 0..blocks {
            let b = self.bmap(dir, i, false)?;
            if b == 0 {
                continue;
            }
            let data = self.read_block(b)?;
            let mut off = 0;
            while let Some(d) = parse_dirent(&data, off, self.filetype) {
                if let Some(r) = f(i, &data, off, &d) {
                    return Ok(Some(r));
                }
                off += d.rec_len;
            }
        }
        Ok(None)
    }

    fn lookup_in(&mut self, dir_ino: Ino, name: &str) -> FsResult<Ino> {
        let mut dir = self.inode(dir_ino)?;
        let name = name.as_bytes();
        self.scan_dir(&mut dir, |_, data, off, d| {
            (d.ino != 0 && &data[off + 8..off + 8 + d.name_len] == name).then_some(d.ino)
        })?
        .ok_or(FsError::NotFound)
    }

    fn add_entry(&mut self, dir_ino: Ino, name: &str, ino: Ino, ftype: u8) -> FsResult<()> {
        if name.is_empty() || name.len() > NAME_MAX || name.contains('/') {
            return Err(FsError::NameTooLong);
        }
        let mut dir = self.inode(dir_ino)?;
        let need = dirent_size(name.len());
        // Find a record with enough slack.
        let found = self.scan_dir(&mut dir, |i, _, off, d| {
            let used = if d.ino == 0 { 0 } else { dirent_size(d.name_len) };
            (d.rec_len - used >= need).then_some((i, off, used, d.rec_len))
        })?;
        let (index, off, used, rec_len, mut data, b) = match found {
            Some((i, off, used, rec_len)) => {
                let b = self.bmap(&mut dir, i, false)?;
                (i, off, used, rec_len, self.read_block(b)?, b)
            }
            None => {
                let i = (dir.size() as usize).div_ceil(self.bs);
                let b = self.bmap(&mut dir, i, true)?;
                dir.set_size(((i + 1) * self.bs) as u64);
                (i, 0, 0, self.bs, vec![0u8; self.bs], b)
            }
        };
        let _ = index;
        let at = if used == 0 {
            off
        } else {
            put16(&mut data, off + 4, used as u16);
            off + used
        };
        put32(&mut data, at, ino);
        put16(&mut data, at + 4, (rec_len - used) as u16);
        if self.filetype {
            data[at + 6] = name.len() as u8;
            data[at + 7] = ftype;
        } else {
            put16(&mut data, at + 6, name.len() as u16);
        }
        data[at + 8..at + 8 + name.len()].copy_from_slice(name.as_bytes());
        self.write_block(b, &data)?;
        dir.set_flags(dir.flags() & !INDEX_FL);
        dir.touch(rtc::unix_time() as u32, false);
        self.set_inode(dir_ino, &dir)
    }

    fn remove_entry(&mut self, dir_ino: Ino, name: &str) -> FsResult<Ino> {
        let mut dir = self.inode(dir_ino)?;
        let name_b = name.as_bytes();
        let mut prev: Option<usize> = None;
        let mut last_block = usize::MAX;
        let found = self.scan_dir(&mut dir, |i, data, off, d| {
            if i != last_block {
                last_block = i;
                prev = None;
            }
            if d.ino != 0 && &data[off + 8..off + 8 + d.name_len] == name_b {
                return Some((i, off, prev, d.ino, d.rec_len));
            }
            prev = Some(off);
            None
        })?;
        let (i, off, prev, ino, rec_len) = found.ok_or(FsError::NotFound)?;
        let b = self.bmap(&mut dir, i, false)?;
        let mut data = self.read_block(b)?;
        match prev {
            Some(p) => {
                let plen = get16(&data, p + 4) as usize;
                put16(&mut data, p + 4, (plen + rec_len) as u16);
            }
            None => put32(&mut data, off, 0),
        }
        self.write_block(b, &data)?;
        dir.set_flags(dir.flags() & !INDEX_FL);
        dir.touch(rtc::unix_time() as u32, false);
        self.set_inode(dir_ino, &dir)?;
        Ok(ino)
    }

    fn dir_is_empty(&mut self, ino: Ino) -> FsResult<bool> {
        let mut dir = self.inode(ino)?;
        let other = self.scan_dir(&mut dir, |_, data, off, d| {
            let n = &data[off + 8..off + 8 + d.name_len];
            (d.ino != 0 && n != b"." && n != b"..").then_some(())
        })?;
        Ok(other.is_none())
    }

    /// Rewrites the `..` entry of directory `ino`.
    fn set_dotdot(&mut self, ino: Ino, parent: Ino) -> FsResult<()> {
        let mut dir = self.inode(ino)?;
        let found = self.scan_dir(&mut dir, |i, data, off, d| {
            (d.ino != 0 && &data[off + 8..off + 8 + d.name_len] == b"..").then_some((i, off))
        })?;
        if let Some((i, off)) = found {
            let b = self.bmap(&mut dir, i, false)?;
            let mut data = self.read_block(b)?;
            put32(&mut data, off, parent);
            self.write_block(b, &data)?;
        }
        Ok(())
    }

    fn new_inode(&self, mode: u16, uid: u32, gid: u32, links: u16) -> Inode {
        let mut inode = Inode(vec![0u8; self.inode_size]);
        inode.set_mode(mode);
        inode.set_owner(uid, gid);
        inode.set_links(links);
        inode.touch(rtc::unix_time() as u32, true);
        if self.inode_size > 128 {
            // i_extra_isize: the fields Linux expects past the 128-byte core.
            let want = get16(&self.sb, 0x15c).max(4);
            put16(&mut inode.0, 128, want.min(self.inode_size as u16 - 128));
        }
        inode
    }

    /// Drops one link; frees the inode and its blocks at zero.
    fn release(&mut self, ino: Ino, mut inode: Inode) -> FsResult<()> {
        let dir = inode.is_dir();
        let links = if dir { 0 } else { inode.links().saturating_sub(1) };
        inode.set_links(links);
        if links == 0 {
            self.free_blocks(&mut inode)?;
            // Must look like a time: small values mean "next orphan".
            inode.set_dtime((rtc::unix_time() as u32).max(get32(&self.sb, 0) + 1));
            self.set_inode(ino, &inode)?;
            self.free_bit(true, ino, dir)
        } else {
            self.set_inode(ino, &inode)
        }
    }
}

impl Ext2 {
    /// Mounts the ext2 file system on `dev`, if there is one.
    pub fn mount(dev: Arc<dyn BlockDevice>) -> Option<Arc<Self>> {
        let mut sb = vec![0u8; 1024];
        dev.read(2, &mut sb).ok()?;
        if get16(&sb, 56) != MAGIC {
            return None;
        }
        let rev = get32(&sb, 76);
        let incompat = if rev >= 1 { get32(&sb, 96) } else { 0 };
        if incompat & !SUPPORTED_INCOMPAT != 0 {
            log::warn!("ext2: unsupported incompatible features {incompat:#x}");
            return None;
        }
        let bs = 1024usize << get32(&sb, 24);
        let blocks = get32(&sb, 4);
        let blocks_per_group = get32(&sb, 32);
        let inodes_per_group = get32(&sb, 40);
        let inode_size = if rev >= 1 { get16(&sb, 88) as usize } else { 128 };
        if !(1024..=4096).contains(&bs)
            || blocks_per_group == 0
            || inodes_per_group == 0
            || inode_size < 128
        {
            return None;
        }
        let first_data_block = get32(&sb, 20);
        let groups = (blocks - first_data_block).div_ceil(blocks_per_group);
        let fs = Inner {
            dev,
            bs,
            sb,
            groups,
            inodes_per_group,
            blocks_per_group,
            inode_size,
            first_data_block,
            gdt_block: first_data_block + 1,
            filetype: incompat & INCOMPAT_FILETYPE != 0,
            cache: Cache { blocks: BTreeMap::new(), clock: 0 },
        };
        Some(Arc::new(Self { inner: Mutex::new(fs) }))
    }

    pub fn block_size(&self) -> usize {
        self.inner.lock().bs
    }
}

impl FileSystem for Ext2 {
    fn root(&self) -> Ino {
        ROOT_INO
    }

    fn lookup(&self, dir: Ino, name: &str) -> FsResult<Ino> {
        self.inner.lock().lookup_in(dir, name)
    }

    fn metadata(&self, ino: Ino) -> FsResult<Metadata> {
        let i = self.inner.lock().inode(ino)?;
        Ok(Metadata {
            mode: i.mode(),
            nlink: i.links(),
            uid: i.uid(),
            gid: i.gid(),
            size: i.size(),
            mtime: i.mtime(),
        })
    }

    fn read(&self, ino: Ino, offset: u64, buf: &mut [u8]) -> FsResult<usize> {
        self.inner.lock().read_data(ino, offset, buf)
    }

    fn write(&self, ino: Ino, offset: u64, buf: &[u8]) -> FsResult<usize> {
        let mut fs = self.inner.lock();
        if fs.inode(ino)?.is_dir() {
            return Err(FsError::IsDir);
        }
        fs.write_data(ino, offset, buf)
    }

    fn truncate(&self, ino: Ino) -> FsResult<()> {
        let mut fs = self.inner.lock();
        let mut inode = fs.inode(ino)?;
        if inode.is_dir() {
            return Err(FsError::IsDir);
        }
        fs.free_blocks(&mut inode)?;
        inode.touch(rtc::unix_time() as u32, false);
        fs.set_inode(ino, &inode)
    }

    fn list(&self, dir: Ino) -> FsResult<Vec<String>> {
        let mut fs = self.inner.lock();
        let mut d = fs.inode(dir)?;
        let mut names = Vec::new();
        fs.scan_dir(&mut d, |_, data, off, e| {
            if e.ino != 0 && e.name_len > 0 {
                names.push(
                    String::from_utf8_lossy(&data[off + 8..off + 8 + e.name_len]).into_owned(),
                );
            }
            None::<()>
        })?;
        Ok(names)
    }

    fn create(&self, dir: Ino, name: &str, uid: u32, gid: u32) -> FsResult<Ino> {
        let mut fs = self.inner.lock();
        if !fs.inode(dir)?.is_dir() {
            return Err(FsError::NotDir);
        }
        if fs.lookup_in(dir, name).is_ok() {
            return Err(FsError::Exists);
        }
        let ino = fs.alloc_bit(true, false)?;
        let inode = fs.new_inode(S_IFREG | 0o644, uid, gid, 1);
        fs.set_inode(ino, &inode)?;
        if let Err(e) = fs.add_entry(dir, name, ino, FT_REG) {
            fs.free_bit(true, ino, false)?;
            return Err(e);
        }
        Ok(ino)
    }

    fn mkdir(&self, dir: Ino, name: &str, uid: u32, gid: u32) -> FsResult<Ino> {
        let mut fs = self.inner.lock();
        let mut parent = fs.inode(dir)?;
        if !parent.is_dir() {
            return Err(FsError::NotDir);
        }
        if fs.lookup_in(dir, name).is_ok() {
            return Err(FsError::Exists);
        }
        let ino = fs.alloc_bit(true, true)?;
        let mut inode = fs.new_inode(S_IFDIR | 0o755, uid, gid, 2);
        let b = match fs.bmap(&mut inode, 0, true) {
            Ok(b) => b,
            Err(e) => {
                fs.free_bit(true, ino, true)?;
                return Err(e);
            }
        };
        let bs = fs.bs;
        let mut data = vec![0u8; bs];
        let ft = fs.filetype;
        let mut put = |at: usize, ino: Ino, rec: usize, name: &[u8]| {
            put32(&mut data, at, ino);
            put16(&mut data, at + 4, rec as u16);
            if ft {
                data[at + 6] = name.len() as u8;
                data[at + 7] = FT_DIR;
            } else {
                put16(&mut data, at + 6, name.len() as u16);
            }
            data[at + 8..at + 8 + name.len()].copy_from_slice(name);
        };
        put(0, ino, 12, b".");
        put(12, dir, bs - 12, b"..");
        fs.write_block(b, &data)?;
        inode.set_size(bs as u64);
        fs.set_inode(ino, &inode)?;
        if let Err(e) = fs.add_entry(dir, name, ino, FT_DIR) {
            fs.release(ino, inode)?;
            return Err(e);
        }
        parent = fs.inode(dir)?;
        parent.set_links(parent.links() + 1);
        fs.set_inode(dir, &parent)?;
        Ok(ino)
    }

    fn unlink(&self, dir: Ino, name: &str) -> FsResult<()> {
        let mut fs = self.inner.lock();
        let ino = fs.lookup_in(dir, name)?;
        let inode = fs.inode(ino)?;
        if inode.is_dir() {
            return Err(FsError::IsDir);
        }
        fs.remove_entry(dir, name)?;
        fs.release(ino, inode)
    }

    fn rmdir(&self, dir: Ino, name: &str) -> FsResult<()> {
        if name == "." || name == ".." {
            return Err(FsError::Invalid);
        }
        let mut fs = self.inner.lock();
        let ino = fs.lookup_in(dir, name)?;
        let inode = fs.inode(ino)?;
        if !inode.is_dir() {
            return Err(FsError::NotDir);
        }
        if !fs.dir_is_empty(ino)? {
            return Err(FsError::NotEmpty);
        }
        fs.remove_entry(dir, name)?;
        fs.release(ino, inode)?;
        let mut parent = fs.inode(dir)?;
        parent.set_links(parent.links().saturating_sub(1));
        fs.set_inode(dir, &parent)
    }

    fn rename(&self, from_dir: Ino, from: &str, to_dir: Ino, to: &str) -> FsResult<()> {
        let mut fs = self.inner.lock();
        let ino = fs.lookup_in(from_dir, from)?;
        if !fs.inode(to_dir)?.is_dir() {
            return Err(FsError::NotDir);
        }
        let is_dir = fs.inode(ino)?.is_dir();
        match fs.lookup_in(to_dir, to) {
            Ok(existing) if existing == ino => return Ok(()),
            Ok(existing) => {
                let target = fs.inode(existing)?;
                if target.is_dir() {
                    return Err(FsError::IsDir);
                }
                fs.remove_entry(to_dir, to)?;
                fs.release(existing, target)?;
            }
            Err(FsError::NotFound) => {}
            Err(e) => return Err(e),
        }
        fs.add_entry(to_dir, to, ino, if is_dir { FT_DIR } else { FT_REG })?;
        if let Err(e) = fs.remove_entry(from_dir, from) {
            fs.remove_entry(to_dir, to)?;
            return Err(e);
        }
        if is_dir && from_dir != to_dir {
            fs.set_dotdot(ino, to_dir)?;
            let mut old = fs.inode(from_dir)?;
            old.set_links(old.links().saturating_sub(1));
            fs.set_inode(from_dir, &old)?;
            let mut new = fs.inode(to_dir)?;
            new.set_links(new.links() + 1);
            fs.set_inode(to_dir, &new)?;
        }
        Ok(())
    }

    fn set_mode(&self, ino: Ino, mode: u16) -> FsResult<()> {
        let mut fs = self.inner.lock();
        let mut i = fs.inode(ino)?;
        i.set_mode((i.mode() & S_IFMT) | (mode & 0o7777));
        fs.set_inode(ino, &i)
    }

    fn set_owner(&self, ino: Ino, uid: u32, gid: u32) -> FsResult<()> {
        let mut fs = self.inner.lock();
        let mut i = fs.inode(ino)?;
        i.set_owner(uid, gid);
        fs.set_inode(ino, &i)
    }

    fn usage(&self) -> (u64, u64) {
        let fs = self.inner.lock();
        let bs = fs.bs as u64;
        (get32(&fs.sb, 4) as u64 * bs, get32(&fs.sb, 12) as u64 * bs)
    }
}
