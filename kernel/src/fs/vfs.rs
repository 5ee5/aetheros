//! Path-based file operations on the root file system, with the
//! reference's semantics: paths are normalized lexically against the
//! caller's working directory, every directory on the way needs search
//! (x) permission, and changing a directory needs w+x on it. Operations
//! are serialized by one lock so a permission check and the change it
//! guards cannot be separated.

use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;

use super::{FileSystem, FsError, FsResult, Ino, Metadata};
use crate::proc::cred::{self, Cred};
use crate::sync::Mutex;

static ROOT: spin::Once<Arc<dyn FileSystem>> = spin::Once::new();
static LOCK: Mutex<()> = Mutex::new(());

pub fn mount_root(fs: Arc<dyn FileSystem>) {
    ROOT.call_once(|| fs);
}

pub fn root() -> Option<&'static Arc<dyn FileSystem>> {
    ROOT.get()
}

/// open(2) flags understood by the reference.
pub const O_ACCMODE: u32 = 3;
pub const O_WRONLY: u32 = 1;
pub const O_RDWR: u32 = 2;
pub const O_CREAT: u32 = 0x40;
pub const O_TRUNC: u32 = 0x200;
pub const O_APPEND: u32 = 0x400;

/// Who is asking: credentials and working directory.
#[derive(Clone)]
pub struct Ctx {
    pub cred: Cred,
    pub cwd: String,
}

impl Ctx {
    pub fn kernel() -> Self {
        Self { cred: Cred::ROOT, cwd: String::from("/") }
    }

    /// The calling process, or the kernel.
    pub fn current() -> Self {
        match crate::proc::current() {
            Some(p) => Self { cred: *p.cred.lock(), cwd: p.cwd.lock().clone() },
            None => Self::kernel(),
        }
    }
}

/// Lexically normalizes `path` against `cwd` (`.` dropped, `..` pops).
pub fn normalize(cwd: &str, path: &str) -> String {
    let mut parts: Vec<&str> = Vec::new();
    let full = if path.starts_with('/') { [path, ""] } else { [cwd, path] };
    for comp in full.iter().flat_map(|s| s.split('/')) {
        match comp {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            c => parts.push(c),
        }
    }
    let mut out = String::new();
    for p in &parts {
        out.push('/');
        out.push_str(p);
    }
    if out.is_empty() {
        out.push('/');
    }
    out
}

/// Splits a normalized path into (parent, name); `None` for `/`.
fn split(abs: &str) -> Option<(&str, &str)> {
    let i = abs.rfind('/')?;
    let name = &abs[i + 1..];
    if name.is_empty() {
        return None;
    }
    Some((if i == 0 { "/" } else { &abs[..i] }, name))
}

fn fs() -> FsResult<&'static Arc<dyn FileSystem>> {
    root().ok_or(FsError::NotFound)
}

fn lookup(abs: &str) -> FsResult<Ino> {
    let fs = fs()?;
    let mut ino = fs.root();
    for comp in abs.split('/').filter(|c| !c.is_empty()) {
        ino = fs.lookup(ino, comp)?;
    }
    Ok(ino)
}

fn permits(ctx: &Ctx, ino: Ino, access: u8) -> bool {
    fs().and_then(|fs| fs.metadata(ino))
        .is_ok_and(|m| ctx.cred.permits(m.uid, m.gid, m.mode, access))
}

/// Search permission on `/` and every directory above the last component.
fn may_traverse(ctx: &Ctx, abs: &str) -> bool {
    if ctx.cred.is_root() {
        return true;
    }
    let mut prefix = String::new();
    if !lookup("/").is_ok_and(|i| permits(ctx, i, cred::X)) {
        return false;
    }
    let comps: Vec<&str> = abs.split('/').filter(|c| !c.is_empty()).collect();
    for c in comps.iter().take(comps.len().saturating_sub(1)) {
        prefix.push('/');
        prefix.push_str(c);
        if !lookup(&prefix).is_ok_and(|i| permits(ctx, i, cred::X)) {
            return false;
        }
    }
    true
}

/// May `ctx` add or remove the entry `abs` in its parent directory?
fn may_mutate_at(ctx: &Ctx, abs: &str) -> bool {
    if ctx.cred.is_root() {
        return true;
    }
    let Some((parent, _)) = split(abs) else { return false };
    may_traverse(ctx, abs) && lookup(parent).is_ok_and(|d| permits(ctx, d, cred::W | cred::X))
}

/// Parent directory inode and final name of `abs`.
fn parent_of(abs: &str) -> FsResult<(Ino, &str)> {
    let (parent, name) = split(abs).ok_or(FsError::Invalid)?;
    Ok((lookup(parent)?, name))
}

// ----------------------------------------------------------- open files

