#include "syscall/syscall.h"

#include <stddef.h>
#include <stdint.h>

#include "acpi/acpi.h"
#include "core/input.h"
#include "core/serial.h"
#include "exec/elf.h"
#include "fs/vfs.h"
#include "lib/string.h"
#include "mem/heap.h"
#include "mem/pmm.h"
#include "mem/uaccess.h"
#include "mem/vmm.h"
#include "net/dns.h"
#include "net/socket.h"
#include "proc/fd.h"
#include "proc/pipe.h"
#include "proc/process.h"
#include "sched/sched.h"
#include "sync/spinlock.h"
#include "sched/thread.h"
#include "os/socket.h"
#include "security/cred.h"

#define IA32_EFER  0xc0000080U
#define IA32_STAR  0xc0000081U
#define IA32_LSTAR 0xc0000082U
#define IA32_FMASK 0xc0000084U

/* syscall entry point declared in syscall_entry.asm */
extern void syscall_entry(void);

static void wrmsr(uint32_t msr, uint64_t value)
{
    uint32_t lo = (uint32_t)(value & 0xffffffffULL);
    uint32_t hi = (uint32_t)(value >> 32U);
    __asm__ volatile("wrmsr" : : "c"(msr), "a"(lo), "d"(hi));
}

static uint64_t rdmsr(uint32_t msr)
{
    uint32_t lo, hi;
    __asm__ volatile("rdmsr" : "=a"(lo), "=d"(hi) : "c"(msr));
    return ((uint64_t)hi << 32U) | lo;
}

void syscall_init(void)
{
    /* Enable SYSCALL/SYSRET: set SCE bit in IA32_EFER. */
    wrmsr(IA32_EFER, rdmsr(IA32_EFER) | 1U);

    /* STAR[47:32] = kernel CS (0x08); SYSRET uses base 0x20:
       SYSRET SS = (0x20+8)|3 = 0x2b, CS64 = (0x20+16)|3 = 0x33. */
    wrmsr(IA32_STAR, (0x0020ULL << 48U) | (0x0008ULL << 32U));

    /* LSTAR = syscall entry RIP. */
    wrmsr(IA32_LSTAR, (uint64_t)(uintptr_t)syscall_entry);

    /* FMASK: flags the CPU clears on SYSCALL entry.  Everything here is a flag
       userland can set for itself and the kernel cannot tolerate inheriting:

         IF (0x200)    the entry stub runs on the user stack until it has loaded
                       the kernel one; an interrupt there would use it.
         AC (0x40000)  set, it disables SMAP — userland could enter the kernel
                       with the user-access barrier already down.
         DF (0x400)    the C ABI requires it clear.  copy_to_user/copy_from_user
                       are `rep movsb`; entered with DF set they copy *downwards*
                       from the buffer's first byte, reading or overwriting the
                       kernel memory below it instead of the buffer.
         TF (0x100)    set, the CPU raises #DB after the first instruction of
                       the entry stub — in ring 0, before swapgs, still on the
                       user stack.
         NT (0x4000)   an iretq executed with it set takes #GP.

       RFLAGS is restored from R11 by SYSRET, so userland gets its own values
       back. */
    wrmsr(IA32_FMASK, 0x100ULL | 0x200ULL | 0x400ULL | 0x4000ULL | 0x40000ULL);

    serial_write("syscall: SYSCALL/SYSRET enabled\n");
}

/* ---- Syscall handlers -------------------------------------------------- */

#define SYS_READ      0U
#define SYS_WRITE     1U
#define SYS_OPEN      2U
#define SYS_CLOSE     3U
#define SYS_GETPID   39U
#define SYS_EXIT     60U
#define SYS_WAITPID  61U
#define SYS_GETUID  102U
#define SYS_GETGID  104U
#define SYS_GETEUID 107U
#define SYS_GETEGID 108U
#define SYS_STAT      4U
#define SYS_GETCWD   79U
#define SYS_CHDIR    80U
#define SYS_MKDIR    83U
#define SYS_UNLINK   87U
#define SYS_RMDIR    84U
#define SYS_SOCKET   41U
#define SYS_CONNECT  42U
#define SYS_SEND     44U
#define SYS_RECV     45U
#define SYS_PIPE      22U
#define SYS_CHOWN     92U
#define SYS_SETUID   105U
#define SYS_SETGID   106U
#define SYS_SLEEP     35U
#define SYS_KILL      62U
#define SYS_CHMOD     90U
#define SYS_RENAME    82U
#define SYS_SPAWN    500U
#define SYS_SPAWN_AS 501U
#define SYS_SETEUID  502U
#define SYS_SETEGID  503U
#define SYS_LISTDIR  600U
#define SYS_CREAT    601U
#define SYS_DNS      602U
#define SYS_PS       603U
#define SYS_MEMINFO  604U
#define SYS_DISKINFO 605U

/* waitpid options (Linux value). */
#define WNOHANG 1U

/* How often a blocked waitpid wakes to look for Ctrl+C on the console. */
#define CTRLC_POLL_MS 50U

/* Ceiling on a single kernel bounce buffer sized by a user-supplied length.
   sys_listdir and sys_ps used to kmalloc whatever the caller asked for, so any
   unprivileged process could exhaust the kernel heap in one call.  Requests are
   clamped rather than refused: both syscalls report how much they wrote, so a
   caller that asks for more simply gets this much. */
#define SYS_BUF_MAX (64U * 1024U)

/* How long a socket read waits for the peer before giving up, and how long it
   sleeps between polls.  There is no non-blocking mode and no SO_RCVTIMEO, so
   this is the only thing standing between a silent peer and a stuck process. */
#define SOCK_RECV_TIMEOUT_MS 30000U
#define SOCK_POLL_MS             1U

static fd_table_t *current_fds(void);

/* A descriptor arrives as a 64-bit register and every fd helper takes an int, so
   narrowing it without a range check silently aliased: read(0x100000003, ...)
   truncated to 3 and operated on that descriptor instead of reporting EBADF.
   Reject anything that cannot name a slot before it is narrowed. */
static bool fd_in_range(uint64_t fd)
{
    return fd < (uint64_t)MAX_FDS;
}

/* Write sink resolution. */
enum write_sink { SINK_BAD, SINK_SERIAL, SINK_PIPE, SINK_SOCKET, SINK_FILE };

