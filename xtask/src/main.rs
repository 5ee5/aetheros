//! `cargo xtask`: build, image, run and test AetherOS.

mod build;
mod gpt;
mod image;
mod qemu;
mod rootfs;
mod scenario;
mod symbolize;
mod tests;
mod userland;

use std::path::PathBuf;
use std::process::ExitCode;

use anyhow::{Result, bail};

use qemu::{DiskBus, Machine};

const USAGE: &str = "\
usage: cargo xtask <command> [options]

commands:
  build                 build the loader and kernel
  disk                  build target/xtask/aetheros.img (GPT: ESP + root)
  run [--cmdline S] [--nvme|--usb] [--smp N] [--headless] [--net]
                        build, make an image and boot it in QEMU
  usb [--out PATH] [--cmdline S]
                        write a bootable image for a USB stick (target/xtask/usb.img)
  test [NAME...]        run the serial smoke-test scenarios (all by default)
  userland              build the reference C userland into target/user
  clippy                run clippy on every crate for its own target (warnings are errors)
";

fn main() -> ExitCode {
    match real_main() {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("xtask: error: {e:#}");
            ExitCode::FAILURE
        }
    }
}

fn real_main() -> Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let Some(cmd) = args.first() else {
        print!("{USAGE}");
        return Ok(());
    };
    let rest = &args[1..];
    match cmd.as_str() {
        "build" => build::build_all().map(|_| ()),
        "disk" => disk(rest).map(|p| println!("{}", p.display())),
        "run" => run(rest),
        "usb" => usb(rest),
        "test" => test(rest),
        "clippy" => build::clippy(),
        "userland" => userland::build().map(|u| println!("{}", u.dir.display())),
        "help" | "-h" | "--help" => {
            print!("{USAGE}");
            Ok(())
        }
        other => bail!("unknown command `{other}`\n{USAGE}"),
    }
}

fn opt_value(args: &[String], name: &str) -> Option<String> {
    args.iter().position(|a| a == name).and_then(|i| args.get(i + 1)).cloned()
}

/// The ext2 root image (needs the reference userland and e2fsprogs).
fn root_image() -> Result<Option<PathBuf>> {
    match userland::build().and_then(|u| rootfs::build(&u)) {
        Ok(img) => Ok(Some(img)),
        Err(e) => {
            eprintln!("xtask: warning: no root file system ({e:#})");
            Ok(None)
        }
    }
}

fn disk(args: &[String]) -> Result<PathBuf> {
    let files = build::build_all()?;
    let cmdline = opt_value(args, "--cmdline").unwrap_or_default();
    let out = build::out_dir()?.join("aetheros.img");
    let root = root_image()?;
    image::build_disk(&out, &files, &cmdline, root.as_deref())?;
    Ok(out)
}

/// A normal-boot image (login on the console) for real hardware. It is not
/// written to any device: that is left to the user, with a printed hint.
fn usb(args: &[String]) -> Result<()> {
    let files = build::build_all()?;
    let cmdline = opt_value(args, "--cmdline").unwrap_or_default();
    let out = match opt_value(args, "--out") {
        Some(p) => PathBuf::from(p),
        None => build::out_dir()?.join("usb.img"),
    };
    let Some(root) = root_image()? else {
        bail!("a USB image needs the root file system (see the warning above)");
    };
    image::build_disk(&out, &files, &cmdline, Some(&root))?;
    let size = std::fs::metadata(&out)?.len();
    println!("{} ({} MiB)", out.display(), size >> 20);
    println!("write it to a stick (this erases the stick):");
    println!("  sudo dd if={} of=/dev/sdX bs=4M conv=fsync status=progress", out.display());
    Ok(())
}

fn run(args: &[String]) -> Result<()> {
    let image = disk(args)?;
    let bus = if args.iter().any(|a| a == "--nvme") {
        DiskBus::Nvme
    } else if args.iter().any(|a| a == "--usb") {
        DiskBus::Usb
    } else {
        DiskBus::Ahci
    };
    let machine = Machine {
        image: &image,
        bus,
        smp: opt_value(args, "--smp").map(|s| s.parse()).transpose()?.unwrap_or(4),
        memory_mib: 512,
        net: args.iter().any(|a| a == "--net"),
        usb_keyboard: bus == DiskBus::Usb,
        headless: args.iter().any(|a| a == "--headless"),
        monitor: None,
        extra: Vec::new(),
    };
    let status = machine.command()?.status()?;
    println!("qemu exited: {status}");
    Ok(())
}

fn test(filter: &[String]) -> Result<()> {
    let files = build::build_all()?;
    let out = build::out_dir()?;
    let scenarios: Vec<_> = tests::all()
        .into_iter()
        .filter(|s| filter.is_empty() || filter.iter().any(|f| f == s.name))
        .collect();
    if scenarios.is_empty() {
        bail!("no scenario matches {filter:?}");
    }
    let root = root_image()?;
    let mut failed = Vec::new();
    for s in &scenarios {
        let img = out.join(format!("test-{}.img", s.name));
        let log = out.join(format!("test-{}.log", s.name));
        let (root_off, root_len) = image::build_disk(&img, &files, s.cmdline, root.as_deref())?;
        let start = std::time::Instant::now();
        // Whatever the kernel did to the root file system, it must still be
        // consistent afterwards.
        let checked = scenario::run(s, &img, &log, &files.kernel).and_then(|()| {
            if root_len > 0 { rootfs::fsck_partition(&img, root_off, root_len) } else { Ok(()) }
        });
        match checked {
            Ok(()) => println!("test {:<20} ok ({:.1}s)", s.name, start.elapsed().as_secs_f32()),
            Err(e) => {
                println!("test {:<20} FAILED: {e:#}", s.name);
                failed.push(s.name);
            }
        }
        let _ = std::fs::remove_file(&img);
    }
    if failed.is_empty() {
        println!("all {} scenarios passed", scenarios.len());
        Ok(())
    } else {
        bail!("{} of {} scenarios failed: {}", failed.len(), scenarios.len(), failed.join(", "))
    }
}
