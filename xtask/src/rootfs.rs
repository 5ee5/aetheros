//! The ext2 root file system: the reference layout (make-disk.sh) built
//! with e2fsprogs from a staging directory, everything owned by root.

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result, bail};

use crate::build::{out_dir, root};
use crate::userland::{self, BIN_NAMES, Userland};

const SIZE_MIB: u64 = 16;
pub const ROOT_PASSWORD: &str = "root";

fn run(cmd: &mut Command) -> Result<String> {
    let out = cmd.output().with_context(|| format!("running {cmd:?}"))?;
    if !out.status.success() {
        bail!(
            "{cmd:?} failed:\n{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// The reference's host `mkpasswd`, built against the target's crypt code.
fn mkpasswd(password: &str) -> Result<String> {
    let r = userland::reference_dir()?;
    let exe = root().join("target/user/mkpasswd");
    let libc = r.join("user/libc");
    run(Command::new("gcc")
        .args(["-std=c11", "-O2", "-iquote"])
        .arg(libc.join("include"))
        .arg(r.join("tools/mkpasswd.c"))
        .arg(libc.join("src/crypt.c"))
        .arg(libc.join("src/sha256.c"))
        .arg("-o")
        .arg(&exe))?;
    Ok(run(Command::new(&exe).arg(password))?.trim().to_string())
}

fn put(path: &Path, data: &[u8], mode: u32) -> Result<()> {
    fs::write(path, data)?;
    fs::set_permissions(path, fs::Permissions::from_mode(mode))?;
    Ok(())
}

fn mkdir(path: &Path, mode: u32) -> Result<()> {
    fs::create_dir_all(path)?;
    fs::set_permissions(path, fs::Permissions::from_mode(mode))?;
    Ok(())
}

/// Builds `target/xtask/rootfs.img` and returns its path.
pub fn build(user: &Userland) -> Result<PathBuf> {
    let stage = out_dir()?.join("rootfs");
    let _ = fs::remove_dir_all(&stage);
    mkdir(&stage, 0o755)?;
    put(&stage.join("hello.txt"), b"Hello from ext2!", 0o644)?;
    mkdir(&stage.join("bin"), 0o755)?;
    let programs = ["hello", "shell"].iter().chain(BIN_NAMES);
    for name in programs {
        let data = fs::read(user.dir.join(format!("{name}.elf")))?;
        put(&stage.join("bin").join(name), &data, 0o755)?;
    }
    mkdir(&stage.join("etc"), 0o755)?;
    put(&stage.join("etc/passwd"), b"root:x:0:0:/root\n", 0o644)?;
    put(
        &stage.join("etc/shadow"),
        format!("root:{}\n", mkpasswd(ROOT_PASSWORD)?).as_bytes(),
        0o600,
    )?;
    put(
        &stage.join("etc/sudoers"),
        b"# One account name per line may run commands as root via sudo.\n# root does not need to be listed.\n",
        0o600,
    )?;
    mkdir(&stage.join("root"), 0o755)?;
    mkdir(&stage.join("home"), 0o755)?;

    let img = out_dir()?.join("rootfs.img");
    let _ = fs::remove_file(&img);
    run(Command::new("mke2fs")
        .args([
            "-q",
            "-F",
            "-t",
            "ext2",
            "-b",
            "1024",
            "-L",
            "aetheros",
            "-E",
            "root_owner=0:0",
            "-d",
        ])
        .arg(&stage)
        .arg(&img)
        .arg(format!("{SIZE_MIB}M")))?;

    // Everything belongs to root; sudo and passwd are setuid root.
    let mut cmds = String::new();
    for entry in walk(&stage)? {
        let rel = entry.strip_prefix(&stage)?.to_string_lossy().into_owned();
        cmds += &format!("sif /{rel} uid 0\nsif /{rel} gid 0\n");
    }
    for p in ["bin/sudo", "bin/passwd"] {
        cmds += &format!("sif /{p} mode 0104755\n");
    }
    let script = out_dir()?.join("rootfs.debugfs");
    fs::write(&script, cmds)?;
    run(Command::new("debugfs").arg("-w").arg("-f").arg(&script).arg(&img))?;
    fsck(&img)?;
    Ok(img)
}

fn walk(dir: &Path) -> Result<Vec<PathBuf>> {
    let mut out = Vec::new();
    for e in fs::read_dir(dir)? {
        let p = e?.path();
        if p.is_dir() {
            out.extend(walk(&p)?);
        }
        out.push(p);
    }
    Ok(out)
}

/// `e2fsck -fn` on an ext2 image file; an error describes the damage.
pub fn fsck(img: &Path) -> Result<()> {
    let out =
        Command::new("e2fsck").args(["-f", "-n"]).arg(img).output().context("running e2fsck")?;
    if !out.status.success() {
        bail!(
            "e2fsck found problems:\n{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    }
    Ok(())
}

/// Copies the root partition out of a disk image and checks it.
pub fn fsck_partition(disk: &Path, offset: u64, len: u64) -> Result<()> {
    use std::io::{Read, Seek, SeekFrom};
    let mut f = fs::File::open(disk)?;
    f.seek(SeekFrom::Start(offset))?;
    let mut data = vec![0u8; len as usize];
    f.read_exact(&mut data)?;
    let tmp = disk.with_extension("root");
    fs::write(&tmp, data)?;
    let r = fsck(&tmp);
    let _ = fs::remove_file(&tmp);
    r
}