static int64_t sys_write(uint64_t fd, uint64_t buf_virt, uint64_t count)
{
    if (!fd_in_range(fd)) return -9;                 /* -EBADF */
    if (!user_range_ok(buf_virt, count)) return -14; /* -EFAULT */

    fd_table_t *fds = current_fds();

    /* Resolve the destination once, then stream user data through a kernel
       bounce buffer so no sink ever dereferences user memory directly (which
       would fault the kernel — and the pipe sink holds a lock while writing). */
    /* Resolve by what the descriptor refers to, not by its number: the serial
       console is the fallback for an fd 1/2 with nothing installed on it, so a
       pipe or file redirected onto either one is honoured. */
    enum write_sink sink = SINK_BAD;
    int idx = -1, vfd = -1;
    switch (fds ? fd_type(fds, (int)fd) : FD_NONE) {
    case FD_PIPE_WRITE:
        sink = SINK_PIPE;   idx = fd_id(fds, (int)fd);
        break;
    case FD_SOCKET:
        sink = SINK_SOCKET; idx = fd_id(fds, (int)fd);
        break;
    case FD_FILE:
        vfd = fd_to_vfs(fds, (int)fd);
        if (vfd < 0) return -9;
        sink = SINK_FILE;
        break;
    case FD_PIPE_READ:
        return -9; /* EBADF: the read end is not writable */
    default:
        if (fd != 1U && fd != 2U) return -9;
        sink = SINK_SERIAL;
        break;
    }

    char kbuf[512];
    uint64_t done = 0;
    while (done < count) {
        uint64_t chunk = count - done;
        if (chunk > sizeof(kbuf)) chunk = sizeof(kbuf);
        if (!copy_from_user(kbuf, (const char *)(uintptr_t)buf_virt + done, chunk))
            return done ? (int64_t)done : -14;

        uint64_t wrote = 0;
        switch (sink) {
        case SINK_SERIAL:
            for (uint64_t i = 0; i < chunk; ++i) serial_write_char(kbuf[i]);
            wrote = chunk;
            break;
        case SINK_PIPE: {
            uint32_t w = 0;
            while (w < chunk) {
                int n = pipe_write(idx, kbuf + w, (uint32_t)(chunk - w));
                if (n < 0) break;          /* reader gone */
                w += (uint32_t)n;
                if (w < chunk) {
                    /* A deferred kill takes effect at syscall return; don't
                       wait here for a reader that may never drain the pipe. */
                    if (sched_kill_pending()) break;
                    SCHED_YIELD(); /* yield if full */
                }
            }
            wrote = w;
            break;
        }
        case SINK_SOCKET: {
            int n = sock_send(idx, kbuf, (uint32_t)chunk);
            if (n < 0) return done ? (int64_t)done : -1;
            wrote = (uint64_t)n;
            break;
        }
        case SINK_FILE: {
            int64_t n = vfs_write(vfd, kbuf, (uint32_t)chunk);
            if (n < 0) return done ? (int64_t)done : n;
            wrote = (uint64_t)n;
            break;
        }
        default:
            return -9;
        }
        done += wrote;
        /* A sink that took less than it was offered is full — a disk with no free
           blocks, or a socket buffer that would not take the rest.  Report the
           short count.  Returning `count` regardless, as this used to, told the
           caller its data was safely written when some of it had been dropped. */
        if (wrote < chunk) break;
    }
    return (int64_t)done;
}

static fd_table_t *current_fds(void)
{
    struct thread *t = sched_current();
    if (!t || !t->process) return NULL;
    struct process *p = (struct process *)t->process;
    return &p->fds;
}

static int64_t sys_open(uint64_t path_virt, uint64_t flags, uint64_t mode)
{
    (void)mode;
    char path[512];
    if (strncpy_from_user(path, (const void *)(uintptr_t)path_virt, sizeof(path)) < 0)
        return -14; /* EFAULT */

    /* Check read/write permission on existing files. */
    {
        struct process *cp = sched_current_process();
        if (cp) {
            uint16_t fmode = 0; uint32_t fuid = 0, fgid = 0;
            if (vfs_file_stat(path, &fmode, &fuid, &fgid) == 0) {
                uint8_t access;
                uint32_t rw = flags & 3u;
                if      (rw == 1u) access = 2u;  /* O_WRONLY → write */
                else if (rw == 2u) access = 6u;  /* O_RDWR  → read+write */
                else               access = 4u;  /* O_RDONLY → read */
                if (!cred_check(&cp->cred, fuid, fgid, fmode, access))
                    return -13; /* EACCES */

                /* Strip setuid/setgid before handing out a writable descriptor.
                   A root-owned setuid binary that is group- or world-writable
                   could otherwise be rewritten by an unprivileged user and would
                   keep its bits — turning "can write this file" into "can run
                   code as its owner".  Doing it at open time rather than on the
                   write itself means a descriptor obtained earlier cannot be used
                   to sneak past the check. */
                if ((rw == 1u || rw == 2u) && (fmode & 06000u) != 0 &&
                    cp->cred.euid != 0) {
                    vfs_chmod(path, (uint16_t)(fmode & (uint16_t)~06000u));
                }
            }
            /* If stat fails the file doesn't exist; O_CREAT will handle it. */
        }
    }

    int vfd = vfs_open_ex(path, (int)flags);
    if (vfd < 0) return vfd; /* negative errno from the VFS */
    fd_table_t *fds = current_fds();
    if (!fds) { vfs_close(vfd); return -9; }
    int fd = fd_alloc(fds, vfd);
    if (fd < 0) { vfs_close(vfd); return -24; } /* EMFILE */
    return fd;
}

/* Move anything waiting in the UART into the shared input ring.
   Console input merges serial (COM1) and any keyboard (PS/2 or USB HID), so the
   shell works whether the machine has a serial port, only a USB keyboard, or
   both.  Draining serial *into the ring* rather than reading the two sources
   side by side leaves exactly one ordered queue with one consumer: a watcher
   that only wants to spot Ctrl+C can then peek it without dequeuing a keystroke
   that belongs to whoever is really reading the console. */
/* Draining COM1 has to be atomic across CPUs.  Two call sites pull from it --
   sys_read's console path and sys_waitpid's Ctrl+C watcher -- and each did
   read-a-char-then-push-a-char with nothing held.  On one CPU that is harmless;
   once a second CPU actually began running threads, the two interleaved between
   the read and the push and delivered characters to the input ring out of
   order, so a typed "/bin/rm ..." reached the shell as "/in/rm ..." with the
   'b' arriving after the newline, on the *next* line.  input_push has its own
   lock, but that only protects the ring, not the read/push pair.
   Order: console_lock -> the input ring's lock. */
