//! The smoke-test scenarios run by `cargo xtask test`, one group per stage.
//! Every stage keeps all earlier scenarios.

use crate::scenario::{Scenario, Step::*};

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
        // In-kernel unit tests.
        Scenario {
            steps: vec![Expect(r"^ktest: \d+ run, 0 failed$", 60)],
            ..Scenario::new("ktest", "ktest")
        },
    ]
}
