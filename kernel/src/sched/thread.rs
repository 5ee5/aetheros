//! Kernel threads.

use alloc::boxed::Box;
use alloc::string::String;
use alloc::sync::Arc;
use core::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering};

use core::cell::UnsafeCell;

use super::wait::WaitQueue;
use crate::arch::x86_64::fpu::FpuState;
use crate::arch::x86_64::gdt::{KERNEL_CS, KERNEL_DS, USER_CS, USER_DS};
use crate::arch::x86_64::interrupts::TrapFrame;
use crate::mem::kstack::KernelStack;
use crate::proc::Process;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum State {
    /// In the run queue (or about to be).
    Ready = 0,
    Running = 1,
    /// Waiting for a wakeup (wait queue, sleep, join...).
    Blocked = 2,
    /// Finished. Terminal: nothing ever revives a dead thread.
    Dead = 3,
}

pub struct Thread {
    pub id: u64,
    pub name: String,
    state: AtomicU8,
    /// Executing on some CPU (its stack is live). A thread is never picked
    /// by a second CPU while this is set.
    pub(super) on_cpu: AtomicBool,
    /// Saved stack pointer = address of the TrapFrame to resume from.
    pub(super) saved_rsp: AtomicU64,
    pub(super) kill_pending: AtomicBool,
    /// Sleep deadline in ns (`time::now_ns`), 0 if not sleeping.
    pub(super) sleep_until: AtomicU64,
    pub(super) is_idle: bool,
    /// `None` for the boot thread, which runs on the static boot stack.
    pub(super) kstack: Option<KernelStack>,
    pub(super) exited: WaitQueue,
    /// Owning process (user threads only).
    pub process: Option<Arc<Process>>,
    /// Address space root to load when this thread runs (0 = kernel).
    pub(crate) cr3: AtomicU64,
    /// x87/SSE state of a user thread; only touched by the scheduler on the
    /// CPU switching this thread in or out (IF=0, `on_cpu` protocol).
    pub(super) fpu: Option<UnsafeCell<FpuState>>,
}

// SAFETY: `fpu` is only accessed by the scheduler under the protocol above;
// everything else is atomics or immutable.
unsafe impl Sync for Thread {}

static NEXT_ID: AtomicU64 = AtomicU64::new(1);

type Entry = Box<dyn FnOnce() + Send + 'static>;

impl Thread {
    fn alloc(name: &str, kstack: Option<KernelStack>, is_idle: bool) -> Self {
        Self {
            id: NEXT_ID.fetch_add(1, Ordering::Relaxed),
            name: String::from(name),
            state: AtomicU8::new(State::Ready as u8),
            on_cpu: AtomicBool::new(false),
            saved_rsp: AtomicU64::new(0),
            kill_pending: AtomicBool::new(false),
            sleep_until: AtomicU64::new(0),
            is_idle,
            kstack,
            exited: WaitQueue::new(),
            process: None,
            cr3: AtomicU64::new(0),
            fpu: None,
        }
    }

    /// A ring-3 thread of `process` that starts at `rip` with stack `rsp`.
    /// Not queued: the caller starts it once the process is set up.
    pub fn new_user(
        name: &str,
        process: Arc<Process>,
        cr3: u64,
        rip: u64,
        rsp: u64,
    ) -> Option<Arc<Self>> {
        let stack = KernelStack::new()?;
        let frame_addr = stack.top().as_u64() - core::mem::size_of::<TrapFrame>() as u64;
        let frame = TrapFrame {
            rip,
            cs: USER_CS as u64,
            rflags: 0x202,
            rsp,
            ss: USER_DS as u64,
            ..TrapFrame::default()
        };
        // SAFETY: the frame lies inside the freshly mapped stack.
        unsafe { (frame_addr as *mut TrapFrame).write(frame) };
        let mut t = Self::alloc(name, Some(stack), false);
        t.saved_rsp.store(frame_addr, Ordering::Relaxed);
        t.process = Some(process);
        t.cr3.store(cr3, Ordering::Relaxed);
        t.fpu = Some(UnsafeCell::new(FpuState::new()));
        Some(Arc::new(t))
    }

    pub fn is_user(&self) -> bool {
        self.fpu.is_some()
    }

    /// Wraps the code already running on this CPU (boot stack).
    pub(super) fn adopt_current(name: &str) -> Arc<Self> {
        let t = Self::alloc(name, None, false);
        t.set_state(State::Running);
        t.on_cpu.store(true, Ordering::Relaxed);
        Arc::new(t)
    }

    /// A thread that will start in `entry` once scheduled. The initial
    /// stack holds a TrapFrame that "returns" into [`thread_start`].
    pub(super) fn new(name: &str, is_idle: bool, entry: Entry) -> Option<Arc<Self>> {
        let stack = KernelStack::new()?;
        let top = stack.top().as_u64();
        let frame_addr = top - core::mem::size_of::<TrapFrame>() as u64;
        let frame = TrapFrame {
            rip: thread_start as *const () as u64,
            cs: KERNEL_CS as u64,
            rflags: 0x202, // IF set
            // As if `call`ed: RSP = 8 mod 16 at function entry.
            rsp: top - 8,
            ss: KERNEL_DS as u64,
            rdi: Box::into_raw(Box::new(entry)) as u64,
            ..TrapFrame::default()
        };
        // SAFETY: the frame lies inside the freshly mapped stack.
        unsafe { (frame_addr as *mut TrapFrame).write(frame) };
        let t = Self::alloc(name, Some(stack), is_idle);
        t.saved_rsp.store(frame_addr, Ordering::Relaxed);
        Some(Arc::new(t))
    }

    pub fn state(&self) -> State {
        match self.state.load(Ordering::Acquire) {
            0 => State::Ready,
            1 => State::Running,
            2 => State::Blocked,
            _ => State::Dead,
        }
    }

    /// Only the scheduler changes states, with the run-queue lock held.
    pub(super) fn set_state(&self, s: State) {
        self.state.store(s as u8, Ordering::Release);
    }

    pub fn kernel_stack_top(&self) -> Option<u64> {
        self.kstack.as_ref().map(|s| s.top().as_u64())
    }

    /// Asks the thread to stop: interruptible waits return early and the
    /// thread is expected to wind down at its next check.
    pub fn kill(self: &Arc<Self>) {
        self.kill_pending.store(true, Ordering::Release);
        super::scheduler::interrupt(self);
    }

    pub fn kill_pending(&self) -> bool {
        self.kill_pending.load(Ordering::Acquire)
    }

    /// Blocks until the thread has exited.
    pub fn join(&self) {
        self.exited.wait_until(|| self.state() == State::Dead);
    }
}

/// First code a new thread runs (arrived at via `iretq`).
extern "sysv64" fn thread_start(entry: *mut Entry) -> ! {
    // SAFETY: `Thread::new` leaked exactly this box for us.
    let entry = unsafe { Box::from_raw(entry) };
    entry();
    super::exit()
}
