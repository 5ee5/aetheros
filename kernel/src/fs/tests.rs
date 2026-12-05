//! ext2 + VFS tests against the mounted root (skipped without one). They
//! work under /ktest and must leave the free-space count as they found it;
//! `cargo xtask test` also runs e2fsck on the image afterwards.

use alloc::vec::Vec;

use super::vfs::{self, Ctx, O_APPEND, O_CREAT, O_RDWR, O_TRUNC, O_WRONLY};
use super::{FsError, Metadata};

const DIR: &str = "/ktest";

fn pattern(len: usize, seed: u8) -> Vec<u8> {
    (0..len).map(|i| (i as u8).wrapping_mul(31).wrapping_add(seed) ^ (i >> 9) as u8).collect()
}

fn with_root(f: impl FnOnce(&Ctx)) {
    if vfs::root().is_none() {
        crate::kprintln!("ktest:   (no root file system, skipped)");
        return;
    }
    let ctx = Ctx::kernel();
    let before = vfs::usage();
    let _ = vfs::mkdir(&ctx, DIR);
    f(&ctx);
    crate::check!(remove_tree(&ctx, DIR).is_ok());
    crate::check_eq!(vfs::usage(), before);
}

fn remove_tree(ctx: &Ctx, path: &str) -> super::FsResult<()> {
    for name in vfs::listdir(ctx, path, false) {
        let p = alloc::format!("{path}/{name}");
        if vfs::unlink(ctx, &p).is_err() {
            remove_tree(ctx, &p)?;
        }
    }
    vfs::rmdir(ctx, path)
}

fn write_file(ctx: &Ctx, path: &str, data: &[u8], flags: u32) -> usize {
    let f = vfs::open(ctx, path, flags).expect("open for writing");
    let mut done = 0;
    for chunk in data.chunks(1000) {
        done += f.write(chunk).unwrap();
    }
    done
}

fn read_file(ctx: &Ctx, path: &str) -> Vec<u8> {
    vfs::read_all(&vfs::open_read(ctx, path).unwrap(), 16 << 20).unwrap()
}

fn files_of_every_size() {
    with_root(|ctx| {
        // Direct, single-indirect and double-indirect blocks at 1 KiB.
        for (i, len) in
            [0usize, 1, 1023, 1024, 12 * 1024 + 1, 300 * 1024, 1100 * 1024].iter().enumerate()
        {
            let path = alloc::format!("{DIR}/f{i}");
            let data = pattern(*len, i as u8);
            crate::check_eq!(write_file(ctx, &path, &data, O_WRONLY | O_CREAT), *len);
            let back = read_file(ctx, &path);
            crate::check!(back == data);
            crate::check_eq!(vfs::stat(ctx, &path).map(|m| m.size), Ok(*len as u64));
        }
    });
}
crate::ktest!("ext2", files_of_every_size);

fn truncate_append_and_overwrite() {
    with_root(|ctx| {
        let p = "/ktest/t";
        write_file(ctx, p, &pattern(5000, 1), O_WRONLY | O_CREAT);
        write_file(ctx, p, b"abc", O_WRONLY | O_TRUNC);
        crate::check!(read_file(ctx, p) == b"abc");
        write_file(ctx, p, b"def", O_WRONLY | O_APPEND);
        crate::check!(read_file(ctx, p) == b"abcdef");
        // Overwrite in the middle through an O_RDWR descriptor.
        let f = vfs::open(ctx, p, O_RDWR).unwrap();
        let mut two = [0u8; 2];
        crate::check_eq!(f.read(&mut two), Ok(2));
        crate::check_eq!(f.write(b"XY"), Ok(2));
        crate::check!(read_file(ctx, p) == b"abXYef");
        crate::check_eq!(vfs::open(ctx, "/ktest", 0).err(), Some(vfs::OpenError::IsDir));
        crate::check_eq!(vfs::open(ctx, "/ktest/missing", 0).err(), Some(vfs::OpenError::NotFound));
    });
}
crate::ktest!("ext2", truncate_append_and_overwrite);

