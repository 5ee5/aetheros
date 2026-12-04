#include "sched/sched.h"

#include <stddef.h>
#include <stdint.h>

#include "arch/x86_64/apic.h"
#include "proc/process.h"
#include "arch/x86_64/cpu.h"
#include "arch/x86_64/idt.h"
#include "arch/x86_64/tss.h"
#include "core/panic.h"
#include "core/serial.h"
#include "mem/heap.h"
#include "mem/vmm.h"
#include "sched/thread.h"
#include "sync/spinlock.h"

#define MAX_CPUS 64

/* Declared in sched_asm.asm. */
extern void apic_timer_isr(void);
extern void sched_yield_isr(void);
extern void sched_idle_loop(void);

/* ---- Run queue --------------------------------------------------------- */

static spinlock_t rq_lock = SPINLOCK_INIT;
static struct thread *rq_head;
static struct thread *rq_tail;
/* Entries currently queued, so rq_take can bound how far it rotates. */
static uint32_t rq_len;

/* Timer interrupts taken, summed across CPUs — so still not a wall clock, since
   every CPU contributes its own.  Voluntary yields no longer inflate it (they come
   in on a separate vector), but sleep deadlines use the TSC regardless. */
static volatile uint64_t g_ticks;
static struct thread *sleep_head;  /* protected by rq_lock */

/* Threads killed while off-CPU, waiting to be freed by the next tick.  A thread
   that dies while running is handled by reap_pending[cpu] instead: it is still
   executing on its own stack, so it cannot be freed until it has switched off.
   Protected by rq_lock. */
static struct thread *zombie_head;

/* Unlink t from the sleep list if it is on it.  Returns true if it was — the
   caller then knows the thread was blocked in sched_sleep_ms and is therefore on
   no other queue, which is what makes it safe to free.  Caller holds rq_lock. */
static bool sleep_unlink_locked(struct thread *t)
{
	for (struct thread **sp = &sleep_head; *sp; sp = &(*sp)->sleep_next) {
		if (*sp == t) {
			*sp = t->sleep_next;
			t->sleep_next = NULL;
			return true;
		}
	}
	return false;
}

static void rq_add(struct thread *t)
{
	rq_len++;
	t->run_next = NULL;
	if (rq_tail) {
		rq_tail->run_next = t;
	} else {
		rq_head = t;
	}
	rq_tail = t;
}

/* Take the first runnable thread that is not still switching off some *other*
   CPU.  A thread stays on_cpu until that CPU's sched_finish_switch runs, a
   window of a few instructions; rotating it to the back is cheaper than
   spinning, and the caller falls back to the idle thread if every entry is
   busy.

   `self` is the thread this CPU is switching away from.  It was just requeued
   and still has on_cpu set, but picking it is safe -- schedule() then leaves the
   stack untouched, because there is no switch at all when next == cur.  Without
   this exception a single runnable thread would skip itself and drop to idle on
   every tick. */
static struct thread *rq_take(struct thread *self)
{
	uint32_t scanned = 0;
	uint32_t queued  = rq_len;

	while (rq_head != NULL && scanned < queued) {
		struct thread *t = rq_head;
		rq_head = t->run_next;
		if (rq_head == NULL) {
			rq_tail = NULL;
		}
		t->run_next = NULL;
		rq_len--;

		if (!t->on_cpu || t == self) {
			return t;
		}
		/* Still on another CPU's stack: put it back and try the next. */
		rq_add(t);
		scanned++;
	}
	return NULL;
}

/* ---- Per-CPU state ----------------------------------------------------- */

/* The thread this CPU switched away from on its last pass through schedule(),
   whose on_cpu flag may only be cleared once we are genuinely off its stack.
   See sched_finish_switch. */
static struct thread *prev_off_cpu[MAX_CPUS];

static struct thread *cpu_current[MAX_CPUS];
static struct thread *cpu_idle[MAX_CPUS];

/* Dead thread waiting to be freed on the next tick (we can't free a thread's
   kstack while still running on it; deferring one tick ensures we've switched). */
static struct thread *reap_pending[MAX_CPUS];

