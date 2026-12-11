# AetherOS-rs

A Rust rewrite of [AetherOS](https://github.com/5ee5/AetherOS), a hobby x86-64 operating system.
It keeps the same design: a custom UEFI loader boots a higher-half kernel. It also keeps the same
memory layout and a syscall ABI identical to the original, so the original C userland (tinylibc,
shell, coreutils) can run on it unmodified.

See [PLAN.md](PLAN.md) for the stage plan, module layout, and how each C subsystem maps to Rust.

## Status

| Stage | Area | State |
|---|---|---|
| 1 | UEFI loader → higher-half kernel, BootInfo, serial + framebuffer console | ✅ |
| 2 | GDT/TSS/IDT, exceptions, double-fault IST, panic backtraces | ✅ |
| 3 | PMM, VMM, kernel heap, guard page | ✅ |
| 4 | ACPI/MADT, LAPIC/IOAPIC, APIC timer, PS/2 keyboard | ✅ |
| 5 | Threads, preemptive scheduler, spinlocks, mutexes | ✅ |
| 6 | SMP bring-up, per-CPU data, idle threads | ✅ |
| 7 | Processes, ring 3, SYSCALL/SYSRET, user copies with fixups | ✅ |
| 8 | VFS + ext2 (AHCI, NVMe), reference shell boots | ✅ |
| 9 | Pipes, Ctrl+C, credentials, permissions, login | ✅ |
| 10 | e1000, ARP/DHCP/IPv4/ICMP/UDP/DNS/TCP, sockets, `wget` | ✅ |
| 11 | xHCI, USB mass storage, USB HID keyboard, USB image | ✅ |
| 12 | Framebuffer desktop | ✅ |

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
- From stage 7: `gcc`, `nasm`, `ld` (to build the reference C userland) and `e2fsprogs`.

```sh
git clone https://github.com/5ee5/AetherOS reference   # spec + C userland (read-only)

cargo xtask build      # loader (.efi) + kernel (ELF)
cargo xtask disk       # target/xtask/aetheros.img: GPT: ESP + ext2 root with the reference userland
cargo xtask run        # boot in QEMU; serial on stdio  (--nvme, --usb, --smp N, --headless)
cargo xtask usb        # bootable image for a USB stick (target/xtask/usb.img; dd it yourself)
cargo xtask test       # non-interactive smoke tests over serial
cargo xtask userland   # build the reference C userland into target/user
cargo xtask clippy     # lint every crate for its own target
```

`cargo xtask test` boots one QEMU instance per scenario. Each scenario sets its own kernel command
line and disk bus. A scenario passes when the expected serial output appears and no panic or
fault is printed. In-kernel tests (`ktest` on the command line) end the VM through
`isa-debug-exit`. Serial logs are written to `target/xtask/test-<name>.log`.

Network scenarios use QEMU user networking. Guest connections to `10.0.2.100:80` reach a small
HTTP responder on the host (`target/xtask/httpd.sh`), so these scenarios need no internet access.
`AETHEROS_INTERNET=1 cargo xtask test net-internet` also fetches `http://example.com/` through
the host's DNS.

## Releases

Every push to `main` that changes more than Markdown or `docs/` publishes a GitHub release
([release.yml](.github/workflows/release.yml)), as in the original repository. Lint and the full
test suite must pass first. Each release carries a gzipped bootable USB image, the ESP tree, the
kernel ELF, the UEFI loader and `SHA256SUMS`.

Versions start at `v0.1.0`, and each release bumps the patch number by default. To bump further,
put `[minor]` or `[major]` in a commit subject, or use Conventional Commit forms: `feat:` for a
minor bump, `type!:` or a `BREAKING CHANGE:` footer for a major one.

## Layout

```
bootinfo/    BootInfo handoff structure shared by loader and kernel
bootloader/  UEFI application (uefi crate)
kernel/      the kernel (no_std, x86_64-unknown-none, code-model=kernel)
xtask/       build / image / QEMU / test tooling
```

## License

MIT
