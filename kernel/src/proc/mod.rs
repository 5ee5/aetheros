//! User processes: one address space and one ring-3 thread each, created
//! posix_spawn-style from an ELF image (there is no fork), as in the
//! reference.
//!
//! Lifetime: the process table holds an `Arc<Process>` until the parent
//! collects the exit status with `waitpid` (or at once if nobody can: no
//! parent, or the parent is gone). The thread holds another one; it is
//! dropped by the reaper once the thread is off its CPU, so the address
//! space (freed in `Drop`) is never in use when it goes away.

pub mod cred;
pub mod elf;
pub mod fd;
pub mod pipe;

use alloc::collections::BTreeMap;
use alloc::string::String;
use alloc::sync::{Arc, Weak};
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicI32, AtomicU32, Ordering};

use crate::arch::x86_64::gdt::{KERNEL_CS, KERNEL_DS};
use crate::arch::x86_64::interrupts::TrapFrame;
use crate::mem::addr::{PAGE_SIZE, Page, VirtAddr};
use crate::mem::pmm;
use crate::mem::vmm::{self, AddressSpace, PageFlags};
use crate::sched::thread::Thread;
use crate::sched::{self, WaitQueue};
use crate::sync::IrqSpinLock;
use crate::syscall::Errno;
use cred::Cred;
use fd::FdTable;

/// Exclusive top of the user stack (the end of the lower half).
pub const USER_STACK_TOP: u64 = 0x0000_8000_0000_0000;
pub const USER_STACK_PAGES: u64 = 4;
pub const USER_STACK_BASE: u64 = USER_STACK_TOP - USER_STACK_PAGES * PAGE_SIZE;
/// Exit status of a killed process (128 + SIGINT, as the reference).
pub const KILLED_STATUS: i32 = 130;
pub const MAX_ARGS: usize = 16;
pub const MAX_ARG_LEN: usize = 255;

pub struct Process {
    pub pid: u32,
    /// 0 when spawned by the kernel or orphaned.
    pub ppid: AtomicU32,
    pub name: String,
    pub cred: IrqSpinLock<Cred>,
    pub cwd: IrqSpinLock<String>,
    pub fds: IrqSpinLock<FdTable>,
    space: Option<AddressSpace>,
    thread: IrqSpinLock<Weak<Thread>>,
    exited: AtomicBool,
    status: AtomicI32,
    exit_wq: WaitQueue,
    /// Blocked in waitpid / reading the console: such a process is not the
    /// console's foreground job, so Ctrl+C is not meant for it.
    pub in_waitpid: AtomicBool,
    pub in_console_read: AtomicBool,
}

/// Why a process is asked to die. Both end it with status 130 (the
/// reference's 128 + SIGINT); there is no user-visible signal API.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Signal {
    /// Ctrl+C from the console.
    Int,
    /// kill(2).
    Kill,
}

/// Woken whenever a process exits or Ctrl+C arrives: every `waitpid`
/// waits here.
static CHILD_EVENTS: WaitQueue = WaitQueue::new();

/// Called by the console input path when a Ctrl+C byte arrives.
pub fn console_interrupt() {
    CHILD_EVENTS.wake_all();
}

impl Process {
    pub fn has_exited(&self) -> bool {
        self.exited.load(Ordering::Acquire)
    }

    pub fn exit_status(&self) -> Option<i32> {
        self.has_exited().then(|| self.status.load(Ordering::Relaxed))
    }

    /// Blocks until the process has exited; `Err` if we are killed first.
    pub fn wait(&self) -> Result<i32, sched::Interrupted> {
        self.exit_wq.wait_until_interruptible(|| self.has_exited())?;
        Ok(self.status.load(Ordering::Relaxed))
    }

    /// Asks the process to die. It goes at its next return to user mode
    /// (or from an interruptible wait).
    pub fn kill(&self, sig: Signal) {
        log::debug!("proc: pid {} gets {sig:?}", self.pid);
        if let Some(t) = self.thread.lock().upgrade() {
            t.kill();
        }
    }

    /// The console's foreground job: neither waiting for a child nor
    /// reading the console itself.
    fn is_foreground(&self) -> bool {
        !self.in_waitpid.load(Ordering::Acquire) && !self.in_console_read.load(Ordering::Acquire)
    }

    fn root(&self) -> u64 {
        self.space.as_ref().unwrap().root().addr().as_u64()
    }
}

impl Drop for Process {
    fn drop(&mut self) {
        if let Some(space) = self.space.take() {
            space.destroy_user();
        }
    }
}

static TABLE: IrqSpinLock<BTreeMap<u32, Arc<Process>>> = IrqSpinLock::new(BTreeMap::new());
static NEXT_PID: AtomicU32 = AtomicU32::new(1);

pub fn find(pid: u32) -> Option<Arc<Process>> {
    TABLE.lock().get(&pid).cloned()
}