/* The executing CPU's LAPIC ID, validated as a per-CPU array index.  smp_init
   refuses to start an AP whose LAPIC ID is >= MAX_CPUS and sched_init rejects
   such a BSP, so an out-of-range ID reaching here is a bug rather than normal
   topology — fail loudly instead of corrupting memory past the arrays. */
static uint32_t current_cpu_id(void)
{
	uint32_t id = lapic_id();
	if (id >= MAX_CPUS) {
		panic("sched: LAPIC ID exceeds MAX_CPUS");
	}
	return id;
}

/* ---- Public API -------------------------------------------------------- */

void sched_init(void)
{
	/* Install the APIC timer ISR, and the voluntary-yield entry point on its own
	   vector so a yield is not mistaken for a delivered interrupt. */
	idt_install_gate(APIC_TIMER_VECTOR, apic_timer_isr, 0);
	idt_install_gate(SCHED_YIELD_VECTOR, sched_yield_isr, 0);

	/* Register the BSP as thread 0. */
	struct thread *bsp = thread_create_current();
	uint32_t cpu = current_cpu_id();
	cpu_current[cpu] = bsp;
	bsp->on_cpu = true;

	/* Create the BSP idle thread (not added to run queue). */
	cpu_idle[cpu] = thread_create_idle();

	/* Set up per-CPU GS-base data for SYSCALL/SYSRET. */
	cpu_local_init(cpu);

	/* tss_init ran before the LAPIC was mapped, so it could not record which
	   CPU owns slot 0.  Do it now: tss_set_rsp0 looks the running CPU up in
	   this mapping, and it must be in place before any user thread is
	   dispatched. */
	tss_bind_current(0);

	serial_write("sched: init cpu=");
	serial_write_dec(cpu);
	serial_write(" bsp_tid=");
	serial_write_dec(bsp->tid);
	serial_write("\n");
}

/* rq_lock is IRQ-safe: sched_tick takes it from the APIC timer ISR, so a thread
   preempted while holding it would deadlock the ISR on the same CPU. */
void sched_add(struct thread *t)
{
	uint64_t f = spinlock_acquire_irqsave(&rq_lock);
	rq_add(t);
	spinlock_release_irqrestore(&rq_lock, f);
}

struct thread *sched_current(void)
{
	/* Interrupts must be off across the two steps.  Reading the LAPIC ID and
	   then indexing cpu_current[] with it is not atomic: a timer tick between
	   them can move this thread to another CPU, and the load then returns
	   whichever thread now runs on the CPU we left.  Callers acted on that
	   stranger as if it were themselves — sys_exit skipped its own teardown,
	   marked the other thread DEAD and then sat in its final hlt loop still
	   RUNNING, so the parent's waitpid never returned.  The answer itself does
	   not go stale once we have it: a thread stays the same thread wherever it
	   runs next. */
	uint64_t f;
	__asm__ volatile("pushfq; pop %0; cli" : "=r"(f) : : "memory");
	struct thread *t = cpu_current[current_cpu_id()];
	__asm__ volatile("push %0; popfq" : : "r"(f) : "memory", "cc");
	return t;
}

struct process *sched_current_process(void)
{
	struct thread *t = sched_current();
	if (!t) return NULL;
	return (struct process *)t->process;
}

bool sched_wake(struct thread *t)
{
	/* Wait until the thread has left its CPU before making it runnable.  A
	   thread blocks by setting BLOCKED, dropping its lock, then yielding via
	   int $SCHED_YIELD_VECTOR; a waker on another CPU can run in that window.  Enqueuing the
	   thread before it has saved its context would let a third CPU resume it on
	   its still-live stack.  sched_tick clears on_cpu once the context is saved;
	   callers only wake already-blocked threads, so this spins briefly. */
	while (t->on_cpu) {
		__asm__ volatile("pause" ::: "memory");
	}
	uint64_t f = spinlock_acquire_irqsave(&rq_lock);
	/* Only a BLOCKED thread may be made runnable, and this is the single place
	   that decides it.  Two cases the old unconditional store got wrong:
	   THREAD_DEAD is terminal, so a killed thread must never be resurrected by
	   a mutex_unlock or an exit notification that still holds a pointer to it;
	   and a thread already READY (woken by another source — a wait queue and a
	   sleep deadline can both fire) must not be enqueued a second time. */
	bool woke = false;
	if (t->state == THREAD_BLOCKED) {
		sleep_unlink_locked(t);
		t->state = THREAD_READY;
		rq_add(t);
		woke = true;
	}
	spinlock_release_irqrestore(&rq_lock, f);
	/* Reported so a caller that must not lose the wakeup -- mutex_unlock, which
	   has already released the lock -- can try the next waiter rather than
	   assume this one took it. */
	return woke;
}