static spinlock_t console_lock = SPINLOCK_INIT;

static void console_fill(void)
{
    uint64_t f = spinlock_acquire_irqsave(&console_lock);
    for (char c = serial_read_char(); c; c = serial_read_char())
        input_push(c);
    spinlock_release_irqrestore(&console_lock, f);
}

static int64_t sys_read_stdin(void *buf, uint32_t count)
{
    uint8_t *p = (uint8_t *)buf;
    uint32_t n = 0;
    /* Announce that this process owns the console, so an ancestor polling for
       Ctrl+C does not mistake it for a job to kill (see struct process). */
    struct process *self = sched_current_process();
    if (self) self->in_console_read = true;
    while (n < count) {
        __asm__ volatile("sti" ::: "memory");   /* allow timer IRQ so int $SCHED_YIELD_VECTOR yields */
        console_fill();
        char c = input_getchar();
        if (!c) {
            /* This loop never blocks, only yields, so a thread killed while
               waiting for a keystroke has to notice the deferred kill itself. */
            if (sched_kill_pending()) {
                if (self) self->in_console_read = false;
                return -4;   /* -EINTR; never seen, the thread exits on return */
            }
            SCHED_YIELD();  /* yield, stay READY */
            continue;
        }
        if (c == '\r') c = '\n';
        if (c == 4) {            /* Ctrl+D = EOF */
            if (n > 0) break;
            if (self) self->in_console_read = false;
            return 0;
        }
        p[n++] = (uint8_t)c;
        if (c == '\n') break;
    }
    if (self) self->in_console_read = false;
    return (int64_t)n;
}

static int64_t sys_read(uint64_t fd, uint64_t buf_virt, uint64_t count)
{
    if (!fd_in_range(fd)) return -9;   /* -EBADF */
    if (!user_range_ok(buf_virt, count)) return -14;
    if (count == 0) return 0;

    fd_table_t *fds = current_fds();
    char kbuf[512];
    uint32_t chunk = count > sizeof(kbuf) ? (uint32_t)sizeof(kbuf) : (uint32_t)count;

    /* Resolve what the descriptor actually refers to *before* special-casing
       fd 0.  An open fd always reads from its own object; the console is only
       the fallback for an fd 0 with nothing installed on it.  Checking fd 0
       first instead would serve keyboard input to any socket or file that
       happened to land there. */
    fd_type_t type = fds ? fd_type(fds, (int)fd) : FD_NONE;

    /* Console (tty): one chunk per call. */
    if (type == FD_NONE) {
        if (fd != 0) return -9;
        int n = (int)sys_read_stdin(kbuf, chunk);
        if (n <= 0) return n;
        if (!copy_to_user((void *)(uintptr_t)buf_virt, kbuf, (uint64_t)n)) return -14;
        return n;
    }

    /* Pipe (including one redirected onto stdin): block while empty, one chunk. */
    if (type == FD_PIPE_READ) {
        int pidx = fd_id(fds, (int)fd);
        int n;
        while ((n = pipe_read(pidx, kbuf, chunk)) == -2) {
            if (sched_kill_pending()) return -4;   /* -EINTR, see sys_read_stdin */
            SCHED_YIELD();
        }
        if (n < 0) return -1;
        if (n == 0) return 0;
        if (!copy_to_user((void *)(uintptr_t)buf_virt, kbuf, (uint64_t)n)) return -14;
        return n;
    }

    /* Socket: block until data, EOF, or the timeout; return one chunk. */
    if (type == FD_SOCKET) {
        int idx = fd_id(fds, (int)fd);
        int n;
        /* Bounded wait.  This used to spin on int $SCHED_YIELD_VECTOR forever, so a peer that
           connected and then said nothing hung the reader for good with no way
           out.  Sleeping rather than yielding also stops it burning a core. */
        uint64_t waited = 0;
        while ((n = sock_recv(idx, kbuf, chunk)) == 0) {
            if (waited >= SOCK_RECV_TIMEOUT_MS) return -11; /* EAGAIN */
            sched_sleep_ms(SOCK_POLL_MS);
            waited += SOCK_POLL_MS;
        }
        if (n < 0) return 0; /* EOF */
        if (!copy_to_user((void *)(uintptr_t)buf_virt, kbuf, (uint64_t)n)) return -14;
        return n;
    }

    /* Regular file: fill up to count, streaming through the bounce buffer. */
    int vfd = fd_to_vfs(fds, (int)fd);
    if (vfd < 0) return -9;
    uint64_t done = 0;
    while (done < count) {
        uint32_t part = (count - done) > sizeof(kbuf) ? (uint32_t)sizeof(kbuf)
                                                      : (uint32_t)(count - done);
        int64_t n = vfs_read(vfd, kbuf, part);
        if (n <= 0) break;
        if (!copy_to_user((void *)(uintptr_t)buf_virt + done, kbuf, (uint64_t)n))
            return done ? (int64_t)done : -14;
        done += (uint64_t)n;
        if ((uint32_t)n < part) break; /* EOF / short read */
    }
    return (int64_t)done;
}

static int64_t sys_close(uint64_t fd)
{
    if (!fd_in_range(fd)) return -9;   /* -EBADF */
    fd_table_t *fds = current_fds();
    if (!fds) return -9;

    fd_type_t type = fd_type(fds, (int)fd);
    if (type == FD_SOCKET) {
        sock_close(fd_id(fds, (int)fd));
        fd_free(fds, (int)fd);
        return 0;
    }
    if (type == FD_PIPE_READ) {
        pipe_close_read(fd_id(fds, (int)fd));
        fd_free(fds, (int)fd);
        return 0;
    }
    if (type == FD_PIPE_WRITE) {
        pipe_close_write(fd_id(fds, (int)fd));
        fd_free(fds, (int)fd);
        return 0;
    }

    int vfd = fd_to_vfs(fds, (int)fd);
    if (vfd < 0) return -9;
    vfs_close(vfd);
    fd_free(fds, (int)fd);
    return 0;
}

