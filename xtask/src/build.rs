//! Cargo builds of the OS crates.

use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Result, bail};

use crate::image::BootFiles;

/// The repository root. `cargo run` sets CARGO_MANIFEST_DIR at run time;
/// the compile-time value is only a fallback, since it goes stale when the
/// checkout is moved and cargo reuses the old xtask binary.
pub fn root() -> PathBuf {
    let manifest = std::env::var_os("CARGO_MANIFEST_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(env!("CARGO_MANIFEST_DIR")));
    Path::new(&manifest).parent().unwrap().to_path_buf()
}

fn cargo(args: &[&str]) -> Result<()> {
    let cargo = std::env::var("CARGO").unwrap_or_else(|_| "cargo".into());
    let status = Command::new(cargo).current_dir(root()).args(args).status()?;
    if !status.success() {
        bail!("`cargo {}` failed", args.join(" "));
    }
    Ok(())
}

fn cargo_build(package: &str, target: &str) -> Result<()> {
    cargo(&["build", "--release", "--package", package, "--target", target])
}

/// Each crate is linted for the target it actually runs on.
pub fn clippy() -> Result<()> {
    let deny = ["--", "-D", "warnings"];
    for (package, target) in [
        ("bootloader", "x86_64-unknown-uefi"),
        ("kernel", "x86_64-unknown-none"),
        ("bootinfo", "x86_64-unknown-none"),
    ] {
        let mut args = vec!["clippy", "--release", "--package", package, "--target", target];
        args.extend(deny);
        cargo(&args)?;
    }
    let mut args = vec!["clippy", "--package", "xtask", "--all-targets"];
    args.extend(deny);
    cargo(&args)
}

pub fn build_all() -> Result<BootFiles> {
    // The kernel embeds a few user programs, so build those first.
    match crate::userland::build() {
        Ok(_) => {}
        Err(e) => eprintln!("xtask: warning: no userland ({e:#}); user programs will be missing"),
    }
    cargo_build("bootloader", "x86_64-unknown-uefi")?;
    cargo_build("kernel", "x86_64-unknown-none")?;
    let t = root().join("target");
    Ok(BootFiles {
        loader: t.join("x86_64-unknown-uefi/release/bootloader.efi"),
        kernel: t.join("x86_64-unknown-none/release/kernel"),
    })
}

/// Scratch directory for images and logs.
pub fn out_dir() -> Result<PathBuf> {
    let d = root().join("target/xtask");
    std::fs::create_dir_all(&d)?;
    Ok(d)
}