/// The process of the running thread, if it is a user thread.
pub fn current() -> Option<Arc<Process>> {
    sched::current().process.clone()
}

/// Live (not yet exited) processes, by pid.
pub fn list() -> Vec<Arc<Process>> {
    TABLE.lock().values().filter(|p| !p.has_exited()).cloned().collect()
}

/// Builds the initial user stack: `argc, argv[0..argc], NULL` at the
/// returned SP, the strings above it (the reference layout; no envp/auxv).
fn build_stack(space: &AddressSpace, argv: &[&str]) -> u64 {
    let top = USER_STACK_TOP - 16;
    let mut sp = top;
    let mut ptrs = [0u64; MAX_ARGS];
    let mut strings: Vec<(u64, &str)> = Vec::new();
    for (i, a) in argv.iter().enumerate().rev() {
        sp = (sp - a.len() as u64 - 1) & !7;
        ptrs[i] = sp;
        strings.push((sp, a));
    }
    sp &= !0xf;
    let words = argv.len() + 2;
    sp -= 8 * words as u64;
    let mut table: Vec<u8> = Vec::with_capacity(8 * words);
    table.extend_from_slice(&(argv.len() as u64).to_le_bytes());
    for p in &ptrs[..argv.len()] {
        table.extend_from_slice(&p.to_le_bytes());
    }
    table.extend_from_slice(&0u64.to_le_bytes());
    elf::write(space, sp, &table);
    for (at, s) in strings {
        elf::write(space, at, s.as_bytes());
        elf::write(space, at + s.len() as u64, &[0]);
    }
    sp
}

/// A process that is fully built but not yet running: the caller sets
/// credentials, descriptors etc. first, then calls [`Prepared::start`].
pub struct Prepared {
    pub process: Arc<Process>,
    thread: Arc<Thread>,
}

impl Prepared {
    pub fn start(self) -> Arc<Process> {
        TABLE.lock().insert(self.process.pid, self.process.clone());
        sched::start(self.thread);
        self.process
    }
}

/// Creates a process from an ELF image and starts it.
pub fn spawn(image: &[u8], argv: &[&str]) -> Result<Arc<Process>, Errno> {
    Ok(prepare(image, argv, None)?.start())
}

/// Builds a process from an ELF image. It inherits the caller's
/// credentials and working directory; `name` defaults to the basename of
/// `argv[0]`.
pub fn prepare(image: &[u8], argv: &[&str], name: Option<&str>) -> Result<Prepared, Errno> {
    if argv.len() > MAX_ARGS || argv.iter().any(|a| a.len() > MAX_ARG_LEN) {
        return Err(Errno::E2BIG);
    }
    let mut space = vmm::with_kernel(|k| AddressSpace::new_user(k)).map_err(|_| Errno::ENOMEM)?;
    let setup = |space: &mut AddressSpace| -> Result<(u64, u64), Errno> {
        let entry = elf::load(space, image)?;
        for i in 0..USER_STACK_PAGES {
            let page = Page::new(VirtAddr::new(USER_STACK_BASE + i * PAGE_SIZE));
            let frame = pmm::alloc_zeroed().ok_or(Errno::ENOMEM)?;
            let flags = PageFlags::USER | PageFlags::WRITABLE | PageFlags::NO_EXECUTE;
            if space.map(page, frame, flags).is_err() {
                pmm::free(frame);
                return Err(Errno::ENOMEM);
            }
        }
        Ok((entry, build_stack(space, argv)))
    };
    let (entry, sp) = match setup(&mut space) {
        Ok(v) => v,
        Err(e) => {
            space.destroy_user();
            return Err(e);
        }
    };
    let name =
        name.or_else(|| argv.first().map(|a| a.rsplit('/').next().unwrap_or(a))).unwrap_or("?");
    let name: String = name.chars().take(31).collect();
    let parent = current();
    let proc = Arc::new(Process {
        pid: NEXT_PID.fetch_add(1, Ordering::Relaxed),
        ppid: AtomicU32::new(parent.as_ref().map_or(0, |p| p.pid)),
        name: name.clone(),
        cred: IrqSpinLock::new(parent.as_ref().map_or(Cred::ROOT, |p| *p.cred.lock())),
        cwd: IrqSpinLock::new(
            parent.as_ref().map_or_else(|| String::from("/"), |p| p.cwd.lock().clone()),
        ),
        fds: IrqSpinLock::new(FdTable::new()),
        space: Some(space),
        thread: IrqSpinLock::new(Weak::new()),
        exited: AtomicBool::new(false),
        status: AtomicI32::new(0),
        exit_wq: WaitQueue::new(),
        in_waitpid: AtomicBool::new(false),
        in_console_read: AtomicBool::new(false),
    });
    let thread =
        Thread::new_user(&name, proc.clone(), proc.root(), entry, sp).ok_or(Errno::ENOMEM)?;
    *proc.thread.lock() = Arc::downgrade(&thread);
    Ok(Prepared { process: proc, thread })
}