static int64_t sys_exit(uint64_t status)
{
    struct thread *t = sched_current();
    struct process *proc = (struct process *)t->process;

    /* Record exit status and wake any sys_waitpid callers. */
    if (proc) {
        /* Release every fd: pipe peers see EOF, and file/socket slots go back
           to their (small, global) tables instead of leaking. */
        process_close_all_fds(proc);
        /* Collect our zombies and orphan the survivors before we become
           unwaitable ourselves. */
        process_orphan_children(proc);
        /* Record exit status and wake sys_waitpid callers (lock-protected). */
        process_mark_exited(proc, (int32_t)(status & 0xffU));
        /* Collect ourselves if no one can ever waitpid us (no parent, or it is
           gone), while `proc` is still known to be live.  The thread reaper used
           to do this via t->process, which a parent's waitpid could already have
           freed. */
        process_reap_if_orphaned(proc);
    }

    /* The address space is destroyed by the scheduler reaper once this thread
       has been switched off its own CR3; freeing it here would tear down the
       page tables still loaded in CR3 (a use-after-free on SMP). */

    /* Disable interrupts, mark dead, and force a reschedule. */
    __asm__ volatile("cli" ::: "memory");
    t->state = THREAD_DEAD;
    SCHED_YIELD();
    /* Never reached. */
    for (;;) {
        __asm__ volatile("hlt");
    }
    return 0;
}

static int64_t sys_waitpid(uint64_t pid, uint64_t status_virt, uint64_t options)
{
    /* Referenced for the duration: this function blocks, polls the console and
       may kill the target, all while holding this pointer. */
    struct process *target = process_find_ref((uint32_t)pid);
    if (!target) return -10;   /* ECHILD */

    /* Only a process's own parent may wait on it.  Without this check any user
       could wait on an arbitrary pid and then take the Ctrl+C path below to
       kill it — bypassing the uid check in sys_kill — or race a second waiter
       into process_reap and free a struct the other one is still holding. */
    struct process *caller = sched_current_process();
    if (!caller || target->ppid != caller->pid) {
        process_put(target);
        return -10; /* ECHILD */
    }

    /* WNOHANG: report "still running" instead of blocking, so a shell can poll
       its background jobs and collect them as they finish.  Without a way to
       reap without blocking, every background job stayed a zombie for the
       lifetime of the shell. */
    if ((options & WNOHANG) && !target->exited) {
        process_put(target);
        return 0;
    }

    caller->in_waitpid = true;
    while (!target->exited) {
        /* Watch for Ctrl+C without consuming anything else: the child is reading
           the same console, and this loop used to dequeue a character per pass
           and throw away whatever was not 0x03 — so a keystroke that arrived
           while the parent was polling simply vanished (typing `ps` reached the
           shell as `s`).  Peek, and dequeue only the byte we act on. */
        console_fill();
        /* Claim a Ctrl+C only for a target that is the foreground job: one that is
           neither waiting on a child of its own nor reading the console itself.
           Otherwise, in a login -> shell -> job chain, login would race the shell
           for the keystroke and kill the shell out from under it. */
        if (input_peek() == 0x03 && !target->in_waitpid && !target->in_console_read) {
            (void)input_getchar();
            process_kill(target);
            serial_write("^C\n");
            /* Deliberately no break: if the victim was inside the kernel holding
               a lock, the kill is deferred and it publishes its own exit status
               when it unwinds.  Looping until `exited` means we never reap the
               struct while the thread is still using it. */
        }
        /* Block until the target exits, but wake often enough that the Ctrl+C
           check above actually gets to run while the child is alive. */
        process_wait_timeout(target, CTRLC_POLL_MS);
        /* We were killed while waiting.  The kill is deferred to our own syscall
           return, so get there: the child is not ours to reap any more (it is
           orphaned when we exit), and `exited` may never become true. */
        if (sched_kill_pending()) {
            caller->in_waitpid = false;
            process_put(target);
            return -4;   /* -EINTR */
        }
    }
    caller->in_waitpid = false;
    if (status_virt) {
        int32_t st = target->exit_status << 8;
        copy_to_user((void *)(uintptr_t)status_virt, &st, sizeof(st)); /* best-effort */
    }
    /* Parent has collected the status: release the table slot, then drop our
       reference.  process_reap defers the kfree while this reference is held,
       so the order here is safe either way round. */
    process_reap(target);
    process_put(target);
    return (int64_t)pid;
}

#define MAX_SPAWN_ARGS 16
#define MAX_ARG_LEN    256

/* Build a process from an ELF path and parent-inherited state, returning it
   PARKED (thread not yet runnable) via *out_proc.  Callers must finish any
   further setup (e.g. spawn_as uid override) and then call process_start().
   Returns 0 on success, or a negative errno on failure. */
static int64_t spawn_process(uint64_t path_virt, uint64_t argv_virt,
                             int64_t stdin_fd_parent, int64_t stdout_fd_parent,
                             struct process **out_proc)
{
    /* Copy path from user space into a kernel buffer immediately, before any
       CR3 switches, so the string remains accessible throughout this function. */
    char kern_path[512];
    if (strncpy_from_user(kern_path, (const void *)(uintptr_t)path_virt,
                          sizeof(kern_path)) < 0)
        return -14;
    const char *path = kern_path;

    /* Open FIRST, then take every decision from that one descriptor.
     *
     * This used to resolve `path` four separate times -- stat for execute
     * permission, stat for size, open to read, and stat *again* to decide
     * whether to grant euid = fuid -- each taking and dropping vfs_lock on its
     * own.  Anyone able to write the containing directory could therefore swap
     * the binary between the read and that final stat, and the kernel would
     * execute their image while granting root from the original file's inode.
     * One open plus vfs_fstat binds the permission check, the size, the bytes
     * loaded and the credentials to the same inode. */
    int vfd = vfs_open(path);
    if (vfd < 0) return -2;

    uint16_t fmode = 0; uint32_t fuid = 0, fgid = 0; uint64_t fsize = 0;
    if (vfs_fstat(vfd, &fmode, &fuid, &fgid, &fsize) != 0) {
        vfs_close(vfd);
        return -2;
    }

    /* Check execute permission before loading. */
    {
        struct process *cp = sched_current_process();
        if (cp && !cred_check(&cp->cred, fuid, fgid, fmode, 1u)) {
            vfs_close(vfd);
            return -13; /* EACCES */
        }
    }

    if (fsize == 0 || fsize > 4U * 1024U * 1024U) { vfs_close(vfd); return -2; }
    void *buf = kmalloc((uint32_t)fsize);
    if (!buf) { vfs_close(vfd); return -12; }
    int64_t nread = vfs_read(vfd, buf, (uint32_t)fsize);
    vfs_close(vfd);
    /* A short read (I/O error, or the file shrank between the size query and the
       read) used to leave the tail of this buffer as uninitialized kernel heap,
       which elf_load then parsed and copied into the new process's pages -- a
       kernel-heap infoleak to userspace, and nondeterministic execution. */
    if (nread < 0 || (uint64_t)nread != fsize) { kfree(buf); return -5; }

