//! `cargo xtask`: build, image, run and test AetherOS.

mod build;
mod gpt;
mod image;
mod qemu;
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

fn disk(args: &[String]) -> Result<PathBuf> {
    let files = build::build_all()?;
    let cmdline = opt_value(args, "--cmdline").unwrap_or_default();
    let out = build::out_dir()?.join("aetheros.img");
    image::build_disk(&out, &files, &cmdline, None)?;
    Ok(out)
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
    let mut failed = Vec::new();
    for s in &scenarios {
        let img = out.join(format!("test-{}.img", s.name));
        let log = out.join(format!("test-{}.log", s.name));
        image::build_disk(&img, &files, s.cmdline, None)?;
        let start = std::time::Instant::now();
        match scenario::run(s, &img, &log, &files.kernel) {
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
