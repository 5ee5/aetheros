# Rust rewrite plan

> This is the plan the Rust kernel was built from, kept as a record. It was written while the
> rewrite lived in its own repository, aetheros-rs. There, "the reference" was a read-only clone of
> the C AetherOS in `./reference/`. That C kernel is now the `c-kernel` branch and tag `v2.10.19`,
> and its userland is `user/` in this repository.

The rewrite rebuilt AetherOS (C + NASM) in Rust with
the same design. A custom UEFI loader starts a higher-half x86_64 kernel with SMP, a preemptive
scheduler, ring-3 processes, ext2 over AHCI/NVMe/USB, an in-kernel TCP/IP stack and a framebuffer
desktop.

The reference tree is cloned into `./reference/` (gitignored, never modified). It is the spec:
before each stage, read the matching part of its README, `docs/` and `kernel/<subsystem>`.

**Hard constraint:** the reference C userland and tinylibc must run **unmodified**, so the
syscall ABI is reproduced bit for bit (see "ABI contract" below).

## Stages

Each stage boots in QEMU/OVMF, passes `cargo xtask test`, updates the README status table, and is
committed and pushed.

1. UEFI loader: load the kernel ELF from the ESP, build page tables, put GOP/ACPI/memmap into
   BootInfo, ExitBootServices, jump to the higher half. The kernel prints to serial and the
   framebuffer.
2. GDT/TSS/IDT, exception handlers, a double-fault IST, and a panic handler that prints a
   backtrace to serial.
3. PMM (bitmap), VMM (map/unmap/protect), and a kernel heap, so `alloc` works. Guard page.
4. ACPI/MADT, LAPIC + IOAPIC, the APIC timer, and the PS/2 keyboard.
5. Threads, a preemptive round-robin scheduler, IRQ-safe spinlocks and mutexes.
6. SMP: AP trampoline at 0x8000, per-CPU data, idle threads.
7. Processes: per-process PML4, ELF loader, ring 3, SYSCALL/SYSRET + swapgs, and
   copy_to/from_user with exception-table fixups. Run the reference `hello`.
8. VFS + ext2 read/write over AHCI first, then NVMe. Boot the reference shell.
9. Pipes, Ctrl+C, credentials, permissions, login. The full C userland works.
10. e1000 + ARP/DHCP/IPv4/ICMP/UDP/DNS/TCP + socket syscalls (`wget` works).
11. xHCI + USB mass storage + HID keyboard, and a USB image for real hardware.
12. Framebuffer desktop/GUI.

## Decisions

- **Toolchain:** stable Rust, pinned in `rust-toolchain.toml`, targets `x86_64-unknown-uefi` and
  `x86_64-unknown-none`. No nightly features.
- **Ctrl+C:** the reference has no signals: `kill(pid)` has SIGKILL semantics, and a parent
  blocked in `waitpid` polls the console for `0x03`. AetherOS-rs keeps the same ABI but handles
  it kernel-side. The console tracks a foreground process, and the input path turns `0x03` into a
  kill of that process. Internally a `Signal` enum (`Kill`, `Int`) leaves room for real signals
  later; there are no new syscalls.
- **BootInfo v2:** the reference layout plus a command line, read from `\EFI\OS\CMDLINE`. The loader
  places the kernel anywhere in physical memory (the reference used the fixed 0x200000) and tags
  the memory it keeps with OS-defined UEFI memory types, so the kernel knows exactly what it may
  reclaim. RDI holds the direct-map address of the BootInfo.
- **Testing:** `ktest` on the command line runs the in-kernel tests, then ends QEMU through
  `isa-debug-exit` (status 33 = pass). Normal boots skip them, unlike the reference, which always
  ran them.

## Workspace layout
```
Cargo.toml              workspace; profile.release panic=abort; debug=1 for kernel backtraces
rust-toolchain.toml     stable channel pin, targets, components (rust-src not needed)
bootinfo/               no_std crate: #[repr(C)] BootInfo shared by loader + kernel (layout = bootinfo.h,
                        plus a cmdline field → VERSION 2), memory-layout constants
bootloader/             uefi crate, x86_64-unknown-uefi
kernel/                 no_std/no_main, x86_64-unknown-none; build.rs passes -T linker.ld,
                        code-model=kernel, relocation-model=static, force-frame-pointers
xtask/                  host: build | run | test | disk | usb | userland  (.cargo/config alias `xtask`)
user/                   (empty for now; Rust userland is optional and later)
```
Crates: `uefi`, `x86_64` (structures/registers only; own paging code), `spin`, `bitflags`, `log`.
xtask uses `fatfs`, `crc32fast`, `anyhow`, `regex`, `wait-timeout`.