    elf_load_result_t result;
    if (!elf_load(buf, fsize, &result)) { kfree(buf); return -1; }
    kfree(buf);

    /* Copy argv strings from user space into kernel buffers. Local (not static)
       so concurrent spawns don't clobber each other (4 KiB on a 64 KiB kstack). */
    char arg_store[MAX_SPAWN_ARGS][MAX_ARG_LEN];
    int argc = 0;
    if (argv_virt && argv_virt < 0x800000000000ULL) {
        while (argc < MAX_SPAWN_ARGS) {
            uint64_t p = 0;
            /* Read the argv[argc] pointer from user space. */
            if (!copy_from_user(&p, (const void *)(uintptr_t)(argv_virt +
                                (uint64_t)argc * sizeof(uint64_t)), sizeof(p)))
                break;
            if (!p) break;
            if (strncpy_from_user(arg_store[argc], (const void *)(uintptr_t)p,
                                  MAX_ARG_LEN) < 0)
                break;
            argc++;
        }
    }

    /* Write the ABI initial stack into the child's address space.  Switch to the
       child's CR3 so its user virtual addresses are accessible (the kernel half
       is identical, copied at vmm_space_create time).  Interrupts must be OFF for
       the whole window: this manual CR3 switch does not update the parent
       thread's saved cr3, so a timer preemption here would resume the parent on
       the parent's CR3 and our writes would land in the wrong address space. */
    __asm__ volatile("cli" ::: "memory");
    /* Save the address space that is actually installed, not vmm_pml4_phys():
       that returns the kernel's boot-time PML4, so restoring it below put the
       *calling user thread* on the kernel page tables.  The kernel half matches,
       so the rest of the syscall ran fine — but if no timer tick intervened
       before sysret (sched_tick reinstalls next->cr3 and silently repaired it),
       the caller returned to ring 3 with the bootloader's supervisor identity
       map in the user half, and the first instruction fetch faulted with
       error=0x15 at rip.  That was H23. */
    uint64_t old_cr3 = vmm_current_cr3();
    vmm_space_switch(result.cr3);
    /* The writes below go straight to the child's user addresses rather than
       through copy_to_user, so they need their own SMAP window. */
    user_access_begin();

    uint64_t sp = result.user_sp;  /* 0x7ffffffffffff0 */

    /* Pack strings from top downward. */
    uint64_t str_ptrs[MAX_SPAWN_ARGS];
    for (int i = argc - 1; i >= 0; i--) {
        uint32_t len = (uint32_t)strlen(arg_store[i]) + 1U;
        sp -= len;
        sp &= ~7ULL;
        memcpy((void *)(uintptr_t)sp, arg_store[i], len);
        str_ptrs[i] = sp;
    }

    sp &= ~0xfULL;     /* 16-byte align before pointer array */

    /* NULL sentinel at end of argv. */
    sp -= 8;
    *(uint64_t *)(uintptr_t)sp = 0;

    /* argv pointers (argv[argc-1] … argv[0], so [0] is at the top). */
    for (int i = argc - 1; i >= 0; i--) {
        sp -= 8;
        *(uint64_t *)(uintptr_t)sp = str_ptrs[i];
    }

    /* argc value — crt0 does `pop rdi` to read it. */
    sp -= 8;
    *(uint64_t *)(uintptr_t)sp = (uint64_t)argc;

    user_access_end();
    vmm_space_switch(old_cr3);
    __asm__ volatile("sti" ::: "memory");

    result.user_sp = sp;
    struct process *proc = process_create_from_result(&result);
    /* Out of memory, or the process table is full.  The new address space is
       freed by process_create_from_result on every failure path, so a spawn loop
       that keeps failing no longer leaks one per attempt. */
    if (!proc) return -11;  /* EAGAIN */

    /* Store process name from the basename of path. */
    {
        const char *base = path;
        for (const char *p = path; *p; p++)
            if (*p == '/') base = p + 1;
        uint32_t i = 0;
        while (i < 31 && base[i]) { proc->name[i] = base[i]; i++; }
        proc->name[i] = '\0';
    }

    /* Inherit credentials from parent. */
    {
        struct thread *ct = sched_current();
        struct process *parent = ct ? (struct process *)ct->process : NULL;
        if (parent) proc->cred = parent->cred;
    }

    /* Setuid: if the executable's inode has the setuid bit (04000), elevate euid. */
    {
        /* fmode/fuid/fgid come from vfs_fstat on the descriptor the image was
           actually read from -- not from a fresh lookup of `path`, which is
           what made this swappable. */
        if (fmode & 04000U) {
            proc->cred.euid = fuid;
            if (fuid == 0) proc->cred.egid = 0;
        }
    }

    /* Saved set-ids reflect the effective ids at exec time, so a privileged
       program can drop to its real uid and later restore via seteuid. */
    proc->cred.suid = proc->cred.euid;
    proc->cred.sgid = proc->cred.egid;

    /* Inherit pipe ends from parent into child at fd 0 (stdin) / fd 1 (stdout). */
    fd_table_t *parent_fds = current_fds();
    if (parent_fds) {
        /* Take a reference for the child's copy of each end.  The parent still
           holds its own and typically closes it right after spawning; without
           the extra ref that close would tear the end down under the child. */
        if (stdin_fd_parent >= 0) {
            fd_type_t t = fd_type(parent_fds, (int)stdin_fd_parent);
            if (t == FD_PIPE_READ) {
                int pidx = fd_id(parent_fds, (int)stdin_fd_parent);
                pipe_dup_read(pidx);
                fd_set(&proc->fds, 0, FD_PIPE_READ, pidx);
            }
        }
        if (stdout_fd_parent >= 0) {
            fd_type_t t = fd_type(parent_fds, (int)stdout_fd_parent);
            if (t == FD_PIPE_WRITE) {
                int pidx = fd_id(parent_fds, (int)stdout_fd_parent);
                pipe_dup_write(pidx);
                fd_set(&proc->fds, 1, FD_PIPE_WRITE, pidx);
            }
        }
    }
    *out_proc = proc;
    return 0;
}