/* Terminate a thread that may be blocked, sleeping, or running on another CPU.
   Taking rq_lock (rather than storing THREAD_DEAD from thread context, as
   process_kill used to) means this cannot race a state transition in sched_tick,
   and lets us pull a sleeper off the sleep list in the same breath — otherwise
   the deadline would later fire and hand the corpse back to the run queue. */
bool sched_kill(struct thread *t)
{
	if (!t) return true;
	uint64_t f = spinlock_acquire_irqsave(&rq_lock);
	if (t->state == THREAD_DEAD) {
		spinlock_release_irqrestore(&rq_lock, f);
		return true;
	}
	/* Never kill a thread that holds a kernel lock.  Stopping it dead left the
	   lock held forever — a victim killed inside the VFS wedged the filesystem for
	   every other process — and releasing the lock on its behalf would be worse,
	   publishing whatever half-finished state the operation was in.  Instead flag
	   it: the syscall runs to completion, releases everything, and the thread dies
	   on the way out (see syscall_dispatch). */
	/* The same goes for a user thread that is anywhere inside the kernel, whether
	   or not it holds a mutex at this instant.  locks_held is a snapshot: a
	   thread running a syscall on another CPU keeps executing after we mark it
	   DEAD, until its next timer tick, and in that window it can take vfs_lock
	   (or be between `m->locked = true` and `locks_held++` in mutex_lock) and
	   then be reaped holding it.  The same thread preempted mid-syscall is READY
	   and may hold a plain spinlock, which locks_held does not count at all.
	   in_kernel is set and cleared under rq_lock (sched_enter_kernel /
	   sched_leave_kernel), so the test here cannot race the thread crossing the
	   boundary. */
	if (t->locks_held > 0 || t->in_kernel) {
		t->kill_pending = true;
		/* If it is asleep, or on its way into sched_sleep_ms, expire the sleep
		   so it gets back to the kernel exit promptly instead of serving out
		   the full duration.  The sleeper loop does the wake on the next tick,
		   once the thread is off its CPU.  A thread blocked on a mutex is not
		   on the sleep list and simply waits for the unlock. */
		if (t->state == THREAD_BLOCKED) {
			t->sleep_deadline = 0;
		}
		spinlock_release_irqrestore(&rq_lock, f);
		serial_write("sched: kill deferred to syscall return\n");
		return false;
	}
	bool was_sleeping = sleep_unlink_locked(t);
	bool blocked      = (t->state == THREAD_BLOCKED);
	t->state = THREAD_DEAD;
	/* Free it here only if it was purely asleep, i.e. on the sleep list and on no
	   wait queue: nothing else then holds a pointer to it.  A thread linked in a
	   mutex or process wait queue (via wait_next) stays allocated and simply never
	   runs again — sched_wake refuses a DEAD thread, so whoever pops it later just
	   drops it.  Freeing it instead would leave that queue pointing into freed
	   memory.  The struct and its 64 KiB stack leak: a bounded, deliberate cost
	   next to the use-after-free the old code produced.  A RUNNING or READY thread
	   is reaped by sched_tick, which already handles both. */
	if (was_sleeping && !t->on_waitq && !t->on_cpu) {
		t->sleep_next = zombie_head;
		zombie_head   = t;
	} else if (blocked) {
		serial_write("sched: killed a thread blocked in a wait queue; "
		             "struct and stack leaked\n");
	}
	spinlock_release_irqrestore(&rq_lock, f);
	return true;
}

