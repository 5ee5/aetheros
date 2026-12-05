//! User programs embedded in the kernel image (the reference embedded
//! `hello` and the shell the same way, as a fallback before the root file
//! system is up) and the ring-3 smoke test.

use alloc::vec::Vec;

use crate::fs::vfs::Ctx;
use crate::proc;

include!(concat!(env!("OUT_DIR"), "/user_blobs.rs"));

/// An embedded program by name, if this build has it.
pub fn embedded(name: &str) -> Option<&'static [u8]> {
    BLOBS.iter().find(|(n, b)| *n == name && !b.is_empty()).map(|(_, b)| *b)
}

fn run(argv: &[&str]) -> Option<i32> {
    let Some(image) = embedded(argv[0]) else {
        log::warn!("init: {} not embedded (run `cargo xtask userland`)", argv[0]);
        return None;
    };
    match proc::spawn(image, argv) {
        Ok(p) => Some(proc::wait_kernel(&p)),
        Err(e) => {
            log::warn!("init: spawning {} failed: {e:?}", argv[0]);
            None
        }
    }
}

/// `userspace` on the command line: runs the embedded programs in ring 3
/// and reports their exit status, then checks that processes leak nothing.
pub fn smoke() {
    let cases: &[&[&str]] = &[
        &["hello"],
        &["usertest", "two words", "x"],
        &["usertest", "fault"],
        &["usertest", "kernel-read"],
        &["usertest", "privileged"],
    ];
    for argv in cases {
        if let Some(status) = run(argv) {
            log::info!("init: `{}` exited with status {status}", argv.join(" "));
        }
    }

    // A process spinning in ring 3 (never entering the kernel) dies at its
    // next timer interrupt.
    if let Some(p) = embedded("usertest").and_then(|i| proc::spawn(i, &["usertest", "spin"]).ok()) {
        crate::sched::sleep_ms(100).unwrap();
        p.kill(proc::Signal::Kill);
        log::info!("init: `usertest spin` killed, status {}", proc::wait_kernel(&p));
    }

    // Leak check: the second batch must not consume any frames. The first
    // one warms the heap and the kernel stack slots.
    let free = || {
        // Let the reaper free the threads (and with them the processes).
        crate::sched::sleep_ms(30).unwrap();
        crate::mem::pmm::stats().1
    };
    let batch = || {
        let ps: Vec<_> = (0..8)
            .filter_map(|_| proc::spawn(embedded("usertest")?, &["usertest", "quiet"]).ok())
            .collect();
        ps.iter().all(|p| proc::wait_kernel(p) == 0)
    };
    let ok1 = batch();
    let before = free();
    let ok2 = batch();
    let after = free();
    if ok1 && ok2 && before == after {
        log::info!("init: 16 processes, no frames leaked");
    } else {
        log::warn!("init: leak check failed: ok {ok1}/{ok2}, free frames {before} -> {after}");
    }
}

/// Starts the first user process: `init=<path>` from the command line,
/// else /bin/login, else the embedded shell. A watcher thread reports its
/// exit (and ends a `test` run there).
pub fn start_init(path: Option<&str>) {
    let path = path.unwrap_or("/bin/login");
    let started = match crate::syscall::prepare_path(&Ctx::kernel(), path, &[path]) {
        Ok(p) => Some(p.start()),
        Err(_) => {
            log::info!("kernel: {path} not found, using embedded shell");
            embedded("shell").and_then(|img| proc::spawn(img, &["shell"]).ok())
        }
    };
    let Some(init) = started else {
        log::warn!("kernel: no init program");
        return;
    };
    crate::sched::spawn("init-watch", move || {
        let status = proc::wait_kernel(&init);
        log::info!("init: {} (pid {}) exited with status {status}", init.name, init.pid);
        if crate::boot::cmdline_flag("test") {
            crate::arch::x86_64::qemu::exit(crate::arch::x86_64::qemu::ExitCode::Success);
        }
    });
}
