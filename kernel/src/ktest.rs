//! In-kernel test runner. Tests register themselves into the `.ktest` linker
//! section with [`ktest!`]; booting with `ktest` on the command line runs them
//! all and ends the QEMU run via `isa-debug-exit`.
//!
//! Output contract (read by `cargo xtask test`):
//! `ktest: [suite]`, `ktest: FAIL (suite) <expr> at <file>:<line>`, and
//! a final `ktest: <checks> run, <failed> failed`.

use core::sync::atomic::{AtomicUsize, Ordering};

use crate::arch::x86_64::qemu;

pub struct KTest {
    pub suite: &'static str,
    pub name: &'static str,
    pub func: fn(),
}

static CHECKS: AtomicUsize = AtomicUsize::new(0);
static FAILED: AtomicUsize = AtomicUsize::new(0);

/// Registers `fn` as a test in `suite`.
#[macro_export]
macro_rules! ktest {
    ($suite:literal, $name:ident) => {
        const _: () = {
            #[used]
            #[unsafe(link_section = ".ktest")]
            static TEST: $crate::ktest::KTest =
                $crate::ktest::KTest { suite: $suite, name: stringify!($name), func: $name };
        };
    };
}

/// Counts as one check; logs a failure and keeps going.
#[macro_export]
macro_rules! check {
    ($cond:expr) => {
        $crate::ktest::record($cond, stringify!($cond), file!(), line!())
    };
    ($cond:expr, $($msg:tt)+) => {
        if !$crate::ktest::record($cond, stringify!($cond), file!(), line!()) {
            $crate::kprintln!("ktest:   {}", format_args!($($msg)+));
        }
    };
}

/// `check!(a == b)` that also prints both values on failure.
#[macro_export]
macro_rules! check_eq {
    ($a:expr, $b:expr) => {
        match (&$a, &$b) {
            (a, b) => {
                if !$crate::ktest::record(a == b, stringify!($a == $b), file!(), line!()) {
                    $crate::kprintln!("ktest:   left = {:?}, right = {:?}", a, b);
                }
            }
        }
    };
    ($a:expr, $b:expr, $($msg:tt)+) => {
        match (&$a, &$b) {
            (a, b) => {
                if !$crate::ktest::record(a == b, stringify!($a == $b), file!(), line!()) {
                    $crate::kprintln!("ktest:   left = {:?}, right = {:?}: {}", a, b, format_args!($($msg)+));
                }
            }
        }
    };
}

#[doc(hidden)]
pub fn record(ok: bool, expr: &str, file: &str, line: u32) -> bool {
    CHECKS.fetch_add(1, Ordering::Relaxed);
    if !ok {
        FAILED.fetch_add(1, Ordering::Relaxed);
        crate::kprintln!("ktest: FAIL {expr} at {file}:{line}");
    }
    ok
}

fn tests() -> &'static [KTest] {
    unsafe extern "C" {
        static __ktest_start: u8;
        static __ktest_end: u8;
    }
    // SAFETY: the linker script brackets the `.ktest` section, which only
    // contains `KTest` statics emitted by `ktest!` (8-byte aligned, packed).
    unsafe {
        let start = (&raw const __ktest_start).cast::<KTest>();
        let end = (&raw const __ktest_end).cast::<KTest>();
        core::slice::from_raw_parts(start, end.offset_from(start) as usize)
    }
}

/// Runs every registered test and exits QEMU with the result.
pub fn run_all() -> ! {
    let mut suite = "";
    for t in tests() {
        if t.suite != suite {
            suite = t.suite;
            crate::kprintln!("ktest: [{suite}]");
        }
        // Dead threads are reaped as soon as they leave their CPU: one still
        // waiting a second later means the reaper missed a wakeup.
        record(crate::sched::quiesce(), "dead threads reaped before the test", t.name, 0);
        (t.func)();
    }
    let (run, failed) = (CHECKS.load(Ordering::Relaxed), FAILED.load(Ordering::Relaxed));
    crate::kprintln!("ktest: {run} run, {failed} failed");
    qemu::exit(if failed == 0 { qemu::ExitCode::Success } else { qemu::ExitCode::Failure })
}