struct thread *sched_enter_kernel(void)
{
	uint64_t f = spinlock_acquire_irqsave(&rq_lock);
	/* Looked up with interrupts off, so the thread cannot migrate between
	   reading the CPU id and indexing with it. */
	struct thread *t = cpu_current[current_cpu_id()];
	if (t->state == THREAD_DEAD) {
		/* Killed while in user mode on this CPU, and it got here before the
		   next timer tick could reap it.  Its process has been or is being
		   torn down by the killer, so it must not run a single kernel path.
		   Leave interrupts off and yield: schedule() sees DEAD, queues the
		   thread for the reaper and never resumes it. */
		spinlock_release(&rq_lock);
		for (;;) {
			SCHED_YIELD();
		}
	}
	t->in_kernel = true;
	spinlock_release_irqrestore(&rq_lock, f);
	return t;
}

bool sched_leave_kernel(struct thread *t)
{
	uint64_t f = spinlock_acquire_irqsave(&rq_lock);
	/* Test-and-clear under the lock sched_kill decides under: a kill either
	   sees in_kernel and is noticed here, or arrives after the clear and takes
	   the thread in user mode.  It cannot fall between the two and be lost. */
	bool killed = t->kill_pending;
	if (!killed) {
		t->in_kernel = false;
	}
	spinlock_release_irqrestore(&rq_lock, f);
	return killed;
}

bool sched_kill_pending(void)
{
	/* Unlocked read: the flag is only ever set, and a caller that misses a kill
	   landing this instant sees it on its next pass or at the kernel exit. */
	struct thread *t = sched_current();
	return t != NULL && t->kill_pending;
}

/* Shared body of both scheduler entry points.  from_timer distinguishes a real
   APIC timer interrupt from a voluntary `int $SCHED_YIELD_VECTOR`: only the former
   advances the tick count and owes the LAPIC an end-of-interrupt. */
