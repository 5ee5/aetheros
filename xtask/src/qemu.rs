//! QEMU invocation.

use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Result, bail};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DiskBus {
    Ahci,
    Nvme,
    Usb,
}

pub struct Machine<'a> {
    pub image: &'a Path,
    pub bus: DiskBus,
    pub smp: u32,
    pub memory_mib: u32,
    pub net: bool,
    pub usb_keyboard: bool,
    /// Headless with serial on stdio (tests) vs. a window (interactive).
    pub headless: bool,
    /// QEMU monitor on this unix socket (headless only).
    pub monitor: Option<PathBuf>,
    /// Extra raw QEMU arguments.
    pub extra: Vec<String>,
}

const OVMF_CODE: &[&str] = &[
    "/usr/share/edk2/OvmfX64/OVMF_CODE.fd",
    "/usr/share/OVMF/OVMF_CODE.fd",
    "/usr/share/OVMF/OVMF_CODE_4M.fd",
    "/usr/share/ovmf/OVMF.fd",
    "/usr/share/edk2-ovmf/x64/OVMF_CODE.fd",
    "/usr/share/qemu/OVMF.fd",
];

fn ovmf_code() -> Result<PathBuf> {
    if let Ok(p) = std::env::var("OVMF_CODE") {
        return Ok(p.into());
    }
    match OVMF_CODE.iter().map(PathBuf::from).find(|p| p.exists()) {
        Some(p) => Ok(p),
        None => bail!("OVMF firmware not found; set OVMF_CODE=/path/to/OVMF_CODE.fd"),
    }
}

impl Machine<'_> {
    pub fn command(&self) -> Result<Command> {
        let mut c = Command::new("qemu-system-x86_64");
        let kvm = std::env::var_os("AETHEROS_NO_KVM").is_none() && Path::new("/dev/kvm").exists();
        c.args(["-machine", if kvm { "q35,accel=kvm:tcg" } else { "q35" }]);
        c.args(["-cpu", if kvm { "host" } else { "max" }]);
        c.args(["-m", &format!("{}M", self.memory_mib), "-smp", &self.smp.to_string()]);
        c.arg("-drive")
            .arg(format!("if=pflash,format=raw,readonly=on,file={}", ovmf_code()?.display()));
        c.args(["-no-reboot", "-device", "isa-debug-exit,iobase=0xf4,iosize=0x04"]);
        let img = format!("id=disk0,if=none,format=raw,file={}", self.image.display());
        c.args(["-drive", &img]);
        // The controller must exist before devices name its bus.
        if self.bus == DiskBus::Usb || self.usb_keyboard {
            c.args(["-device", "qemu-xhci,id=xhci"]);
        }
        match self.bus {
            DiskBus::Ahci => {
                c.args(["-device", "ich9-ahci,id=ahci", "-device", "ide-hd,bus=ahci.0,drive=disk0"])
            }
            DiskBus::Nvme => c.args(["-device", "nvme,serial=aetheros0,drive=disk0"]),
            DiskBus::Usb => c.args(["-device", "usb-storage,bus=xhci.0,drive=disk0,bootindex=0"]),
        };
        if self.usb_keyboard {
            // Full speed, like real boot keyboards: its 8-byte EP0 makes the
            // driver correct the control endpoint's size during enumeration.
            c.args(["-device", "usb-kbd,bus=xhci.0,usb_version=1"]);
        }
        if self.net {
            // Connections to 10.0.2.100:80 reach a tiny HTTP responder on
            // the host (one shell per connection), so network tests need no
            // internet access.
            let httpd = write_httpd()?;
            let netdev = format!("user,id=n0,guestfwd=tcp:10.0.2.100:80-cmd:{}", httpd.display());
            c.args(["-netdev", &netdev, "-device", "e1000,netdev=n0"]);
        } else {
            c.args(["-nic", "none"]);
        }
        if self.headless {
            c.args(["-display", "none", "-serial", "stdio"]);
            match &self.monitor {
                Some(sock) => {
                    c.arg("-monitor").arg(format!("unix:{},server,nowait", sock.display()))
                }
                None => c.args(["-monitor", "none"]),
            };
        } else {
            c.args(["-serial", "stdio"]);
        }
        c.args(&self.extra);
        Ok(c)
    }
}

/// The test HTTP responder: `GET /big` returns 6000 lines of
/// "0123456789abcdef", any other path "aether-net-ok <path>".
const HTTPD: &str = r#"#!/bin/sh
read -r method path proto || exit 0
while IFS= read -r line; do
    line=$(printf '%s' "$line" | tr -d '\r')
    [ -z "$line" ] && break
done
case "$path" in
/big)
    printf 'HTTP/1.0 200 OK\r\nContent-Type: text/plain\r\n\r\n'
    yes 0123456789abcdef | head -n 6000
    ;;
*)
    printf 'HTTP/1.0 200 OK\r\nContent-Type: text/plain\r\n\r\naether-net-ok %s\n' "$path"
    ;;
esac
"#;

fn write_httpd() -> Result<PathBuf> {
    use std::os::unix::fs::PermissionsExt;
    let path = crate::build::out_dir()?.join("httpd.sh");
    if path.to_string_lossy().contains([',', ' ']) {
        bail!("the build directory path must not contain ',' or ' ' (QEMU option syntax)");
    }
    std::fs::write(&path, HTTPD)?;
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755))?;
    Ok(path)
}
