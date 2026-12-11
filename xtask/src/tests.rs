//! The smoke-test scenarios run by `cargo xtask test`, one group per stage.
//! Every stage keeps all earlier scenarios.

use crate::qemu::DiskBus;
use crate::scenario::Screenshot;
use crate::scenario::{EXIT_FAILURE, Scenario, Step::*};

/// A boot that must die with a reported fault (and nothing worse).
fn crash(name: &'static str, cmdline: &'static str, steps: Vec<crate::scenario::Step>) -> Scenario {
    Scenario {
        steps,
        exit: Some(EXIT_FAILURE),
        allow_crash: true,
        forbid: vec![r"(?i)triple fault", r"ktest: FAIL"],
        ..Scenario::new(name, cmdline)
    }
}

pub fn all() -> Vec<Scenario> {
    let mut v = local();
    // The real internet through QEMU's NAT and the host's DNS. Opt-in
    // (AETHEROS_INTERNET=1): example.com asks not to be used for automated
    // monitoring, and CI should not depend on the outside world.
    if std::env::var_os("AETHEROS_INTERNET").is_some() && online() {
        v.push(Scenario {
            net: true,
            steps: vec![
                Expect(r"/ # ", 30),
                Send("wget http://example.com/"),
                Expect(r"^Connecting to \d+\.\d+\.\d+\.\d+:80\.\.\.$", 20),
                Expect(r"<title>Example Domain</title>", 30),
                Expect(r"</html>", 30),
                Send("echo WGET_DONE"),
                Expect(r"^WGET_DONE$", 10),
            ],
            exit: None,
            forbid: vec![r"command not found", r"user fault", r"wget: "],
            ..Scenario::new("net-internet", "test init=/bin/shell")
        });
    }
    v
}

fn online() -> bool {
    use std::net::ToSocketAddrs;
    ("example.com", 80).to_socket_addrs().is_ok_and(|mut a| a.next().is_some())
}