/* Thin wrapper: spawn then make the child runnable once fully initialized. */
static int64_t sys_spawn(uint64_t path_virt, uint64_t argv_virt,
                         int64_t stdin_fd_parent, int64_t stdout_fd_parent)
{
    struct process *proc = NULL;
    int64_t r = spawn_process(path_virt, argv_virt,
                              stdin_fd_parent, stdout_fd_parent, &proc);
    if (r < 0) return r;
    process_start(proc);
    return (int64_t)proc->pid;
}

static int64_t sys_chown(uint64_t path_virt, uint64_t uid, uint64_t gid)
{
    char path[512];
    if (strncpy_from_user(path, (const void *)(uintptr_t)path_virt, sizeof(path)) < 0)
        return -14;
    struct thread *t = sched_current();
    struct process *p = t ? (struct process *)t->process : NULL;
    if (!p || p->cred.euid != 0) return -1; /* EPERM */
    return vfs_chown(path, (uint32_t)uid, (uint32_t)gid);
}

static int64_t sys_setuid(uint64_t uid)
{
    struct process *p = sched_current_process();
    if (!p) return -1;
    return cred_setuid(&p->cred, (uint32_t)uid) ? 0 : -1; /* EPERM */
}

static int64_t sys_setgid(uint64_t gid)
{
    struct process *p = sched_current_process();
    if (!p) return -1;
    return cred_setgid(&p->cred, (uint32_t)gid) ? 0 : -1;
}

static int64_t sys_seteuid(uint64_t uid)
{
    struct process *p = sched_current_process();
    if (!p) return -1;
    return cred_seteuid(&p->cred, (uint32_t)uid) ? 0 : -1;
}

static int64_t sys_setegid(uint64_t gid)
{
    struct process *p = sched_current_process();
    if (!p) return -1;
    return cred_setegid(&p->cred, (uint32_t)gid) ? 0 : -1;
}

/* sys_spawn_as: root-only; spawns child with specified uid/gid.
   Login uses this to start the shell as the logged-in user without
   dropping its own privileges. */
static int64_t sys_spawn_as(uint64_t path_virt, uint64_t argv_virt,
                             uint64_t child_uid, uint64_t child_gid)
{
    struct thread *ct = sched_current();
    struct process *caller = ct ? (struct process *)ct->process : NULL;
    if (!caller || caller->cred.euid != 0) return -1; /* EPERM */

    /* Spawn parked, set the target credentials, THEN start — so the child never
       runs as root before being dropped to the requested uid/gid. */
    struct process *child = NULL;
    int64_t r = spawn_process(path_virt, argv_virt, -1, -1, &child);
    if (r < 0) return r;

    child->cred.uid = child->cred.euid = child->cred.suid = (uint32_t)child_uid;
    child->cred.gid = child->cred.egid = child->cred.sgid = (uint32_t)child_gid;
    process_start(child);
    return (int64_t)child->pid;
}

static int64_t sys_pipe(uint64_t pipefd_virt)
{
    if (!user_range_ok(pipefd_virt, 2 * sizeof(int32_t))) return -14;
    fd_table_t *fds = current_fds();
    if (!fds) return -9;
    int pidx = pipe_alloc();
    if (pidx < 0) return -24;
    int rfd = fd_alloc_pipe(fds, pidx, FD_PIPE_READ);
    if (rfd < 0) { pipe_free(pidx); return -24; }
    int wfd = fd_alloc_pipe(fds, pidx, FD_PIPE_WRITE);
    if (wfd < 0) { fd_free(fds, rfd); pipe_free(pidx); return -24; }
    int32_t pipefd[2] = { rfd, wfd };
    if (!copy_to_user((void *)(uintptr_t)pipefd_virt, pipefd, sizeof(pipefd))) {
        fd_free(fds, rfd); fd_free(fds, wfd); pipe_free(pidx);
        return -14;
    }
    return 0;
}

static int64_t sys_listdir(uint64_t path_virt, uint64_t buf_virt,
                           uint64_t bufsz, uint64_t flags)
{
    char path[512];
    if (strncpy_from_user(path, (const void *)(uintptr_t)path_virt, sizeof(path)) < 0)
        return -14;
    if (!user_range_ok(buf_virt, bufsz)) return -14;
    if (bufsz == 0) return 0;
    if (bufsz > SYS_BUF_MAX) bufsz = SYS_BUF_MAX;
    char *kbuf = (char *)kmalloc((uint32_t)bufsz);
    if (!kbuf) return -12;
    uint32_t n = vfs_listdir(path, kbuf, (uint32_t)bufsz, (uint32_t)flags);
    bool ok = copy_to_user((void *)(uintptr_t)buf_virt, kbuf, n);
    kfree(kbuf);
    return ok ? (int64_t)n : -14;
}

static int64_t sys_stat(uint64_t path_virt, uint64_t buf_virt)
{
    char path[512];
    if (strncpy_from_user(path, (const void *)(uintptr_t)path_virt, sizeof(path)) < 0)
        return -14;
    /* Layout must match user-space struct stat in sys/stat.h */
    struct stat_buf {
        uint16_t mode;
        uint16_t nlink;
        uint32_t uid;
        uint32_t gid;
        uint32_t size;
        uint32_t mtime;
    } __attribute__((packed)) kbuf;
    ext2_stat_t st;
    if (vfs_stat(path, &st) < 0) return -2; /* ENOENT */
    kbuf.mode  = st.mode;
    kbuf.nlink = st.nlink;
    kbuf.uid   = st.uid;
    kbuf.gid   = st.gid;
    kbuf.size  = st.size;
    kbuf.mtime = st.mtime;
    if (!copy_to_user((void *)(uintptr_t)buf_virt, &kbuf, sizeof(kbuf))) return -14;
    return 0;
}

static int64_t sys_creat(uint64_t path_virt)
{
    char path[512];
    if (strncpy_from_user(path, (const void *)(uintptr_t)path_virt, sizeof(path)) < 0)
        return -14;
    return vfs_creat(path);
}

static int64_t sys_mkdir(uint64_t path_virt)
{
    char path[512];
    if (strncpy_from_user(path, (const void *)(uintptr_t)path_virt, sizeof(path)) < 0)
        return -14;
    return vfs_mkdir(path);
}

static int64_t sys_unlink(uint64_t path_virt)
{
    char path[512];
    if (strncpy_from_user(path, (const void *)(uintptr_t)path_virt, sizeof(path)) < 0)
        return -14;
    return vfs_unlink(path);
}

static int64_t sys_rmdir(uint64_t path_virt)
{
    char path[512];
    if (strncpy_from_user(path, (const void *)(uintptr_t)path_virt, sizeof(path)) < 0)
        return -14;
    return vfs_rmdir(path);
}

