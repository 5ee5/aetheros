# AetherOS

A hobby x86-64 operating system. It boots through its own UEFI loader into a higher-half kernel
with SMP, a preemptive scheduler, ring-3 processes, a writable ext2 file system over AHCI, NVMe or
USB, an in-kernel TCP/IP stack, multi-user login with file permissions, and a framebuffer desktop.
The userland (tinylibc, an interactive shell and 34 programs) is written in C.

**Since v3.0.0 the kernel and UEFI loader are written in Rust.** Versions 1 and 2 (up to v2.10.19)
had a C and NASM kernel. The rewrite keeps the same memory layout and a system-call ABI that
matches bit for bit, so the C userland in [`user/`](user) runs on it unchanged. The C kernel is on
the [`c-kernel`](https://github.com/5ee5/aetheros/tree/c-kernel) branch and at tag `v2.10.19`. The
rewrite's stage plan and the map from each C subsystem to its Rust module are in
[docs/rust-rewrite-plan.md](docs/rust-rewrite-plan.md).

## Features

| Area | Detail |
|---|---|
| Boot | UEFI loader (`BOOTX64.EFI`), higher-half kernel, GOP framebuffer, kernel command line |
| CPU | x86-64, SMP (up to 64 CPUs), GDT/TSS/IDT, double-fault IST, symbolized panic backtraces |
| Memory | Bitmap PMM, 4-level VMM, kernel heap, guarded kernel stacks |
| Scheduling | Preemptive round-robin on the APIC timer (1 kHz), per-CPU data, idle threads |
| Processes | Per-process address spaces, ring 3, SYSCALL/SYSRET, fault-safe user copies |
| Storage | GPT + ext2 (read/write) over AHCI, NVMe or USB mass storage; the root is found by content |
| Networking | e1000, ARP, DHCP, IPv4, ICMP, UDP, DNS, TCP, socket system calls, `wget` |
| Input | PS/2 keyboard and USB HID boot keyboard, merged into one console |
| Users | `login` against `/etc/shadow`, real/effective/saved IDs, permissions, setuid, `sudo` |
| Shell | Built-ins, pipelines, background jobs, Ctrl+C, `>` redirection, history |
| GUI | Framebuffer desktop with a live system log, network status and clock |

## Memory layout

| Region | Virtual address |
|---|---|
| Kernel image | `0xffffffff80000000` |
| Direct map of physical memory (64 GiB) | `0xffff800000000000` |
| Kernel heap | `0xffff900000000000` |
| MMIO window (LAPIC, IOAPIC, ...) | `0xffffa00000000000` |

## Kernel command line

`cargo xtask run --cmdline "..."` (or `\EFI\OS\CMDLINE` on the ESP) takes these flags:

| Flag | Effect |
|---|---|
| `init=<path>` | first user program (default `/bin/login`) |
| `nogui` | keep the text console instead of starting the desktop |
| `ktest` | run the in-kernel tests, then exit QEMU through `isa-debug-exit` |
| `test` | test mode: report the outcome to QEMU through `isa-debug-exit` |

## Building and running

Requirements:
- `rustup`. The toolchain and targets come from `rust-toolchain.toml`.
- `qemu-system-x86_64` and OVMF. Set `OVMF_CODE=` if the firmware is not in a standard location.
- `gcc`, `nasm`, `ld` (for the C userland) and `e2fsprogs`.

```sh
cargo xtask build      # loader (.efi) + kernel (ELF)
cargo xtask disk       # target/xtask/aetheros.img: GPT: ESP + ext2 root with the userland
cargo xtask run        # boot in QEMU; serial on stdio  (--nvme, --usb, --smp N, --headless)
cargo xtask usb        # bootable image for a USB stick (target/xtask/usb.img; dd it yourself)
cargo xtask test       # non-interactive smoke tests over serial
cargo xtask userland   # build the C userland into target/user
cargo xtask clippy     # lint every crate for its own target
```

The system boots to a login prompt. Sign in as **`root`** / **`root`**.

`cargo xtask test` boots one QEMU instance per scenario. Each scenario sets its own kernel command
line and disk bus. A scenario passes when the expected serial output appears and no panic or
fault is printed. In-kernel tests (`ktest` on the command line) end the VM through
`isa-debug-exit`. Serial logs are written to `target/xtask/test-<name>.log`.

Network scenarios use QEMU user networking. Guest connections to `10.0.2.100:80` reach a small
HTTP responder on the host (`target/xtask/httpd.sh`), so these scenarios need no internet access.
`AETHEROS_INTERNET=1 cargo xtask test net-internet` also fetches `http://example.com/` through
the host's DNS.

## Running on real hardware

Write the USB image from `cargo xtask usb`, or `aetheros-vX.Y.Z-usb.img.gz` from a
[release](https://github.com/5ee5/aetheros/releases), to a stick (this erases it):

```sh
gunzip -k aetheros-vX.Y.Z-usb.img.gz
sudo dd if=aetheros-vX.Y.Z-usb.img of=/dev/sdX bs=4M conv=fsync status=progress
```

Disable Secure Boot and boot the stick from the firmware's boot menu. The machine needs UEFI with
GOP, a working legacy PIT, and firmware that leaves the local APIC in xAPIC mode. Storage must use
512-byte sectors. The only supported network cards are Intel e1000-family ones.

## Releases

Every push to `master` that changes more than Markdown or `docs/` publishes a GitHub release
([release.yml](.github/workflows/release.yml)). Lint and the full test suite must pass first.
Each release carries a gzipped bootable USB image, the ESP tree, the kernel ELF, the UEFI loader
and `SHA256SUMS`.

Each release bumps the patch number by default. To bump further, put `[minor]` or `[major]` in a
commit subject, or use Conventional Commit forms: `feat:` for a minor bump, `type!:` or a
`BREAKING CHANGE:` footer for a major one.

## Layout

```
bootinfo/    BootInfo handoff structure shared by loader and kernel (Rust)
bootloader/  UEFI application (Rust, uefi crate)
kernel/      the kernel (Rust, no_std, x86_64-unknown-none, code-model=kernel)
xtask/       build / image / QEMU / test tooling (Rust)
user/        C userland: tinylibc, shell, hello, /bin programs, and usertest.c (ABI tests)
tools/       host tools: mkpasswd (shadow hashes for the root image), stdio self-test
docs/        the Rust rewrite plan, and audits of the 2.x C kernel
```

## License

MIT