fn directories_and_renames() {
    with_root(|ctx| {
        crate::check!(vfs::mkdir(ctx, "/ktest/a").is_ok());
        crate::check!(vfs::mkdir(ctx, "/ktest/a").is_err());
        crate::check!(vfs::mkdir(ctx, "/ktest/a/b").is_ok());
        let nlink = |p: &str| vfs::stat(ctx, p).map(|m: Metadata| m.nlink).unwrap_or(0);
        crate::check_eq!(nlink("/ktest/a"), 3);
        crate::check!(vfs::creat(ctx, "/ktest/a/b/file").is_ok());
        crate::check!(vfs::rmdir(ctx, "/ktest/a/b").is_err()); // not empty
        crate::check!(vfs::unlink(ctx, "/ktest/a/b").is_err()); // a directory
        // Move a directory to another parent: link counts and `..` follow.
        crate::check!(vfs::rename(ctx, "/ktest/a/b", "/ktest/b2").is_ok());
        crate::check!(vfs::rename(ctx, "/ktest/b2", "/ktest/b2/inside").is_err());
        crate::check_eq!(nlink("/ktest/a"), 2);
        crate::check!(vfs::stat(ctx, "/ktest/b2/../a").is_ok());
        crate::check!(vfs::stat(ctx, "/ktest/b2/file").is_ok());
        // Rename over an existing file replaces it.
        write_file(ctx, "/ktest/x", b"x", O_WRONLY | O_CREAT);
        write_file(ctx, "/ktest/y", b"yy", O_WRONLY | O_CREAT);
        crate::check!(vfs::rename(ctx, "/ktest/x", "/ktest/y").is_ok());
        crate::check!(read_file(ctx, "/ktest/y") == b"x");
        crate::check!(vfs::stat(ctx, "/ktest/x").is_err());
        let mut names = vfs::listdir(ctx, DIR, false);
        names.sort();
        crate::check_eq!(names, ["a", "b2", "y"]);
        crate::check!(vfs::listdir(ctx, DIR, true).iter().any(|n| n == ".."));
    });
}
crate::ktest!("ext2", directories_and_renames);

fn many_entries_grow_a_directory() {
    with_root(|ctx| {
        // Enough names to need several directory blocks, then remove every
        // other one and refill the holes.
        for i in 0..120 {
            crate::check!(
                vfs::creat(ctx, &alloc::format!("/ktest/entry-with-a-long-name-{i:03}")).is_ok()
            );
        }
        for i in (0..120).step_by(2) {
            crate::check!(
                vfs::unlink(ctx, &alloc::format!("/ktest/entry-with-a-long-name-{i:03}")).is_ok()
            );
        }
        for i in 0..30 {
            crate::check!(vfs::creat(ctx, &alloc::format!("/ktest/n{i}")).is_ok());
        }
        crate::check_eq!(vfs::listdir(ctx, DIR, false).len(), 90);
        crate::check!(vfs::stat(ctx, "/ktest/entry-with-a-long-name-119").is_ok());
        crate::check!(vfs::stat(ctx, "/ktest/entry-with-a-long-name-118").is_err());
    });
}
crate::ktest!("ext2", many_entries_grow_a_directory);

fn permissions_for_unprivileged_users() {
    use crate::proc::cred::Cred;
    with_root(|root| {
        crate::check!(vfs::mkdir(root, "/ktest/private").is_ok());
        crate::check!(vfs::chmod(root, "/ktest/private", 0o700).is_ok());
        write_file(root, "/ktest/ro", b"secret", O_WRONLY | O_CREAT);
        crate::check!(vfs::chmod(root, "/ktest/ro", 0o600).is_ok());
        let user = Ctx { cred: Cred::new(1000, 1000), cwd: "/ktest".into() };
        crate::check_eq!(vfs::open(&user, "ro", 0).err(), Some(vfs::OpenError::Access));
        crate::check!(vfs::creat(&user, "private/x").is_err());
        crate::check!(vfs::creat(&user, "mine").is_err()); // /ktest is 0755 root
        crate::check!(vfs::chdir_target(&user, "private").is_err());
        crate::check_eq!(vfs::stat(&user, "private/x").err(), Some(FsError::NotFound));
    });
}
crate::ktest!("ext2", permissions_for_unprivileged_users);