static uint64_t schedule(uint64_t old_rsp, bool from_timer)
{
	uint32_t cpu = current_cpu_id();

	/* Free any thread that died during the previous tick.  We deferred this
	   because we couldn't kfree a stack while still running on it. */
	if (reap_pending[cpu] != NULL) {
		struct thread *dead = reap_pending[cpu];
		reap_pending[cpu] = NULL;
		/* Tear down the user address space here rather than in sys_exit:
		   by now CR3 has been switched to another thread, so the dead
		   thread's PML4 and page tables are no longer the active CR3 and
		   are safe to free.  Covers exit, kill, and segfault uniformly. */
		if (dead->is_user && dead->cr3 != 0) {
			vmm_space_destroy(dead->cr3);
			dead->cr3 = 0;
		}
		/* The process struct is *not* touched here: t->process may already
		   have been freed by a parent's waitpid, and reading it to decide
		   orphan status was a use-after-free.  sys_exit and process_kill now
		   collect an orphan themselves, while the process is still live. */
		kfree(dead->kstack);
		kfree(dead);
	}

	/* Free one thread that was killed while off-CPU (see sched_kill).  One per
	   tick keeps this off the hot path and bounded; the list drains as ticks
	   pass.  Plain acquire: the ISR path already runs with IF clear. */
	{
		spinlock_acquire(&rq_lock);
		struct thread *z = zombie_head;
		if (z != NULL) {
			zombie_head   = z->sleep_next;
			z->sleep_next = NULL;
		}
		spinlock_release(&rq_lock);
		if (z != NULL) {
			if (z->is_user && z->cr3 != 0) {
				vmm_space_destroy(z->cr3);
				z->cr3 = 0;
			}
			kfree(z->kstack);
			kfree(z);
		}
	}

	struct thread *cur = cpu_current[cpu];
	cur->rsp = old_rsp;

	/* Only a real interrupt is acknowledged.  Doing this for a software
	   `int` would retire whatever the LAPIC actually had in service. */
	if (from_timer) {
		lapic_eoi();
	}

	/* Plain acquire: we are on the ISR path, so IF is already clear and the
	   irqsave variant would only add a redundant pushfq/popfq to the hottest
	   path in the kernel.  Every thread-context taker uses the irqsave form. */
	spinlock_acquire(&rq_lock);

	/* Count only real timer interrupts, and wake any sleeper whose deadline has
	   passed on the real clock (a voluntary yield is as good a moment as any). */
	if (from_timer) {
		g_ticks++;
	}
	uint64_t now_tsc = apic_now_tsc();
	struct thread **sp = &sleep_head;
	while (*sp) {
		struct thread *st = *sp;
		if (st->sleep_deadline <= now_tsc) {
			/* A thread whose deadline has already passed may still be running on
			   another CPU.  sched_sleep_ms marks itself BLOCKED and links itself
			   here while it is still executing, and only then yields; a sleep of
			   0 ms — which sys_sleep passes straight through from userspace — is
			   already expired inside that window.  Requeueing it there would
			   dispatch a thread that has not yet saved its context, putting two
			   CPUs on one kernel stack.  Leave it linked and collect it on a
			   later tick, once it has switched off.  sched_wake guards the same
			   hazard by spinning on on_cpu before it enqueues.

			   `st != cur` matters: when the sleeper is the thread that just
			   yielded into this very scheduler, its context is already saved
			   (cur->rsp was written at the top of schedule()), so requeueing it
			   is safe and it simply continues.  Holding that case back would
			   cost every zero-length sleep a full tick of latency. */
			if (st->on_cpu && st != cur && st->state == THREAD_BLOCKED) {
				sp = &st->sleep_next;
				continue;
			}
			*sp = st->sleep_next;
			st->sleep_next = NULL;
			/* Unlink unconditionally, but only a still-BLOCKED thread goes
			   back on the run queue.  A DEAD one was killed while sleeping
			   and must stay dead — re-queueing it used to resurrect a
			   process whose struct the parent's waitpid had already freed,
			   and it resumed user code through a dangling pointer.  A thread
			   already READY was woken by another source and is queued. */
			if (st->state == THREAD_BLOCKED) {
				st->state = THREAD_READY;
				rq_add(st);
			} else if (st->state == THREAD_DEAD && !st->on_cpu) {
				st->sleep_next = zombie_head;
				zombie_head    = st;
			}
		} else {
			sp = &st->sleep_next;
		}
	}

	/* Re-enqueue current thread only if it was preempted while RUNNING. */
	if (cur->state == THREAD_RUNNING && !cur->is_idle) {
		cur->state = THREAD_READY;
		rq_add(cur);
	} else if (cur->state == THREAD_DEAD) {
		/* Don't re-queue; schedule for deferred free next tick. */
		reap_pending[cpu] = cur;
	}

	/* Never dispatch a corpse.  A thread killed while sitting READY in the run
	   queue is still linked here; dispatching it would iretq straight back into
	   a process that has already been torn down.  Drop it and take the next. */
	struct thread *next = rq_take(cur);
	while (next != NULL && next->state == THREAD_DEAD) {
		if (!next->on_cpu) {
			next->sleep_next = zombie_head;
			zombie_head      = next;
		}
		next = rq_take(cur);
	}
	if (next == NULL) {
		next = cpu_idle[cpu];
	}
	next->state      = THREAD_RUNNING;
	/* Do NOT clear cur->on_cpu here.  schedule() is still executing *on cur's
	   kernel stack* -- the switch happens when the assembly stub does
	   `mov rsp, rax` after this returns, and the C epilogue below uses that
	   stack until then.  Publishing cur as no longer on-CPU while another CPU
	   can immediately dequeue and resume it put two CPUs on one kernel stack,
	   which corrupted the frame and double-faulted.  Hand it to
	   sched_finish_switch, which the stub calls once we are off the stack. */
	if (cur != next) {
		prev_off_cpu[cpu] = cur;
	}
	next->on_cpu     = true;
	cpu_current[cpu] = next;

	spinlock_release(&rq_lock);

	/* Swap x87/SSE state.  Only on a real switch: fxsave/fxrstor against the
	   same thread would be pure cost.  Done here, after rq_lock is dropped and
	   before the stub loads the new stack, because both threads' structs are
	   still valid at this point (a dead `cur` is not freed until the next tick).
	   The kernel builds -mgeneral-regs-only so it never clobbers this state
	   itself; user code does, which is what makes the swap necessary. */
	if (cur != next) {
		__asm__ volatile("fxsave64 (%0)" : : "r"(cur->fpu)  : "memory");
		__asm__ volatile("fxrstor64 (%0)" : : "r"(next->fpu) : "memory");
	}

	/* Update TSS rsp0 and CR3 when entering a user thread. */
	if (next->is_user && next->cr3 != 0) {
		tss_set_rsp0(next->kstack_top);
		cpu_local_data[cpu].kernel_rsp = next->kstack_top;
		vmm_space_switch(next->cr3);
	} else {
		vmm_space_switch(vmm_pml4_phys());
	}

	return next->rsp;
}

