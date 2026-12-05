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
                Expect(r"^fb: \d+x\d+$", 5),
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
        // In-kernel unit tests.
        Scenario {
            steps: vec![Expect(r"^ktest: \d+ run, 0 failed$", 60)],
            ..Scenario::new("ktest", "ktest")
        },
    ]
}