static int64_t sys_chdir(uint64_t path_virt)
{
    char path[512];
    if (strncpy_from_user(path, (const void *)(uintptr_t)path_virt, sizeof(path)) < 0)
        return -14;
    return vfs_chdir(path);
}

static int64_t sys_getcwd(uint64_t buf_virt, uint64_t size)
{
    if (size == 0) return -1;
    char kbuf[256];
    if (vfs_getcwd(kbuf, sizeof(kbuf)) != 0) return -1;
    uint32_t len = (uint32_t)strlen(kbuf) + 1U; /* include NUL */
    /* Don't silently truncate: report ERANGE if the full path doesn't fit. */
    if ((uint64_t)len > size) return -34; /* -ERANGE */
    if (!copy_to_user((void *)(uintptr_t)buf_virt, kbuf, len)) return -14;
    return (int64_t)(len - 1U);
}

/* ---- Socket syscalls ------------------------------------------------------- */

static int64_t sys_socket(uint64_t domain, uint64_t type, uint64_t proto)
{
    (void)domain; (void)type; (void)proto; /* TCP only */
    fd_table_t *fds = current_fds();
    if (!fds) return -9;
    int idx = sock_alloc();
    if (idx < 0) return -24; /* EMFILE */
    int fd = fd_alloc_socket(fds, idx);
    if (fd < 0) { sock_free(idx); return -24; }
    return fd;
}

static int64_t sys_connect(uint64_t fd, uint64_t addr_virt, uint64_t addrlen)
{
    if (!fd_in_range(fd)) return -9;   /* -EBADF */
    (void)addrlen;
    if (addr_virt >= 0x800000000000ULL) return -14;
    fd_table_t *fds = current_fds();
    if (!fds) return -9;
    if (fd_type(fds, (int)fd) != FD_SOCKET) return -9;
    int idx = fd_id(fds, (int)fd);

    struct sockaddr_in sa;
    if (!copy_from_user(&sa, (const void *)(uintptr_t)addr_virt, sizeof(sa))) return -14;
    uint16_t port = (uint16_t)((sa.sin_port >> 8) | (sa.sin_port << 8)); /* ntohs */
    return (int64_t)sock_connect(idx, sa.sin_addr, port);
}

static int64_t sys_send(uint64_t fd, uint64_t buf_virt, uint64_t len, uint64_t flags)
{
    if (!fd_in_range(fd)) return -9;   /* -EBADF */
    (void)flags;
    if (!user_range_ok(buf_virt, len)) return -14;
    fd_table_t *fds = current_fds();
    if (!fds) return -9;
    if (fd_type(fds, (int)fd) != FD_SOCKET) return -9;
    int idx = fd_id(fds, (int)fd);

    char kbuf[512];
    uint64_t done = 0;
    while (done < len) {
        uint32_t chunk = (len - done) > sizeof(kbuf) ? (uint32_t)sizeof(kbuf)
                                                     : (uint32_t)(len - done);
        if (!copy_from_user(kbuf, (const char *)(uintptr_t)buf_virt + done, chunk))
            return done ? (int64_t)done : -14;
        int n = sock_send(idx, kbuf, chunk);
        if (n < 0) return done ? (int64_t)done : -1;
        done += (uint32_t)n;
        if ((uint32_t)n < chunk) break;
    }
    return (int64_t)done;
}

static int64_t sys_recv(uint64_t fd, uint64_t buf_virt, uint64_t len, uint64_t flags)
{
    if (!fd_in_range(fd)) return -9;   /* -EBADF */
    (void)flags;
    if (!user_range_ok(buf_virt, len)) return -14;
    if (len == 0) return 0;
    fd_table_t *fds = current_fds();
    if (!fds) return -9;
    if (fd_type(fds, (int)fd) != FD_SOCKET) return -9;
    int idx = fd_id(fds, (int)fd);

    char kbuf[512];
    uint32_t chunk = len > sizeof(kbuf) ? (uint32_t)sizeof(kbuf) : (uint32_t)len;
    int n;
    /* Same bounded wait as sys_read on a socket: a silent peer must not pin the
       caller forever. */
    uint64_t waited = 0;
    while ((n = sock_recv(idx, kbuf, chunk)) == 0) {
        if (waited >= SOCK_RECV_TIMEOUT_MS) return -11; /* EAGAIN */
        sched_sleep_ms(SOCK_POLL_MS);
        waited += SOCK_POLL_MS;
    }
    if (n < 0) return 0; /* EOF */
    if (!copy_to_user((void *)(uintptr_t)buf_virt, kbuf, (uint64_t)n)) return -14;
    return (int64_t)n;
}

static int64_t sys_dns(uint64_t host_virt, uint64_t ip_out_virt)
{
    char host[256];
    if (strncpy_from_user(host, (const void *)(uintptr_t)host_virt, sizeof(host)) < 0)
        return -14;
    uint32_t ip = 0;
    if (!dns_resolve(host, &ip)) return -1;
    if (!copy_to_user((void *)(uintptr_t)ip_out_virt, &ip, sizeof(ip))) return -14;
    return 0;
}

