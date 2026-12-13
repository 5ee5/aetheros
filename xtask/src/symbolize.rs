//! Turns kernel addresses (from `backtrace:` lines in the serial log, or from
//! a stuck guest's registers) into function names.

use std::path::Path;
use std::process::Command;

pub fn print_backtraces(log: &str, elf: &Path) {
    let addrs: Vec<u64> = log
        .lines()
        .skip_while(|l| !l.starts_with("backtrace:"))
        .skip(1)
        .map_while(|l| u64::from_str_radix(l.trim().strip_prefix("0x")?, 16).ok())
        .collect();
    if addrs.is_empty() {
        return;
    }
    eprintln!("---- symbolized backtrace ----");
    for line in symbolize(elf, &addrs) {
        eprintln!("{line}");
    }
}

/// One entry per address: `function at file:line` from addr2line, followed
/// by indented `(inlined by) ...` lines for any functions it was inlined
/// into, or just the address if no addr2line is installed.
pub fn symbolize(elf: &Path, addrs: &[u64]) -> Vec<String> {
    let bare = || addrs.iter().map(|a| format!("{a:#018x}")).collect();
    let tool = ["llvm-addr2line", "addr2line"]
        .into_iter()
        .find(|t| Command::new(t).arg("--version").output().is_ok());
    let Some(tool) = tool else { return bare() };
    let Ok(out) = Command::new(tool)
        .args(["-f", "-C", "-i", "-p", "-e"])
        .arg(elf)
        .args(addrs.iter().map(|a| format!("{a:#x}")))
        .output()
    else {
        return bare();
    };
    // With -i, each address starts a new entry; its callers' frames follow
    // as lines starting with " (inlined by)".
    let mut entries: Vec<String> = Vec::new();
    for line in String::from_utf8_lossy(&out.stdout).lines() {
        match entries.last_mut() {
            Some(e) if line.trim_start().starts_with("(inlined by)") => {
                e.push_str("\n                     ");
                e.push_str(line.trim_start());
            }
            _ => entries.push(line.to_string()),
        }
    }
    if entries.len() != addrs.len() {
        return bare();
    }
    addrs.iter().zip(entries).map(|(a, e)| format!("{a:#018x} {e}")).collect()
}