pub struct OpenFile {
    pub ino: Ino,
    pub readable: bool,
    pub writable: bool,
    offset: Mutex<u64>,
}

impl OpenFile {
    pub fn read(&self, buf: &mut [u8]) -> FsResult<usize> {
        if !self.readable {
            return Err(FsError::Invalid);
        }
        let mut off = self.offset.lock();
        let n = fs()?.read(self.ino, *off, buf)?;
        *off += n as u64;
        Ok(n)
    }

    pub fn write(&self, buf: &[u8]) -> FsResult<usize> {
        if !self.writable {
            return Err(FsError::Invalid);
        }
        let mut off = self.offset.lock();
        let n = fs()?.write(self.ino, *off, buf)?;
        *off += n as u64;
        Ok(n)
    }

    pub fn metadata(&self) -> FsResult<Metadata> {
        fs()?.metadata(self.ino)
    }
}

/// Opening failed; values are the reference's return codes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OpenError {
    NotFound,
    Access,
    IsDir,
}

/// open(2) as the reference VFS does it.
pub fn open(ctx: &Ctx, path: &str, flags: u32) -> Result<Arc<OpenFile>, OpenError> {
    let _g = LOCK.lock();
    let fs = fs().map_err(|_| OpenError::NotFound)?;
    let acc = flags & O_ACCMODE;
    let writable = acc == O_WRONLY || acc == O_RDWR;
    let readable = acc != O_WRONLY;
    let abs = normalize(&ctx.cwd, path);
    if !may_traverse(ctx, &abs) {
        return Err(OpenError::Access);
    }
    let ino = match lookup(&abs) {
        Ok(ino) => {
            let m = fs.metadata(ino).map_err(|_| OpenError::NotFound)?;
            if m.is_dir() {
                return Err(OpenError::IsDir);
            }
            let mut need = 0;
            if readable {
                need |= cred::R;
            }
            if writable || flags & O_TRUNC != 0 {
                need |= cred::W;
            }
            if !ctx.cred.permits(m.uid, m.gid, m.mode, need) {
                return Err(OpenError::Access);
            }
            if flags & O_TRUNC != 0 {
                fs.truncate(ino).map_err(|_| OpenError::Access)?;
            }
            ino
        }
        Err(_) if flags & O_CREAT != 0 => {
            if !may_mutate_at(ctx, &abs) {
                return Err(OpenError::Access);
            }
            let (dir, name) = parent_of(&abs).map_err(|_| OpenError::NotFound)?;
            fs.create(dir, name, ctx.cred.euid, ctx.cred.egid).map_err(|_| OpenError::NotFound)?
        }
        Err(_) => return Err(OpenError::NotFound),
    };
    let offset =
        if flags & O_APPEND != 0 { fs.metadata(ino).map(|m| m.size).unwrap_or(0) } else { 0 };
    Ok(Arc::new(OpenFile { ino, readable, writable, offset: Mutex::new(offset) }))
}

/// Opens an existing file for reading (spawn, the kernel loading init).
pub fn open_read(ctx: &Ctx, path: &str) -> FsResult<Arc<OpenFile>> {
    let _g = LOCK.lock();
    let abs = normalize(&ctx.cwd, path);
    if !may_traverse(ctx, &abs) {
        return Err(FsError::NotFound);
    }
    let ino = lookup(&abs)?;
    Ok(Arc::new(OpenFile { ino, readable: true, writable: false, offset: Mutex::new(0) }))
}

/// Reads a whole file into memory.
pub fn read_all(file: &OpenFile, limit: u64) -> FsResult<Vec<u8>> {
    let size = file.metadata()?.size;
    if size > limit {
        return Err(FsError::TooBig);
    }
    let mut buf = alloc::vec![0u8; size as usize];
    let n = fs()?.read(file.ino, 0, &mut buf)?;
    if n != buf.len() {
        return Err(FsError::Io);
    }
    Ok(buf)
}

// ---------------------------------------------- path operations (0 / -1)

pub fn stat(ctx: &Ctx, path: &str) -> FsResult<Metadata> {
    let _g = LOCK.lock();
    let abs = normalize(&ctx.cwd, path);
    if !may_traverse(ctx, &abs) {
        return Err(FsError::NotFound);
    }
    fs()?.metadata(lookup(&abs)?)
}

/// Metadata without the traversal check (the reference's `vfs_file_stat`,
/// used for open/chmod permission decisions).
pub fn stat_unchecked(ctx: &Ctx, path: &str) -> FsResult<Metadata> {
    let _g = LOCK.lock();
    fs()?.metadata(lookup(&normalize(&ctx.cwd, path))?)
}

