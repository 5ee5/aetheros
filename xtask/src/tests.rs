//! The smoke-test scenarios run by `cargo xtask test`, one group per stage.
//! Every stage keeps all earlier scenarios.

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
        // Stage 7: the reference `hello` and our ABI checks in ring 3.
        Scenario {
            steps: vec![
                Expect(r"^cpu: syscall/sysret ready", 10),
                Expect(r"^Hello from userspace!$", 20),
                Expect(r"^init: `hello` exited with status 0$", 10),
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
        // Same tests on a uniprocessor and on a wider machine.
        Scenario {
            smp: 1,
            steps: vec![
                Expect(r"^smp: 1 cpus online$", 30),
                Expect(r"^ktest: \d+ run, 0 failed$", 60),
            ],
            ..Scenario::new("ktest-1cpu", "ktest")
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
