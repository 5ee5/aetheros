#ifndef KERNEL_SCHED_THREAD_H
#define KERNEL_SCHED_THREAD_H

#include <stdbool.h>
#include <stdint.h>

typedef void (*thread_fn_t)(void *arg);

typedef enum {
	THREAD_READY   = 0,
	THREAD_RUNNING = 1,
	THREAD_BLOCKED = 2,
	THREAD_DEAD    = 3,
} thread_state_t;

struct thread {
	uint64_t       rsp;        /* saved kernel stack pointer */
	void          *kstack;     /* bottom of stack allocation (NULL for BSP) */
	uint64_t       kstack_size;
	uint64_t       kstack_top; /* = (uint64_t)kstack + kstack_size; for tss rsp0 */
	thread_state_t state;
	uint32_t       tid;
	bool           is_idle;    /* never add to run queue */
	bool           is_user;    /* ring-3 thread; cr3 is valid */
	volatile bool  on_cpu;     /* executing on a CPU now; gates cross-CPU wakeups */
	uint64_t       cr3;        /* PML4 phys for user thread (0 = kernel) */
	struct thread *run_next;     /* run queue linkage */
	struct thread *wait_next;    /* process wait_queue linkage */
	/* Mutex waiter-list linkage.  Deliberately NOT wait_next: that field is the
	   process wait queue's, and sharing one pointer between the two lists means
	   a thread linked into both has its link overwritten by whichever came
	   second -- truncating the other list and losing every entry behind it.  A
	   mutex whose waiter list is truncated releases with waiters it can no
	   longer see, and those threads stay THREAD_BLOCKED forever while the mutex
	   sits free. */
	struct thread *mutex_next;

	/* True while linked into a process wait_queue via wait_next.  Such a thread
	   is also on the sleep list (process_wait_timeout blocks on both), so
	   sched_kill cannot free it on the strength of sleep-list membership alone —
	   the wait queue would be left pointing at freed memory. */
	bool           on_waitq;
	/* Number of mutexes this thread currently holds.  sched_kill refuses to
	   terminate a thread with any held, because the lock would never be released
	   (wedging every other user of it) and releasing it on the thread's behalf
	   would publish half-finished state. */
	uint32_t       locks_held;
	/* Set when such a kill was deferred; the thread dies at the next syscall
	   return, by which point it holds nothing. */
	bool           kill_pending;
	/* True while a user thread is executing kernel code on its own behalf: from
	   syscall or user-fault entry (sched_enter_kernel) until the return to user
	   mode (sched_leave_kernel).  sched_kill never terminates such a thread
	   outright — it may hold, or be one instruction away from taking, a lock that
	   locks_held cannot see yet — and defers the kill to the kernel exit instead.
	   Read and written only under rq_lock, which is what makes "is it in the
	   kernel?" and "mark it dead" one atomic decision.  Always false for kernel
	   threads. */
	bool           in_kernel;
	/* x87/SSE state, saved and restored by the context switch.  Before this
	   existed the switch saved 15 GP registers and nothing else, so two user
	   processes sharing a CPU silently corrupted each other's XMM registers --
	   masked only by building everything -mgeneral-regs-only.

	   FXSAVE64/FXRSTOR64 need a 16-byte-aligned operand and #GP otherwise, and
	   the alignment cannot be delegated to the allocator: kmalloc hands back
	   `block + sizeof(struct block)`, and that header is 40 bytes, so every
	   allocation is 8-byte aligned.  An __attribute__((aligned(16))) member
	   would therefore be a promise the heap does not keep.  Carry 16 bytes of
	   slack and point `fpu` at the aligned offset inside it. */
	uint8_t  fpu_area[512 + 16];
	uint8_t *fpu;
	struct thread *sleep_next;   /* sleep queue linkage */
	uint64_t       sleep_deadline; /* tick at which to wake (0 = not sleeping) */
	void          *process;      /* owning struct process, or NULL */
};

/* Create a new kernel thread. Added to run queue automatically. */
struct thread *thread_create(thread_fn_t fn, void *arg);

/* Create a user-mode thread. NOT added to the run queue — the owning process
   makes it runnable via process_start() once credentials/fds are initialized.
   entry_rip and user_rsp are the ring-3 RIP/RSP; cr3 is the process PML4 phys. */
struct thread *thread_create_user(uint64_t entry_rip, uint64_t user_rsp, uint64_t cr3);

/* Register the current execution context as a scheduler thread (BSP). */
struct thread *thread_create_current(void);

/* Create an idle thread (is_idle=true, NOT added to run queue). */
struct thread *thread_create_idle(void);

void thread_exit(void);
void thread_yield(void);

/* Assembly trampoline that calls fn(arg) then thread_exit. */
void thread_run_trampoline(void);

#endif