fn local() -> Vec<Scenario> {
    vec![
        // Stage 1: loader hands over, kernel prints to serial + framebuffer.
        Scenario {
            steps: vec![
                Expect(r"^aetheros: kernel entered$", 30),
                Expect(r"^boot: memory map \d+ regions", 5),
                Expect(r"^pmm: \d+ MiB usable", 5),
                Expect(r"^vmm: kernel PML4 0x[0-9a-f]+, kernel half pre-allocated", 5),
                Expect(r"^fb: \d+x\d+$", 5),
                Expect(r"^smp: 4 cpus online$", 10),
                Expect(r"^kernel: initialization complete$", 10),
            ],
            ..Scenario::new("boot", "test")
        },
        // Stage 2: fatal faults are reported with registers and a backtrace.
        crash(
            "crash-stack-overflow",
            "test crash=stack-overflow",
            vec![
                Expect(r"^kernel panic: double fault \(#DF\) in kernel mode$", 30),
                Expect(r"#DF on IST1", 1),
                Expect(r"^backtrace:\n  0xffffffff8", 1),
            ],
        ),
        crash(
            "crash-page-fault",
            "test crash=page-fault",
            vec![
                Expect(r"^kernel panic: page fault \(#PF\) in kernel mode$", 30),
                Expect(r"cr2=0x00000dead0000000 \(read of non-present page\)", 1),
                Expect(r"^backtrace:\n  0xffffffff8", 1),
            ],
        ),
        crash(
            "crash-panic",
            "test crash=panic",
            vec![Expect(r"^kernel panic: crashtest panic$", 30), Expect(r"^backtrace:", 1)],
        ),
        // Stage 3: guard pages turn overruns into reported page faults.
        crash(
            "crash-kstack-guard",
            "test crash=kstack-guard",
            vec![
                Expect(r"^kernel panic: page fault \(#PF\) in kernel mode$", 30),
                Expect(r"cr2=0xffff98000[0-9a-f]{4}ff8 \(write to non-present page\)", 1),
            ],
        ),
        crash(
            "crash-heap-overrun",
            "test crash=heap-overrun",
            vec![
                Expect(r"^kernel panic: page fault \(#PF\) in kernel mode$", 30),
                Expect(r"cr2=0xffff9000[0-9a-f]{8} \(write to non-present page\)", 1),
            ],
        ),
        // Stage 4: IOAPIC-routed PS/2 (IRQ1) and serial (IRQ4) input.
        Scenario {
            steps: vec![
                Expect(r"^acpi: rev \d+, 4 cpus, 1 ioapic", 30),
                Expect(r"^lapic: timer \d+ MHz bus", 5),
                Expect(r"^echo: ready$", 10),
                Monitor("sendkey p"),
                Monitor("sendkey s"),
                Monitor("sendkey 2"),
                Monitor("sendkey shift-k"),
                Monitor("sendkey ctrl-c"),
                Monitor("sendkey ret"),
                Expect(r"^echo: ps2K\x03$", 10),
                Send("serial"),
                Expect(r"^echo: serial$", 10),
                Send("exit"),
            ],
            ..Scenario::new("input", "test echo")
        },
        // In-kernel unit tests.
        Scenario {
            steps: vec![Expect(r"^ktest: \d+ run, 0 failed$", 60)],
            ..Scenario::new("ktest", "ktest")
        },
        // Stage 7: the C `hello` and our ABI checks in ring 3.
        Scenario {
            steps: vec![
                Expect(r"^cpu: syscall/sysret ready", 10),
                Expect(r"^Hello from userspace!$", 20),
                // hello also prints /hello.txt from the root disk (no newline).
                Expect(r"^Hello from ext2!init: `hello` exited with status 0$", 10),
                Expect(r"^usertest: argc=3 \[usertest\] \[two words\] \[x\]$", 10),
                Expect(r"^usertest: ok$", 10),
                Expect(r"^init: `usertest two words x` exited with status 7$", 10),
                Expect(r"user fault: page fault .*cr2=0x0 .*\(usertest\); killed", 10),
                Expect(r"^init: `usertest fault` exited with status 130$", 10),
                Expect(r"user fault: page fault .*cr2=0xffffffff80000000 .*; killed", 10),
                Expect(r"^init: `usertest kernel-read` exited with status 130$", 10),
                Expect(r"user fault: general protection fault .*; killed", 10),
                Expect(r"^init: `usertest privileged` exited with status 130$", 10),
                Expect(r"^usertest: spinning$", 10),
                Expect(r"^init: `usertest spin` killed, status 130$", 10),
                Expect(r"^init: 16 processes, no frames leaked$", 20),
            ],
            ..Scenario::new("userspace", "userspace test")
        },
        // Stage 8: ext2 root over AHCI, the C shell and /bin tools.
        Scenario {
            steps: vec![
                Expect(r"^block: ahci0 \(\d+ MiB\)$", 30),
                Expect(r"^vfs: mounted ext2 root on ahci partition 1", 10),
                Expect(r"^AetherOS shell", 10),
                Expect(r"/ # ", 5),
                Send("cat /hello.txt"),
                Expect(r"Hello from ext2!", 5),
                Send("hello"),
                Expect(r"^Hello from userspace!\nHello from ext2!", 5),
                Send("mkdir /work"),
                Send("cd /work"),
                Expect(r"/work # ", 5),
                Send("echo first line > notes"),
                Send("cat notes"),
                Expect(r"^first line$", 5),
                Send("cp notes copy"),
                Send("mv copy moved"),
                Send("ls"),
                Expect(r"^moved\s*\n.*notes|notes\s*\n.*moved", 5),
                Send("wc notes"),
                Expect(r"\b1\s+2\s+11\b", 5),
                Send("stat notes"),
                Expect(r"(?i)size:?\s+11", 5),
                Send("rm moved"),
                Send("rm notes"),
                Send("cd /"),
                Send("rmdir /work"),
                Send("ls /"),
                Expect(r"^bin$", 5),
                Send("pwd"),
                Expect(r"^/$", 5),
                Send("uname"),
                Expect(r"^AetherOS 2\.0 x86_64", 5),
                Send("ps"),
                Expect(r"^  PID   UID  NAME\n\s+1\s+0  shell\n\s+\d+\s+0  ps$", 5),
                Send("df"),
                Expect(r"^/dev/sda0 .* /$", 5),
                Send("free"),
                Expect(r"(?i)mem", 5),
                Send("nosuchcmd"),
                Expect(r"(?i)not found|unknown|no such", 5),
                Send("exit"),
                Expect(r"^init: shell \(pid 1\) exited with status 0$", 10),
            ],
            ..Scenario::new("shell", "test init=/bin/shell")
        },
        // poweroff enters ACPI S5 with the SLP_TYP from the DSDT's _S5
        // package, and QEMU shuts down cleanly.
        Scenario {
            steps: vec![Expect(r"/ # ", 30), Send("poweroff")],
            exit: Some(0),
            ..Scenario::new("poweroff", "test init=/bin/shell")
        },
        // The same root over NVMe.
        Scenario {
            bus: DiskBus::Nvme,
            steps: vec![
                Expect(r"^block: nvme0n1 \(\d+ MiB\)$", 30),
                Expect(r"^vfs: mounted ext2 root on nvme partition 1", 10),
                Expect(r"/ # ", 10),
                Send("echo over nvme > /n.txt"),
                Send("cat /n.txt"),
                Expect(r"^over nvme$", 5),
                Send("rm /n.txt"),
                Send("exit"),
                Expect(r"^init: shell \(pid 1\) exited with status 0$", 10),
            ],
            ..Scenario::new("shell-nvme", "test init=/bin/shell")
        },
        Scenario {
            bus: DiskBus::Nvme,
            steps: vec![
                Expect(r"^vfs: mounted ext2 root on nvme", 30),
                Expect(r"^ktest: \d+ run, 0 failed$", 60),
            ],
            ..Scenario::new("ktest-nvme", "ktest")
        },
        // Stage 9: the C userland session (scripts/test-userland-qemu.sh
        // ported), plus pipes, Ctrl+C, and a second, unprivileged user.
        Scenario {
            steps: vec![
                Expect(r"AetherOS login: ", 60),
                Send("root"),
                Expect(r"Password: ", 10),
                Send("root"),
                Expect(r"^Welcome to AetherOS, root!$", 10),
                Expect(r"^AetherOS shell", 10),
                Expect(r"/root # ", 5),
                Send("whoami"),
                Expect(r"^root$", 5),
                Send("id"),
                Expect(r"^uid=0\(root\) gid=0", 5),
                Send("/bin/ls -l /etc"),
                Expect(r"passwd", 5),
                Send("/bin/find /etc"),
                Expect(r"/etc/shadow", 5),
                Send("mkdir /ktest_ud"),
                Send("/bin/rm /ktest_ud"),
                Expect(r"is a directory \(use rmdir\)", 5),
                Send("touch /ktest_ud/a.txt"),
                Send("/bin/rmdir /ktest_ud"),
                Expect(r"not an empty directory", 5),
                Send("/bin/rm /ktest_ud/a.txt"),
                Send("/bin/rmdir /ktest_ud"),
                Send("echo hi > /ktest_ud.txt"),
                Send("/bin/cat /ktest_ud.txt"),
                Expect(r"^hi$", 5),
                Send("/bin/ls /bin | /bin/grep rmdir"),
                Expect(r"^rmdir$", 5),
                Send("/bin/cat /etc/passwd | /bin/grep root | /bin/wc"),
                Expect(r"^\s*1\s+1\s+17\s*$", 5),
                Send("/bin/rm /ktest_ud.txt"),
                Send("df"),
                Expect(r"/dev/sda0", 5),
                Send("free"),
                Expect(r"Mem:", 5),
                // Ctrl+C ends the foreground job, not the shell.
                Send("sleep 100"),
                SendRaw("\x03"),
                Expect(r"\^C", 5),
                Send("echo after-ctrl-c"),
                Expect(r"^after-ctrl-c$", 5),
                // A second account, then log in as it.
                Send("useradd alice"),
                Expect(r"User 'alice' created \(uid=1000\)", 5),
                Send("passwd alice"),
                Expect(r"New password: ", 5),
                Send("alice"),
                Expect(r"Retype new password: ", 5),
                Send("alice"),
                Expect(r"Password updated for alice\.", 10),
                Send("exit"),
                Expect(r"AetherOS login: ", 10),
                Send("alice"),
                Expect(r"Password: ", 10),
                Send("wrong"),
                Expect(r"Login incorrect\.", 10),
                Expect(r"AetherOS login: ", 10),
                Send("alice"),
                Expect(r"Password: ", 10),
                Send("alice"),
                Expect(r"^Welcome to AetherOS, alice!$", 10),
                Expect(r"/home/alice \$ ", 10),
                Send("id"),
                Expect(r"^uid=1000\(alice\) gid=1000", 5),
                // (The shell's built-in cat says "command not found" for any
                // open failure; /bin/cat reports it properly.)
                Send("/bin/cat /etc/shadow"),
                Expect(r"^cat: /etc/shadow: no such file$", 5),
                Send("echo x > /etc/x"),
                Expect(r"^echo: cannot open output file$", 5),
                Send("mkdir /bin/evil"),
                Expect(r"^mkdir: failed$", 5),
                Send("echo mine > notes"),
                Send("cat /home/alice/notes"),
                Expect(r"^mine$", 5),
                Send("sudo ls"),
                Expect(r"alice is not in the sudoers file", 5),
                Send("kill 1"),
                Expect(r"^kill: no process 1$", 5),
                Send("ps"),
                Expect(r"^\s+1\s+0  login\n(.*\n)*\s+\d+\s+1000  shell\n", 5),
                Send("exit"),
                // As root, make alice a sudoer; then sudo works for her.
                Expect(r"AetherOS login: ", 10),
                Send("root"),
                Expect(r"Password: ", 10),
                Send("root"),
                Expect(r"/root # ", 10),
                Send("echo alice > /etc/sudoers"),
                Send("exit"),
                Expect(r"AetherOS login: ", 10),
                Send("alice"),
                Expect(r"Password: ", 10),
                Send("alice"),
                Expect(r"/home/alice \$ ", 10),
                Send("sudo whoami"),
                Expect(r"\[sudo\] password for alice: ", 10),
                Send("alice"),
                Expect(r"^root$", 10),
                Send("whoami"),
                Expect(r"^alice$", 5),
                Send("exit"),
                Expect(r"AetherOS login: ", 10),
            ],
            exit: None,
            forbid: vec![
                r"(?i)kernel panic",
                r"(?i)triple fault",
                r"command not found",
                r"user fault",
            ],
            ..Scenario::new("login", "test init=/bin/login")
        },
        // Same tests on a uniprocessor and on a wider machine.
        Scenario {
            smp: 1,
            steps: vec![
                Expect(r"^smp: 1 cpus online$", 30),
                Expect(r"^ktest: \d+ run, 0 failed$", 60),
            ],
            ..Scenario::new("ktest-1cpu", "ktest")
        },
        // Stage 10: networking. DHCP from QEMU's user-mode network, then
        // the in-kernel checks, and the C wget against the host-side
        // responder at 10.0.2.100 (see qemu.rs): a short reply and a 100 KB
        // one through a pipe.
        Scenario {
            net: true,
            steps: vec![
                Expect(r"^e1000: .* mac 52:54:00:12:34:56$", 30),
                Expect(
                    r"^net: dhcp lease 10\.0\.2\.15 netmask 255\.255\.255\.0 gateway 10\.0\.2\.2 dns 10\.0\.2\.3$",
                    30,
                ),
                Expect(r"^ktest: \d+ run, 0 failed$", 60),
            ],
            ..Scenario::new("ktest-net", "ktest")
        },
        Scenario {
            net: true,
            steps: vec![
                Expect(r"^net: dhcp lease 10\.0\.2\.15 ", 30),
                Expect(r"/ # ", 30),
                Send("wget http://10.0.2.100/hello"),
                Expect(r"^Resolving 10\.0\.2\.100\.\.\.$", 5),
                Expect(r"^Connecting to 10\.0\.2\.100:80\.\.\.$", 5),
                Expect(r"^aether-net-ok /hello$", 10),
                Send("wget http://10.0.2.100/big | wc"),
                Expect(r"^\s*6002\s+6005\s+102055\s*$", 30),
                // A name nobody can resolve (QEMU forwards DNS to the host;
                // offline, the query just times out): reported, not hung.
                Send("wget http://no-such-host.invalid/"),
                Expect(r"^wget: could not resolve 'no-such-host\.invalid'$", 20),
                Send("echo NET_DONE"),
                Expect(r"^NET_DONE$", 10),
            ],
            exit: None,
            forbid: vec![
                r"command not found",
                r"user fault",
                r"wget: (socket|connect|could not send)",
            ],
            ..Scenario::new("net", "test init=/bin/shell")
        },
        // Stage 11: root on a USB stick behind xHCI, typing on a USB
        // keyboard (QEMU sends monitor keystrokes to the newest keyboard).
        Scenario {
            bus: DiskBus::Usb,
            usb_keyboard: true,
            steps: vec![
                Expect(r"^xhci: ", 30),
                Expect(r"^usb-msc: usb0 on slot \d+, \d+ sectors$", 30),
                Expect(r"^usb-hid: keyboard ready$", 30),
                Expect(r"^vfs: mounted ext2 root on usb partition 1 ", 30),
                Expect(r"/ # ", 30),
                Monitor("sendkey e"),
                Monitor("sendkey c"),
                Monitor("sendkey h"),
                Monitor("sendkey o"),
                Monitor("sendkey spc"),
                Monitor("sendkey u"),
                Monitor("sendkey shift-s"),
                Monitor("sendkey b"),
                Monitor("sendkey shift-1"),
                Monitor("sendkey ret"),
                Expect(r"^uSb!$", 10),
                Send("sleep 100"),
                Monitor("sendkey ctrl-c"),
                Expect(r"\^C", 10),
                Send("echo hello > /usb.txt"),
                Send("cat /usb.txt"),
                Expect(r"^hello$", 10),
                Send("rm /usb.txt"),
                Send("ls /bin"),
                Expect(r"^wget$", 10),
            ],
            exit: None,
            forbid: vec![r"command not found", r"user fault", r"xhci: .*failed"],
            ..Scenario::new("usb", "test init=/bin/shell")
        },
        Scenario {
            bus: DiskBus::Usb,
            steps: vec![
                Expect(r"^vfs: mounted ext2 root on usb partition 1 ", 30),
                Expect(r"^ktest: \d+ run, 0 failed$", 120),
            ],
            ..Scenario::new("ktest-usb", "ktest")
        },
        // Stage 12: the desktop. The screen is checked from QEMU
        // screendumps: background, taskbar, windows, console text in the log
        // window, and a clock that ticks.
        Scenario {
            steps: vec![
                Expect(r"^gui: desktop started on \d+x\d+$", 30),
                Expect(r"/ # ", 30),
                Send("echo GUI_MARK"),
                Expect(r"^GUI_MARK$", 10),
                Wait(500),
                Screen(desktop_drawn),
                Wait(1500),
                // The clock (bottom right of the taskbar).
                ScreenChanges(-200, -27, 200, 27),
            ],
            exit: None,
            forbid: vec![r"command not found", r"user fault"],
            ..Scenario::new("desktop", "test init=/bin/shell")
        },
        Scenario {
            smp: 8,
            steps: vec![
                Expect(r"^smp: 8 cpus online$", 30),
                Expect(r"^ktest: \d+ run, 0 failed$", 60),
            ],
            ..Scenario::new("ktest-8cpu", "ktest")
        },
    ]
}