uint64_t sched_ticks(void)
{
	return g_ticks;
}

uint64_t sched_tick(uint64_t old_rsp)
{
	return schedule(old_rsp, true);
}

uint64_t sched_yield_tick(uint64_t old_rsp)
{
	return schedule(old_rsp, false);
}

void sched_sleep_ms(uint64_t ms)
{
	struct thread *t = sched_current();
	if (!t || t->is_idle) return;

	uint64_t f = spinlock_acquire_irqsave(&rq_lock);
	/* THREAD_DEAD is terminal, and this is one of the two places that used to
	   quietly break that.  A thread killed after it entered this function but
	   before it reached here had its DEAD state overwritten with BLOCKED, so it
	   went on the sleep list, its deadline expired, the sleeper loop promoted it
	   back to READY, and the corpse resumed and ran the code after its sleep.
	   Don't sleep a dead thread: return and let it die at the next reschedule. */
	if (t->state == THREAD_DEAD) {
		spinlock_release_irqrestore(&rq_lock, f);
		SCHED_YIELD();
		return;
	}
	/* A thread with a deferred kill is on its way out and must not park here:
	   sched_kill expires a sleep already in progress, and this is the other half,
	   for a kill that landed just before the thread got to this point.  Checked
	   under rq_lock, so one of the two always catches it. */
	if (t->kill_pending) {
		spinlock_release_irqrestore(&rq_lock, f);
		SCHED_YIELD();
		return;
	}
	/* Deadline on the monotonic clock.  This used to be `g_ticks + ms`, which
	   made every sleep expire early by however many times the scheduler happened
	   to be entered per millisecond — `sleep 30` returned after about 10 s. */
	t->sleep_deadline = apic_now_tsc() + ms * apic_tsc_per_ms();
	t->state          = THREAD_BLOCKED;
	t->sleep_next     = sleep_head;
	sleep_head        = t;
	/* Drop the lock but stay in the irqsave window: the timer must not preempt
	   between marking BLOCKED and yielding, and int $SCHED_YIELD_VECTOR fires with IF clear.
	   The ISR's iretq restores IF=0, so restore the caller's flags after. */
	spinlock_release(&rq_lock);
	SCHED_YIELD();
	__asm__ volatile("push %0; popfq" :: "r"(f) : "memory", "cc");
}

void sched_ap_prepare(uint32_t cpu_id)
{
	if (cpu_id >= MAX_CPUS) {
		return;
	}
	/* Allocate on the BSP before the AP is started so no alloc races with tests. */
	cpu_idle[cpu_id] = thread_create_idle();
}

/* Called by the scheduler assembly stub immediately after `mov rsp, rax`, i.e.
   at the first instant this CPU is provably no longer using the outgoing
   thread's kernel stack.  Only now may that thread be advertised as free for
   another CPU to resume; doing it earlier (inside schedule(), which still runs
   on that very stack) let two CPUs execute on one stack and double-fault. */
void sched_finish_switch(void)
{
	uint32_t cpu = current_cpu_id();
	struct thread *prev = prev_off_cpu[cpu];
	if (prev != NULL) {
		prev_off_cpu[cpu] = NULL;
		__atomic_store_n(&prev->on_cpu, false, __ATOMIC_SEQ_CST);
	}
}

void sched_ap_enter(void)
{
	uint32_t cpu = current_cpu_id();
	/* Idle thread was pre-allocated by the BSP via sched_ap_prepare. */
	struct thread *idle = cpu_idle[cpu];
	if (idle == NULL) {
		/* Fallback: should not happen if smp_init called sched_ap_prepare. */
		idle = thread_create_idle();
		cpu_idle[cpu] = idle;
	}
	cpu_current[cpu] = idle;
	idle->on_cpu = true;

	/* Set up per-CPU GS-base data for SYSCALL/SYSRET. */
	cpu_local_init(cpu);

	serial_write("sched: ap cpu=");
	serial_write_dec(cpu);
	serial_write("\n");
}
