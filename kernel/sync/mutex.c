#include "sync/mutex.h"

#include <stdbool.h>
#include <stddef.h>

#include "sched/sched.h"
#include "sched/thread.h"
#include "sync/spinlock.h"

/* m->lock is always taken with interrupts off.  It is held only for a handful of
   instructions, but its holder must not be descheduled while it has it:

   - In mutex_lock, a timer tick between `cur->state = THREAD_BLOCKED` and the
     release took the thread off its CPU for good — BLOCKED threads are not
     requeued — still holding m->lock.  The owner's mutex_unlock then spun on
     m->lock forever, and it was the only thing that could have woken the
     blocked thread.  The interrupts-off window used to open only *after* the
     release.
   - Anywhere else, a preempted holder made every other CPU that wanted the
     mutex spin until the holder was next scheduled.

   Interrupts stay off from before BLOCKED is set until the yield has switched
   the thread out (int $SCHED_YIELD_VECTOR works with IF clear, and the frame it
   resumes from has IF clear), and the caller's interrupt state is restored on
   the way out rather than being forced on. */
void mutex_lock(mutex_t *m)
{
	uint64_t f = spinlock_acquire_irqsave(&m->lock);
	while (m->locked) {
		struct thread *cur = sched_current();
		/* Add to wait list and mark blocked.  mutex_next, not wait_next: the
		   latter belongs to the process wait queue, and one shared pointer
		   between the two lists truncates whichever was linked first. */
		/* Same THREAD_DEAD hazard as sched_sleep_ms: a thread killed while
		   entering mutex_lock must not have DEAD overwritten with BLOCKED, or
		   a later unlock resurrects the corpse onto the run queue. */
		if (cur->state == THREAD_DEAD) {
			spinlock_release_irqrestore(&m->lock, f);
			SCHED_YIELD();
			return;
		}
		cur->mutex_next = m->waiters;
		m->waiters      = cur;
		cur->state      = THREAD_BLOCKED;
		/* Drop the lock but not the interrupts-off window: nothing may
		   preempt between marking BLOCKED and yielding.  A concurrent unlock
		   that pops us in this gap waits in sched_wake until we are off the
		   CPU, so the wakeup is not lost. */
		spinlock_release(&m->lock);
		SCHED_YIELD();
		/* Woken, with interrupts still off.  Re-test under the lock. */
		spinlock_acquire(&m->lock);
	}
	m->locked = true;
	m->owner  = sched_current();
	if (m->owner) m->owner->locks_held++;
	spinlock_release_irqrestore(&m->lock, f);
}

void mutex_unlock(mutex_t *m)
{
	uint64_t f = spinlock_acquire_irqsave(&m->lock);
	m->locked = false;
	if (m->owner && m->owner->locks_held > 0) m->owner->locks_held--;
	m->owner  = NULL;
	/* Hand the lock on to a waiter that will actually re-test it.
	 *
	 * Popping exactly one waiter and calling sched_wake was not enough:
	 * sched_wake only promotes a THREAD_BLOCKED thread and silently does
	 * nothing otherwise, so a wakeup aimed at a waiter that had already been
	 * made runnable, or had died, was simply dropped -- leaving the mutex free
	 * with the remaining waiters asleep and nothing left to wake them.  Keep
	 * going until one is genuinely made runnable, or the list is empty.
	 *
	 * Each woken thread re-tests `while (m->locked)` and re-queues itself if it
	 * loses the race, so waking more than strictly necessary is safe. */
	while (m->waiters != NULL) {
		struct thread *woken = m->waiters;
		m->waiters        = woken->mutex_next;
		woken->mutex_next = NULL;
		spinlock_release_irqrestore(&m->lock, f);

		bool made_runnable = sched_wake(woken);

		if (made_runnable) {
			return;
		}
		/* That one could not take the wakeup; try the next. */
		f = spinlock_acquire_irqsave(&m->lock);
	}
	spinlock_release_irqrestore(&m->lock, f);
}

bool mutex_try_lock(mutex_t *m)
{
	uint64_t f = spinlock_acquire_irqsave(&m->lock);
	if (m->locked) {
		spinlock_release_irqrestore(&m->lock, f);
		return false;
	}
	m->locked = true;
	m->owner  = sched_current();
	if (m->owner) m->owner->locks_held++;
	spinlock_release_irqrestore(&m->lock, f);
	return true;
}