/* Wrapped by syscall_dispatch, which handles a kill that arrived mid-syscall. */
static int64_t syscall_do(uint64_t nr, uint64_t a0, uint64_t a1, uint64_t a2,
                          uint64_t a3, uint64_t a4)
{
    (void)a4;
    switch (nr) {
    case SYS_READ:    return sys_read(a0, a1, a2);
    case SYS_WRITE:   return sys_write(a0, a1, a2);
    case SYS_OPEN:    return sys_open(a0, a1, a2);
    case SYS_CLOSE:   return sys_close(a0);
    case SYS_GETPID:  { struct process *p = sched_current_process(); return p ? (int64_t)p->pid : 0; }
    case SYS_EXIT:    return sys_exit(a0);
    case SYS_WAITPID: return sys_waitpid(a0, a1, a2);
    case SYS_GETUID:  { struct process *p = (struct process *)sched_current()->process; return p ? (int64_t)p->cred.uid  : 0; }
    case SYS_GETGID:  { struct process *p = (struct process *)sched_current()->process; return p ? (int64_t)p->cred.gid  : 0; }
    case SYS_GETEUID: { struct process *p = (struct process *)sched_current()->process; return p ? (int64_t)p->cred.euid : 0; }
    case SYS_GETEGID: { struct process *p = (struct process *)sched_current()->process; return p ? (int64_t)p->cred.egid : 0; }
    case SYS_CHOWN:     return sys_chown(a0, a1, a2);
    case SYS_SETUID:    return sys_setuid(a0);
    case SYS_SETGID:    return sys_setgid(a0);
    case SYS_SETEUID:   return sys_seteuid(a0);
    case SYS_SETEGID:   return sys_setegid(a0);
    case SYS_PIPE:      return sys_pipe(a0);
    case SYS_SPAWN:     return sys_spawn(a0, a1, (int64_t)a2, (int64_t)a3);
    case SYS_SPAWN_AS:  return sys_spawn_as(a0, a1, a2, a3);
    case SYS_STAT:    return sys_stat(a0, a1);
    case SYS_LISTDIR: return sys_listdir(a0, a1, a2, a3);
    case SYS_CREAT:   return sys_creat(a0);
    case SYS_MKDIR:   return sys_mkdir(a0);
    case SYS_UNLINK:  return sys_unlink(a0);
    case SYS_RMDIR:   return sys_rmdir(a0);
    case SYS_RENAME: {
        char oldp[512], newp[512];
        if (strncpy_from_user(oldp, (const void *)(uintptr_t)a0, sizeof(oldp)) < 0 ||
            strncpy_from_user(newp, (const void *)(uintptr_t)a1, sizeof(newp)) < 0)
            return -14;
        return vfs_rename(oldp, newp);
    }
    case SYS_CHDIR:   return sys_chdir(a0);
    case SYS_GETCWD:  return sys_getcwd(a0, a1);
    case SYS_SOCKET:  return sys_socket(a0, a1, a2);
    case SYS_CONNECT: return sys_connect(a0, a1, a2);
    case SYS_SEND:    return sys_send(a0, a1, a2, a3);
    case SYS_RECV:    return sys_recv(a0, a1, a2, a3);
    case SYS_DNS:     return sys_dns(a0, a1);
    case SYS_CHMOD: {
        char path[512];
        if (strncpy_from_user(path, (const void *)(uintptr_t)a0, sizeof(path)) < 0)
            return -14;
        struct process *p = sched_current_process();
        if (!p) return -1;
        uint16_t fmode = 0; uint32_t fuid = 0, fgid = 0;
        if (vfs_file_stat(path, &fmode, &fuid, &fgid) < 0) return -2;
        if (p->cred.euid != 0 && p->cred.euid != fuid) return -1; /* EPERM */
        uint16_t newmode = (uint16_t)(a1 & 0xfffU);
        /* An unprivileged chmod may not leave setgid on a file whose group the
           caller is not a member of, or it would grant that group's identity to
           whoever runs it.  (Setuid by the owner is allowed: it can only confer
           the owner's own identity, which they already have.) */
        if (p->cred.euid != 0 && p->cred.egid != fgid)
            newmode &= (uint16_t)~02000u;
        return vfs_chmod(path, newmode);
    }
    case SYS_SLEEP:   sched_sleep_ms(a0); return 0;
    case SYS_KILL: {
        struct process *caller = sched_current_process();
        if (!caller) return -1;
        /* Hold a reference across the permission check and the kill: the
           victim's parent could otherwise waitpid-reap and free the struct
           between the lookup and either dereference. */
        struct process *victim = process_find_ref((uint32_t)a0);
        if (!victim) return -3; /* ESRCH */
        if (caller->cred.euid != 0 && caller->cred.uid != victim->cred.uid) {
            process_put(victim);
            return -1;
        }
        process_kill(victim);
        process_put(victim);
        return 0;
    }
    case SYS_PS: {
        if (!user_range_ok(a0, a1)) return -14;
        if (a1 == 0) return 0;
        if (a1 > SYS_BUF_MAX) a1 = SYS_BUF_MAX;
        char *kbuf = (char *)kmalloc((uint32_t)a1);
        if (!kbuf) return -12;
        /* Copy only the bytes process_ps actually wrote (incl. NUL); copying
           the full allocation would leak uninitialized kernel heap memory. */
        uint32_t n = process_ps(kbuf, (uint32_t)a1);
        bool ok = copy_to_user((void *)(uintptr_t)a0, kbuf, n);
        kfree(kbuf);
        return ok ? 0 : -14;
    }
    case SYS_MEMINFO: {
        uint64_t out[2];
        out[0] = pmm_total_pages() * 4096ULL;
        out[1] = pmm_free_pages()  * 4096ULL;
        if (!copy_to_user((void *)(uintptr_t)a0, out, sizeof(out))) return -14;
        return 0;
    }
    case SYS_DISKINFO: {
        uint64_t out[2];
        vfs_disk_stats(&out[0], &out[1]);
        if (!copy_to_user((void *)(uintptr_t)a0, out, sizeof(out))) return -14;
        return 0;
    }
    case 169: {   /* sys_reboot — root-only (effective uid) */
        struct process *p = sched_current_process();
        if (!p || p->cred.euid != 0) return -1;
        if (a0 == 0) acpi_poweroff();
        else         acpi_reboot();
        return 0;
    }
    default:
        serial_write("syscall: unknown nr=");
        serial_write_dec(nr);
        serial_write("\n");
        return -38;   /* -ENOSYS */
    }
}

int64_t syscall_dispatch(uint64_t nr, uint64_t a0, uint64_t a1, uint64_t a2,
                         uint64_t a3, uint64_t a4)
{
    /* From here until sched_leave_kernel below, a kill aimed at this thread is
       deferred instead of taking effect on the spot.  If the thread was already
       killed while it was in user mode, this call does not return. */
    struct thread *t = sched_enter_kernel();

    int64_t ret = syscall_do(nr, a0, a1, a2, a3, a4);

    /* A kill that arrived while this thread was inside the kernel was deferred to
       here (see sched_kill).  Killing it on the spot could have left a lock held
       forever — wedging the filesystem for every process — and releasing the
       lock on its behalf would be worse, publishing whatever half-finished state
       the operation was in.  Letting the syscall run to completion means every
       lock is released and the data structures are consistent.

       Note the process is *not* already marked exited: process_kill returns before
       process_mark_exited precisely when sched_kill defers, so that nothing can
       free the struct while this thread is still running with a pointer to it.
       That is why the teardown below has to be complete. */
    if (sched_leave_kernel(t)) {
        /* process_kill left the process untouched so that nothing could free it
           while we were still running, so do the whole teardown here: fds,
           children, exit status.  130 = 128 + SIGINT, matching process_kill. */
        sys_exit(130);   /* never returns */
    }
    return ret;
}