/// Ends the calling process with `status` (low 8 bits kept, as the
/// reference).
pub fn exit(status: i32) -> ! {
    let me = current().expect("proc::exit from a kernel thread");
    // Close every descriptor first: pipe peers see EOF right away.
    let open = me.fds.lock().clear();
    drop(open);
    me.status.store(status, Ordering::Relaxed);
    me.exited.store(true, Ordering::Release);
    me.exit_wq.wake_all();
    CHILD_EVENTS.wake_all();
    let mut freed = Vec::new();
    {
        let mut table = TABLE.lock();
        // Our zombies can never be collected now; live children self-reap.
        let children: Vec<u32> = table
            .values()
            .filter(|c| c.ppid.load(Ordering::Relaxed) == me.pid && c.pid != me.pid)
            .map(|c| c.pid)
            .collect();
        for pid in children {
            if table[&pid].has_exited() {
                freed.extend(table.remove(&pid));
            } else {
                table[&pid].ppid.store(0, Ordering::Relaxed);
            }
        }
        // Nobody can waitpid us: drop our own entry.
        let ppid = me.ppid.load(Ordering::Relaxed);
        if ppid == 0 || !table.contains_key(&ppid) {
            freed.extend(table.remove(&me.pid));
        }
    }
    drop(freed); // outside the table lock: frees address spaces
    drop(me);
    sched::exit()
}

/// `waitpid`: collects the exit status of a child. While it waits, a
/// Ctrl+C on the console kills the child if the child is the foreground
/// job (the reference's rule), and "^C" is echoed.
pub fn waitpid(pid: u32, nohang: bool) -> Result<Option<i32>, Errno> {
    let me = current().ok_or(Errno::ECHILD)?;
    let target = find(pid).ok_or(Errno::ECHILD)?;
    if target.ppid.load(Ordering::Relaxed) != me.pid {
        return Err(Errno::ECHILD);
    }
    if nohang && !target.has_exited() {
        return Ok(None);
    }
    me.in_waitpid.store(true, Ordering::Release);
    let ctrl_c = || target.is_foreground() && crate::console::input::peek() == Some(0x03);
    let result = loop {
        let woke = CHILD_EVENTS.wait_until_interruptible(|| target.has_exited() || ctrl_c());
        if woke.is_err() {
            break Err(Errno::EINTR);
        }
        if target.has_exited() {
            break Ok(());
        }
        if ctrl_c() && crate::console::input::pop_if(0x03) {
            target.kill(Signal::Int);
            crate::console::write_bytes(b"^C\n");
        }
    };
    me.in_waitpid.store(false, Ordering::Release);
    result?;
    let status = target.status.load(Ordering::Relaxed);
    let removed = TABLE.lock().remove(&pid);
    drop(removed);
    Ok(Some(status))
}

/// Kernel-side wait for a process the kernel spawned (ppid 0).
pub fn wait_kernel(p: &Process) -> i32 {
    p.exit_wq.wait_until(|| p.has_exited());
    p.status.load(Ordering::Relaxed)
}

// ------------------------------------------------------- dying from traps

/// Where a killed user thread resumes, in ring 0 on its own kernel stack.
extern "sysv64" fn killed_entry() -> ! {
    exit(KILLED_STATUS)
}

/// Turns an interrupt return to user mode into a call of [`killed_entry`].
/// The frame sits at the top of the thread's kernel stack; the new kernel
/// RSP is just below it.
fn redirect_to_exit(f: &mut TrapFrame) {
    let frame_addr = f as *mut TrapFrame as u64;
    f.rip = killed_entry as *const () as u64;
    f.cs = KERNEL_CS as u64;
    f.ss = KERNEL_DS as u64;
    f.rsp = (frame_addr & !0xf) - 8;
    f.rflags = 0x202;
}

/// Called with every frame about to return to ring 3: a thread with a
/// pending kill exits instead.
pub fn check_kill(f: &mut TrapFrame) {
    let t = sched::current();
    if t.process.is_some() && t.kill_pending() {
        redirect_to_exit(f);
    }
}

/// A CPU exception in ring 3: report it and kill the process (the kernel
/// keeps running).
pub fn user_fault(f: &mut TrapFrame, what: &str, cr2: u64) {
    let p = current();
    let (pid, name) = p.as_ref().map_or((0, "?"), |p| (p.pid, p.name.as_str()));
    log::warn!(
        "user fault: {what} at rip={:#x} cr2={cr2:#x} err={:#x} in pid {pid} ({name}); killed",
        f.rip,
        f.error_code
    );
    if p.is_none() {
        panic!("user-mode exception without a process");
    }
    redirect_to_exit(f);
}