/// The desktop as stage 12 draws it (colors from kernel/src/gui).
fn desktop_drawn(s: &Screenshot) -> Result<(), String> {
    const BACKGROUND_TOP: u32 = 0x1a1b2e;
    const TASKBAR: u32 = 0x181825;
    const ACCENT: u32 = 0x89b4fa;
    const CLOCK: u32 = 0x89dceb;
    const TITLE: u32 = 0x3366cc;
    let (w, h) = (s.width, s.height);
    let expect = |what: &str, got: u32, want: u32| {
        if got == want { Ok(()) } else { Err(format!("{what} is {got:06x}, expected {want:06x}")) }
    };
    expect("background", s.at(2, 2), BACKGROUND_TOP)?;
    expect("taskbar edge", s.at(w / 2, h - 28), ACCENT)?;
    expect("taskbar", s.at(w / 2, h - 3), TASKBAR)?;
    expect("log window title bar", s.at(14, 14), TITLE)?;
    let at_least = |what: &str, n: usize, min: usize| {
        if n >= min { Ok(()) } else { Err(format!("{what}: {n} pixels, expected at least {min}")) }
    };
    at_least("taskbar name", s.count(0, h - 27, 120, 27, ACCENT), 50)?;
    at_least("taskbar clock", s.count(w - 200, h - 27, 200, 27, CLOCK), 50)?;
    // Console output (kernel log and the shell session) in the log window.
    at_least("log window text", s.count(12, 32, 600, 300, CLOCK), 500)?;
    Ok(())
}