fn mutate(
    ctx: &Ctx,
    path: &str,
    f: impl FnOnce(&dyn FileSystem, Ino, &str) -> FsResult<()>,
) -> FsResult<()> {
    let _g = LOCK.lock();
    let abs = normalize(&ctx.cwd, path);
    if !may_mutate_at(ctx, &abs) {
        return Err(FsError::Invalid);
    }
    let (dir, name) = parent_of(&abs)?;
    f(fs()?.as_ref(), dir, name)
}

pub fn creat(ctx: &Ctx, path: &str) -> FsResult<()> {
    let (uid, gid) = (ctx.cred.euid, ctx.cred.egid);
    mutate(ctx, path, |fs, dir, name| fs.create(dir, name, uid, gid).map(|_| ()))
}

pub fn mkdir(ctx: &Ctx, path: &str) -> FsResult<()> {
    let (uid, gid) = (ctx.cred.euid, ctx.cred.egid);
    mutate(ctx, path, |fs, dir, name| fs.mkdir(dir, name, uid, gid).map(|_| ()))
}

pub fn unlink(ctx: &Ctx, path: &str) -> FsResult<()> {
    mutate(ctx, path, |fs, dir, name| fs.unlink(dir, name))
}

pub fn rmdir(ctx: &Ctx, path: &str) -> FsResult<()> {
    mutate(ctx, path, |fs, dir, name| fs.rmdir(dir, name))
}

pub fn rename(ctx: &Ctx, from: &str, to: &str) -> FsResult<()> {
    let _g = LOCK.lock();
    let (a, b) = (normalize(&ctx.cwd, from), normalize(&ctx.cwd, to));
    if !may_mutate_at(ctx, &a) || !may_mutate_at(ctx, &b) {
        return Err(FsError::Invalid);
    }
    // A directory cannot move below itself.
    let inside =
        b.starts_with(&a) && matches!(b.as_bytes().get(a.len()), None | Some(b'/')) && a != b;
    if inside && lookup(&a).and_then(|i| fs()?.metadata(i)).is_ok_and(|m| m.is_dir()) {
        return Err(FsError::Invalid);
    }
    let (from_dir, from_name) = parent_of(&a)?;
    let (to_dir, to_name) = parent_of(&b)?;
    fs()?.rename(from_dir, from_name, to_dir, to_name)
}

/// Normalized absolute path of a directory `ctx` may enter.
pub fn chdir_target(ctx: &Ctx, path: &str) -> FsResult<String> {
    let _g = LOCK.lock();
    let abs = normalize(&ctx.cwd, path);
    let ino = lookup(&abs)?;
    if !fs()?.metadata(ino)?.is_dir() {
        return Err(FsError::NotDir);
    }
    if !may_traverse(ctx, &abs) || !permits(ctx, ino, cred::X) {
        return Err(FsError::Invalid);
    }
    Ok(abs)
}

pub fn chmod(ctx: &Ctx, path: &str, mode: u16) -> FsResult<()> {
    let _g = LOCK.lock();
    let fs = fs()?;
    fs.set_mode(lookup(&normalize(&ctx.cwd, path))?, mode)
}

pub fn chown(ctx: &Ctx, path: &str, uid: u32, gid: u32) -> FsResult<()> {
    let _g = LOCK.lock();
    let fs = fs()?;
    fs.set_owner(lookup(&normalize(&ctx.cwd, path))?, uid, gid)
}

/// "name\n" per entry; `.`/`..` only with `all`. Empty on any error.
pub fn listdir(ctx: &Ctx, path: &str, all: bool) -> Vec<String> {
    let _g = LOCK.lock();
    let abs = normalize(&ctx.cwd, path);
    if !may_traverse(ctx, &abs) {
        return Vec::new();
    }
    let Ok(ino) = lookup(&abs) else { return Vec::new() };
    if !permits(ctx, ino, cred::R) {
        return Vec::new();
    }
    let names = fs().and_then(|fs| fs.list(ino)).unwrap_or_default();
    names.into_iter().filter(|n| all || (n != "." && n != "..")).collect()
}

pub fn usage() -> (u64, u64) {
    root().map_or((0, 0), |fs| fs.usage())
}

// ------------------------------------------------------------------ tests

fn normalize_like_reference() {
    crate::check_eq!(normalize("/", "a/b"), "/a/b");
    crate::check_eq!(normalize("/x/y", "../z"), "/x/z");
    crate::check_eq!(normalize("/x", "/../.."), "/");
    crate::check_eq!(normalize("/x", "./a//b/./"), "/x/a/b");
    crate::check_eq!(normalize("/", ""), "/");
    crate::check_eq!(split("/a/b"), Some(("/a", "b")));
    crate::check_eq!(split("/a"), Some(("/", "a")));
    crate::check_eq!(split("/"), None);
}
crate::ktest!("vfs", normalize_like_reference);
