//! Turns `backtrace:` address lines from the serial log into function names.

use std::path::Path;
use std::process::Command;

pub fn print_backtraces(log: &str, elf: &Path) {
    let addrs: Vec<&str> = log
        .lines()
        .skip_while(|l| !l.starts_with("backtrace:"))
        .skip(1)
        .map_while(|l| l.trim().strip_prefix("0x").map(|_| l.trim()))
        .collect();
    if addrs.is_empty() {
        return;
    }
    let tool = ["llvm-addr2line", "addr2line"]
        .into_iter()
        .find(|t| Command::new(t).arg("--version").output().is_ok());
    let Some(tool) = tool else { return };
    let Ok(out) = Command::new(tool).args(["-f", "-C", "-p", "-e"]).arg(elf).args(&addrs).output()
    else {
        return;
    };
    eprintln!("---- symbolized backtrace ----");
    eprint!("{}", String::from_utf8_lossy(&out.stdout));
}