### Kernel module map (C → Rust)
| C (reference) | Rust module | Notes |
|---|---|---|
| boot/uefi/main.c | `bootloader/src/main.rs` | uefi crate. ELF from `\EFI\OS\KERNEL.ELF`; cmdline from `\EFI\OS\CMDLINE` |
| include/os/bootinfo.h | `bootinfo` crate | same field order + `cmdline_ptr/len` |
| entry.asm, linker.ld | `kernel/src/main.rs` (naked `_start`), `kernel/linker.ld` | `.extable`, `.trampoline` sections |
| core/serial, fb, panic | `console::{serial, fb, log}`, `panic.rs` | `log` backend; locked whole-message UART writes (P12) |
| arch gdt/tss/idt/interrupts.asm | `arch::x86_64::{gdt, tss, idt, interrupts}` | naked asm stubs via `naked_asm!` (stable) |
| arch cpu.c | `arch::x86_64::{cpu, msr, percpu}` | GS-based per-CPU block with self pointer; ABI offsets `kernel_rsp@0`, `user_rsp@8` kept for the syscall stub |
| apic/ioapic/acpi | `arch::x86_64::{lapic, ioapic, time}`, `acpi::{tables, madt, fadt}` | TSC calibrated against the PIT is the clock (M18) |
| smp.c + trampoline | `arch::x86_64::smp` + `trampoline.S` via `global_asm!` (`.code16`) | copied to phys 0x8000; data block at 0x8F00 |
| tlb.c | `arch::x86_64::tlb` | shootdown with range support |
| mem/pmm, vmm, heap, uaccess | `mem::{addr, pmm, paging, vmm, heap, kstack, uaccess, extable}` | `PhysAddr`/`VirtAddr`/`Frame`/`Page` newtypes; kernel stacks in their own VA region, each with a guard page |
| sync/* | `sync::{SpinLock, IrqSpinLock, Mutex, WaitQueue}` | RAII guards; the IRQ guard restores RFLAGS |
| sched/* | `sched::{thread, scheduler, switch, sleep}` | `Arc<Thread>`, state transitions under the rq lock (fixes the open race), dead is terminal |
| proc/* | `proc::{process, fd, pipe, cred, spawn, elf, console_fg}` | `Arc` open-file objects; pid table |
| syscall/* | `syscall::{entry, dispatch, abi, fs, proc, net, sys}` | `Errno` enum (`#[repr(i64)]`), `#[repr(C)] Stat` (20 bytes) |
| block/*, drivers/{ahci,nvme,pci} | `block::{BlockDevice trait, gpt, cache}`, `drivers::{pci, ahci, nvme}` | block cache (P18) |
| fs/vfs, ext2 | `fs::{vfs, path, ext2::{super, inode, dir, alloc}}` | trait `FileSystem`/`Inode`; ext2 rev0/1, 1–4K blocks, double indirect r/w |
| net/*, e1000 | `drivers::e1000`, `net::{eth, arp, ipv4, icmp, udp, dhcp, dns, tcp, socket, checksum}` | |
| xhci, usb_msc, usb_hid | `drivers::usb::{xhci, msc, hid}` | |
| ps2kbd, input | `drivers::ps2kbd`, `console::input` | the input ring is the Ctrl+C hook point |
| gui/* | `gui::{draw, font8x16, window, desktop}` | |
| test/* | `ktest` | `#[ktest]`-style registration via a linker-section array |

## ABI contract (must match; from the reference survey)
- Syscall numbers: 0 read, 1 write, 2 open, 3 close, 4 stat, 22 pipe, 35 sleep_ms, 39 getpid, 41 socket,
  42 connect, 44 send, 45 recv, 60 exit, 61 waitpid, 62 kill(pid), 79 getcwd, 80 chdir, 82 rename, 83 mkdir,
  84 rmdir, 87 unlink, 90 chmod, 92 chown, 102/104/107/108 get[e]uid/gid, 105/106 setuid/setgid, 169 reboot,
  500 spawn(path, argv, stdin_fd, stdout_fd), 501 spawn_as, 502/503 seteuid/setegid, 600 listdir ("name\n"
  text), 601 creat (returns 0), 602 dns_resolve, 603 ps_list (text, returns 0), 604 meminfo, 605 diskinfo.
  Anything else returns -38.
- Arguments go in rdi, rsi, rdx, r10, r8. Returns are -errno with Linux numbers. **Preserve every register except
  rax/rcx/r11.** Ignore r10 on syscalls with three or fewer args (libc `__sc3` quirk).
- GDT: 0x08 kcode, 0x10 kdata, 0x18 TSS, 0x2b udata, 0x33 ucode; STAR = (0x23<<48)|(0x08<<32) (RPL 3 in STAR: AMD does not force it on SS); FMASK = 0x44700.
  Return with sysretq, plus a canonical-RCX check that falls back to iretq (fixes a latent bug in the reference).
- Process start: ELF ET_EXEC at 0x400000, user stack of 16 KiB ending at 0x800000000000.
  `[argc][argv…][NULL][strings]` with sp = 0x7FFFFFFFFFF0 base; no envp/auxv.
  RFLAGS=0x202, FCW 0x37f, MXCSR 0x1f80.
- fds 0/1/2 fall back to the console when empty; fd limit 32; only pipe ends are inherited through spawn;
  console read is line-based with \r→\n and ^D EOF.
- waitpid writes `status<<8`; a kill makes the exit status 130; setuid bit honored on spawn.
- The ps/meminfo/diskinfo formats are given byte-exactly in the survey. They are copied into `syscall::abi`
  docs and tested.

## Key improvements over the C version (from the reference audit docs)
- Guard pages on all kernel stacks, AP stacks and the double-fault IST.
- The kernel half of the PML4 is shared through pre-allocated PDPTs (P13). The identity map is dropped right
  after entry (H23).
- FPU state is saved with fxsave into 16-byte-aligned storage (P7).
- A separate yield vector (0x22) that sends no EOI (M21).
- The thread is released only after the stack switch (P12). Idle threads get real initial frames.
- Refcounted `Arc` objects instead of raw pointers, no PID reuse races (P15). Block cache.
- TCP with an ISN from the TSC, receive checksum validation, honoring the peer window (P16).
- Kept as-is: posix_spawn-style processes (no fork), and LAPIC-ID-indexed per-CPU data, using a GS self pointer
  instead of MMIO reads.

## Test harness (`cargo xtask test`)
- xtask builds the loader + kernel. From stage 7 on it also builds the reference userland: gcc/nasm/ld with the
  reference Makefile flags, `-Ttext=0x400000`, from `reference/user`, output to `target/user/`.
- It assembles `target/disk.img`: a hand-written GPT with an ESP (fatfs crate: BOOTX64.EFI, KERNEL.ELF, CMDLINE)
  and an ext2 partition (`mke2fs -d staging`, then `debugfs` for root ownership and 0104755 on `/bin/*`,
  `/etc/{passwd,shadow,sudoers}`). The shadow hash comes from the reference `tools/mkpasswd.c`.
- QEMU: `-machine q35 -cpu max -m 512M -smp 4 -serial stdio -display none -no-reboot
  -device isa-debug-exit,iobase=0xf4`, plus the devices each scenario needs.
- Scenarios are data in xtask: a cmdline, devices, a sequence of `expect(regex, timeout)` / `send(line)` steps,
  forbidden regexes (`panic|triple fault|unhandled`), and the expected debug-exit code. The cmdline `ktest`
  runs the in-kernel tests, then exits QEMU through isa-debug-exit with pass/fail. Normal boot skips ktests.
- Per-stage scenarios are cumulative; all earlier ones keep running.

| Stage | Scenario / pass criteria |
|---|---|
| 1 | serial shows `aetheros: kernel entered`, the BootInfo summary, `fb: WxH`; kernel exits 0 via debug-exit |
| 2 | ktest: GDT/IDT live; `int3` handled; deliberate stack overflow → `#DF on IST` + `backtrace:` lines, then exit |
| 3 | ktest pmm/vmm/heap (`Vec`/`Box` work, map/unmap/protect, NX check); guard-page hit is caught |
| 4 | ACPI/MADT CPU count printed; timer ticks counted against the TSC; scripted PS/2 key via QEMU monitor `sendkey` appears |
| 5 | ktest sched: counters across threads, mutex exclusion, sleep accuracy, kill semantics |
| 6 | `smp: N cpus online` with -smp 4; threads observed running on every CPU |
| 7 | reference `hello` (embedded) prints its output in ring 3; bad user pointer → -14 via extable; user fault → killed, not panic |
| 8 | ktest vfs (ext2 r/w on AHCI) then again on NVMe; boot reaches the reference shell (`AetherOS shell` via the embedded fallback) |
| 9 | the reference `test-userland-qemu.sh` sequence ported: login root/root, whoami/id/ls/find/mkdir/rm/rmdir/echo>/cat/pipe grep/df/free; Ctrl+C kills `sleep 100`; non-root permission checks |
| 10 | DHCP lease printed; `wget http://example.com/` (QEMU slirp) returns HTTP 200 |
| 11 | boot with root on `usb-storage` behind qemu-xhci + `usb-kbd`: `vfs: mounted ext2 root on usb`, `usb-hid: keyboard ready`; `cargo xtask usb` writes the image |
| 12 | desktop draws; QEMU `screendump` checksum of the taskbar region is non-background |

## Per-stage workflow
For each stage:
1. Read the matching reference README/docs section and `kernel/<subsystem>`.
2. Implement it.
3. Add a ktest and a scenario.
4. Run `cargo xtask test` (all scenarios), `cargo xtask clippy`, `cargo fmt --check`.
5. Update the README status table.
6. Commit and push.

Continue to the next stage unless blocked or a design call could go either way; in that case ask.

