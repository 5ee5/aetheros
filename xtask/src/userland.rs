//! Builds the reference C userland (tinylibc, hello, shell, /bin/*) from
//! `./reference/user` with the reference Makefile's flags, unmodified.

use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result, bail, ensure};

use crate::build::root;

/// Programs installed in /bin (reference Makefile `USER_BIN_NAMES`).
pub const BIN_NAMES: &[&str] = &[
    "ls", "cat", "wc", "uname", "pwd", "mkdir", "rm", "rmdir", "cp", "mv", "wget", "grep", "touch",
    "head", "tail", "sort", "find", "login", "whoami", "id", "passwd", "useradd", "userdel",
    "sudo", "poweroff", "reboot", "sleep", "kill", "ps", "chmod", "chown", "stat", "free", "df",
];

const LIBC_SRCS: &[&str] = &["syscall", "stdio", "string", "stdlib", "sha256", "crypt", "pwdb"];

const CFLAGS: &[&str] = &[
    "-std=c11",
    "-ffreestanding",
    "-fno-builtin",
    "-fno-stack-protector",
    "-fno-stack-check",
    "-m64",
    "-mno-red-zone",
    "-mgeneral-regs-only",
    "-O2",
    "-Wall",
    "-Wextra",
    "-Werror",
    "-Wno-unused-parameter",
    // Distribution compilers may default to PIE/CET; the reference assumed
    // a plain static ET_EXEC at 0x400000.
    "-fno-pie",
    "-fcf-protection=none",
];

pub struct Userland {
    pub dir: PathBuf,
}

pub fn reference_dir() -> Result<PathBuf> {
    let r = root().join("reference");
    ensure!(
        r.join("user/libc/src/crt0.asm").exists(),
        "reference userland missing: git clone https://github.com/5ee5/AetherOS reference"
    );
    Ok(r)
}

fn run(cmd: &mut Command) -> Result<()> {
    let status = cmd.status().with_context(|| format!("running {cmd:?}"))?;
    if !status.success() {
        bail!("command failed: {cmd:?}");
    }
    Ok(())
}

fn newer(out: &Path, inputs: &[&Path]) -> bool {
    let Ok(out_m) = out.metadata().and_then(|m| m.modified()) else { return false };
    inputs.iter().all(|i| i.metadata().and_then(|m| m.modified()).is_ok_and(|m| m <= out_m))
}

fn cc(src: &Path, obj: &Path, include: &Path) -> Result<()> {
    if newer(obj, &[src]) {
        return Ok(());
    }
    run(Command::new("gcc")
        .args(CFLAGS)
        .arg("-I")
        .arg(include)
        .arg("-c")
        .arg(src)
        .arg("-o")
        .arg(obj))
}

fn link(out: &Path, crt0: &Path, obj: &Path, libc: &Path) -> Result<()> {
    if newer(out, &[crt0, obj, libc]) {
        return Ok(());
    }
    run(Command::new("ld")
        .args(["-m", "elf_x86_64", "-Ttext=0x400000", "-e", "_start", "--build-id=none"])
        .arg(crt0)
        .arg(obj)
        .arg(libc)
        .arg("-o")
        .arg(out))
}

pub fn build() -> Result<Userland> {
    let r = reference_dir()?;
    let user = r.join("user");
    let include = user.join("libc/include");
    let out = root().join("target/user");
    std::fs::create_dir_all(out.join("obj"))?;

    let crt0 = out.join("obj/crt0.o");
    let crt0_src = user.join("libc/src/crt0.asm");
    if !newer(&crt0, &[&crt0_src]) {
        run(Command::new("nasm").args(["-f", "elf64", "-o"]).arg(&crt0).arg(&crt0_src))?;
    }

    let mut objs = Vec::new();
    for s in LIBC_SRCS {
        let obj = out.join(format!("obj/libc_{s}.o"));
        cc(&user.join(format!("libc/src/{s}.c")), &obj, &include)?;
        objs.push(obj);
    }
    let libc = out.join("libc.a");
    if !newer(&libc, &objs.iter().map(PathBuf::as_path).collect::<Vec<_>>()) {
        let _ = std::fs::remove_file(&libc);
        run(Command::new("ar").arg("rcs").arg(&libc).args(&objs))?;
    }

    let mut programs: Vec<(String, PathBuf)> = vec![
        ("hello".into(), user.join("hello/hello.c")),
        ("shell".into(), user.join("shell/shell.c")),
    ];
    programs.extend(BIN_NAMES.iter().map(|n| (n.to_string(), user.join(format!("bin/{n}.c")))));
    // Our own ABI test program, built the same way.
    programs.push(("usertest".into(), root().join("user/usertest.c")));
    for (name, src) in &programs {
        let obj = out.join(format!("obj/{name}.o"));
        cc(src, &obj, &include)?;
        link(&out.join(format!("{name}.elf")), &crt0, &obj, &libc)?;
    }
    Ok(Userland { dir: out })
}
