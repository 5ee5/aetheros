#include "test/ktest.h"
#include "test/tests.h"

#include <stdint.h>

#include "arch/x86_64/apic.h"
#include "core/serial.h"
#include "fs/vfs.h"
#include "sched/sched.h"
#include "mem/pmm.h"
#include "mem/vmm.h"
#include "sched/thread.h"

/* ---- Concurrent VFS access ------------------------------------------------ */

#define VFS_STRESS_THREADS 3
#define VFS_STRESS_ROUNDS  10

/* Generous next to the ~30 small reads the workers actually perform, but bounded
   so a genuinely stuck worker fails the assertion instead of hanging the boot. */
#define VFS_STRESS_TIMEOUT_MS 10000U

/* Per-thread slots rather than shared counters: a plain ++ from several CPUs
   loses updates, and the test would then fail for its own reasons. */
static volatile int s_stress_done[VFS_STRESS_THREADS];
static volatile int s_stress_errs[VFS_STRESS_THREADS];

static void vfs_stress_thread(void *arg)
{
    int idx = (int)(uintptr_t)arg;
    for (int i = 0; i < VFS_STRESS_ROUNDS; ++i) {
        int fd = vfs_open("/hello.txt");
        if (fd < 0) { s_stress_errs[idx]++; break; }
        char buf[32];
        int64_t n = vfs_read(fd, buf, sizeof(buf));
        if (n <= 0) s_stress_errs[idx]++;
        vfs_close(fd);
    }
    s_stress_done[idx] = 1;
}

/* The VFS lock is a mutex, so a contending thread blocks and is woken rather
   than spinning.  That path is untouched by the rest of the suite, which is
   single-threaded -- and a lost wakeup there would hang the whole system rather
   than fail an assertion, so drive it deliberately. */
static void test_vfs_concurrency(void)
{
    for (int i = 0; i < VFS_STRESS_THREADS; ++i) {
        s_stress_done[i] = 0;
        s_stress_errs[i] = 0;
    }
    for (int i = 0; i < VFS_STRESS_THREADS; ++i) {
        thread_create(vfs_stress_thread, (void *)(uintptr_t)i);
    }

    /* Yield rather than spin: the workers only run once this thread gives the
       scheduler a chance, and int $SCHED_YIELD_VECTOR works with IF clear.

       The bound is wall-clock, not a yield count.  A count worked only while
       one CPU ran everything, so each yield handed a worker a turn and 100000
       yields meant 100000 turns of progress.  With the APs actually running
       threads, the workers make progress on another CPU doing real disk I/O
       while this thread burns its whole budget yielding against itself -- so
       the count stopped tracking progress at all and the assertion failed
       intermittently on a slow host.  Time is what we actually mean. */
    int finished = 0;
    uint64_t per_ms   = apic_tsc_per_ms();
    uint64_t deadline = apic_now_tsc() + per_ms * VFS_STRESS_TIMEOUT_MS;
    while (finished < VFS_STRESS_THREADS && apic_now_tsc() < deadline) {
        SCHED_YIELD();
        finished = 0;
        for (int i = 0; i < VFS_STRESS_THREADS; ++i) finished += s_stress_done[i];
    }

    KTEST_ASSERT(finished == VFS_STRESS_THREADS);
    int errs = 0;
    for (int i = 0; i < VFS_STRESS_THREADS; ++i) errs += s_stress_errs[i];
    KTEST_ASSERT(errs == 0);
}

/* ---- Descriptor access modes, directories, and path components ----------- */

#define T_O_RDONLY 0
#define T_O_WRONLY 1
#define T_O_RDWR   2
#define T_O_CREAT  0x40
#define T_O_TRUNC  0x200

static void test_vfs_access_and_types(uint64_t hello_size)
{
    char buf[8];

    /* --- A descriptor does only what it was opened for ---
       Permission is checked at open against the requested access, so the
       access must stick to the descriptor.  It did not: a file opened O_RDONLY
       could be written, and any user able to read /etc/passwd could rewrite
       it. */
    int rd = vfs_open_ex("/hello.txt", T_O_RDONLY);
    KTEST_ASSERT(rd >= 0);
    if (rd >= 0) {
        KTEST_ASSERT(vfs_write(rd, "X", 1) < 0);
        KTEST_ASSERT(vfs_read(rd, buf, 1) == 1);   /* reading still works */
        vfs_close(rd);
    }
    /* vfs_open is the read-only convenience form and must behave the same. */
    rd = vfs_open("/hello.txt");
    KTEST_ASSERT(rd >= 0);
    if (rd >= 0) {
        KTEST_ASSERT(vfs_write(rd, "X", 1) < 0);
        vfs_close(rd);
    }
    KTEST_ASSERT(vfs_file_size("/hello.txt") == hello_size);

    int wr = vfs_open_ex("/ktest_acc.txt", T_O_WRONLY | T_O_CREAT);
    KTEST_ASSERT(wr >= 0);
    if (wr >= 0) {
        KTEST_ASSERT(vfs_write(wr, "abc", 3) == 3);
        KTEST_ASSERT(vfs_read(wr, buf, 1) < 0);    /* write-only: no reading */
        vfs_close(wr);
    }
    int rw = vfs_open_ex("/ktest_acc.txt", T_O_RDWR);
    KTEST_ASSERT(rw >= 0);
    if (rw >= 0) {
        KTEST_ASSERT(vfs_read(rw, buf, 3) == 3);
        KTEST_ASSERT(buf[0] == 'a' && buf[2] == 'c');
        KTEST_ASSERT(vfs_write(rw, "d", 1) == 1);
        vfs_close(rw);
    }
    KTEST_ASSERT(vfs_file_size("/ktest_acc.txt") == 4);
    /* 3 is not an access mode. */
    KTEST_ASSERT(vfs_open_ex("/ktest_acc.txt", 3) < 0);

    /* --- A directory cannot be opened as a file ---
       `cp /etc/passwd /bin` opened /bin O_WRONLY|O_TRUNC: the truncate freed
       the blocks holding its entries and the write went over what was left, so
       /bin listed empty and nothing in it could be run. */
    KTEST_ASSERT(vfs_mkdir("/ktest_d") == 0);
    KTEST_ASSERT(vfs_creat("/ktest_d/keep") == 0);
    KTEST_ASSERT(vfs_open_ex("/ktest_d", T_O_WRONLY | T_O_TRUNC) < 0);
    KTEST_ASSERT(vfs_open_ex("/ktest_d", T_O_RDWR) < 0);
    KTEST_ASSERT(vfs_open_ex("/ktest_d", T_O_RDONLY) < 0);
    KTEST_ASSERT(vfs_open("/ktest_d") < 0);
    /* Its contents survived the attempts. */
    KTEST_ASSERT(vfs_file_size("/ktest_d/keep") != UINT64_MAX);

    /* --- A regular file is not a directory ---
       ext2_lookup searched whatever inode it was standing on, so a file's data
       blocks were parsed as directory entries, and creating "/file/x" wrote a
       directory record over the start of the file. */
    KTEST_ASSERT(vfs_creat("/ktest_acc.txt/x") != 0);
    KTEST_ASSERT(vfs_mkdir("/ktest_acc.txt/d") != 0);
    KTEST_ASSERT(vfs_file_size("/ktest_acc.txt/x") == UINT64_MAX);
    KTEST_ASSERT(vfs_rename("/ktest_d/keep", "/ktest_acc.txt/moved") != 0);
    KTEST_ASSERT(vfs_file_size("/ktest_d/keep") != UINT64_MAX);
    /* The file is intact: same size, same first byte. */
    KTEST_ASSERT(vfs_file_size("/ktest_acc.txt") == 4);
    rd = vfs_open("/ktest_acc.txt");
    KTEST_ASSERT(rd >= 0);
    if (rd >= 0) {
        KTEST_ASSERT(vfs_read(rd, buf, 1) == 1 && buf[0] == 'a');
        vfs_close(rd);
    }

    /* --- A 256-character component is too long, not empty ---
       The length was narrowed to a uint8_t before it was tested, so 256 became
       0: the component was skipped as though it were "//", and as the last
       component the walk stepped past the terminating NUL. */
    static char over[1 + 9 + 256 + 1];
    uint32_t n = 0;
    for (const char *c = "/ktest_d/"; *c; ++c) over[n++] = *c;
    for (uint32_t i = 0; i < 256U; ++i) over[n++] = 'a';
    over[n] = '\0';
    ext2_stat_t st;
    KTEST_ASSERT(vfs_stat(over, &st) != 0);              /* not "/ktest_d" */
    KTEST_ASSERT(vfs_file_size(over) == UINT64_MAX);
    KTEST_ASSERT(vfs_creat(over) != 0);

    /* --- A directory cannot be moved into its own subtree ---
       `mv /t /t/s/x` linked /t beneath its own child and removed the only entry
       that reached it from the root: the whole subtree stayed allocated and
       became unreachable. */
    KTEST_ASSERT(vfs_mkdir("/ktest_d/s") == 0);
    KTEST_ASSERT(vfs_rename("/ktest_d", "/ktest_d/s/x") != 0);
    KTEST_ASSERT(vfs_rename("/ktest_d", "/ktest_d/x") != 0);
    KTEST_ASSERT(vfs_file_size("/ktest_d/keep") != UINT64_MAX);   /* still reachable */

    /* A destination that merely shares a name prefix is a different directory,
       and a real cross-directory move must carry the ".." link with it: the old
       parent loses a link, the new parent gains one. */
    KTEST_ASSERT(vfs_mkdir("/ktest_d2") == 0);
    ext2_stat_t root_before, root_after, d2;
    KTEST_ASSERT(vfs_stat("/", &root_before) == 0);
    KTEST_ASSERT(vfs_rename("/ktest_d", "/ktest_d2/moved") == 0);
    KTEST_ASSERT(vfs_stat("/", &root_after) == 0);
    KTEST_ASSERT(vfs_stat("/ktest_d2", &d2) == 0);
    KTEST_ASSERT(root_after.nlink + 1U == root_before.nlink);
    KTEST_ASSERT(d2.nlink == 3U);                /* ".", its own entry, moved/.. */
    KTEST_ASSERT(vfs_file_size("/ktest_d") == UINT64_MAX);
    KTEST_ASSERT(vfs_file_size("/ktest_d2/moved/keep") != UINT64_MAX);

    /* Clean up; rmdir of each level also proves the counts are consistent
       enough for the tree to be taken apart again. */
    KTEST_ASSERT(vfs_unlink("/ktest_d2/moved/keep") == 0);
    KTEST_ASSERT(vfs_rmdir("/ktest_d2/moved/s") == 0);
    KTEST_ASSERT(vfs_rmdir("/ktest_d2/moved") == 0);
    KTEST_ASSERT(vfs_stat("/ktest_d2", &d2) == 0);
    KTEST_ASSERT(d2.nlink == 2U);
    KTEST_ASSERT(vfs_rmdir("/ktest_d2") == 0);
    KTEST_ASSERT(vfs_unlink("/ktest_acc.txt") == 0);
    /* Both test directories are gone from the root now: one moved out, one
       removed. */
    KTEST_ASSERT(vfs_stat("/", &root_after) == 0);
    KTEST_ASSERT(root_after.nlink + 2U == root_before.nlink);
}

void test_vfs_run(void)
{
    ktest_suite("vfs");

    /* vfs_init must have been called before the test suite runs.
       If no disk is present the suite is skipped gracefully. */
    uint64_t sz = vfs_file_size("/hello.txt");
    if (sz == UINT64_MAX) {
        /* No filesystem mounted or file absent — skip. */
        serial_write("vfs: /hello.txt not found, skipping tests\n");
        return;
    }

    KTEST_ASSERT(sz > 0);

    /* Open the file. */
    int fd = vfs_open("/hello.txt");
    KTEST_ASSERT(fd >= 0);

    if (fd >= 0) {
        /* Allocate a PMM page for the read buffer (must be in the direct map). */
        uint64_t buf_phys = pmm_alloc_page();
        KTEST_ASSERT(buf_phys != PMM_ALLOC_FAILED);

        if (buf_phys != PMM_ALLOC_FAILED) {
            uint8_t *buf = (uint8_t *)(uintptr_t)(vmm_direct_map_base() + buf_phys);
            int64_t n = vfs_read(fd, buf, 4096);
            KTEST_ASSERT(n > 0);
            KTEST_ASSERT((uint64_t)n == sz);

            /* The file must contain the expected content. */
            const char *expect = "Hello from ext2!";
            uint32_t elen = 16;
            KTEST_ASSERT((uint64_t)n >= elen);
            bool match = true;
            for (uint32_t i = 0; i < elen; ++i) {
                if (buf[i] != (uint8_t)expect[i]) { match = false; break; }
            }
            KTEST_ASSERT(match);

            pmm_free_page(buf_phys);
        }

        vfs_close(fd);
    }

    /* Open a non-existent file must return negative. */
    int bad = vfs_open("/no_such_file.txt");
    KTEST_ASSERT(bad < 0);

    /* vfs_creat creates a file; vfs_unlink removes it. */
    int cr = vfs_creat("/ktest_tmp.txt");
    KTEST_ASSERT(cr == 0);
    KTEST_ASSERT(vfs_file_size("/ktest_tmp.txt") != UINT64_MAX);
    vfs_unlink("/ktest_tmp.txt");
    KTEST_ASSERT(vfs_file_size("/ktest_tmp.txt") == UINT64_MAX);

    /* vfs_rename moves a file; old path disappears, new path appears. */
    vfs_creat("/ktest_rename_src.txt");
    KTEST_ASSERT(vfs_file_size("/ktest_rename_src.txt") != UINT64_MAX);
    int rv = vfs_rename("/ktest_rename_src.txt", "/ktest_rename_dst.txt");
    KTEST_ASSERT(rv == 0);
    KTEST_ASSERT(vfs_file_size("/ktest_rename_src.txt") == UINT64_MAX);
    KTEST_ASSERT(vfs_file_size("/ktest_rename_dst.txt") != UINT64_MAX);

    /* Self-rename must be a no-op — file must survive. */
    rv = vfs_rename("/ktest_rename_dst.txt", "/ktest_rename_dst.txt");
    KTEST_ASSERT(rv == 0);
    KTEST_ASSERT(vfs_file_size("/ktest_rename_dst.txt") != UINT64_MAX);

    vfs_unlink("/ktest_rename_dst.txt");

    /* ---- Relative / normalized path resolution (Phase 1c) ------------------
       The kernel cwd is "/", so each of these must resolve to /hello.txt. */
    KTEST_ASSERT(vfs_file_size("hello.txt")        == sz);  /* relative      */
    KTEST_ASSERT(vfs_file_size("/./hello.txt")     == sz);  /* "." collapse  */
    KTEST_ASSERT(vfs_file_size("/a/../hello.txt")  == sz);  /* ".." collapse */
    KTEST_ASSERT(vfs_file_size("//hello.txt")      == sz);  /* double slash  */
    KTEST_ASSERT(vfs_file_size("/../hello.txt")    == sz);  /* ".." at root  */

    /* ---- Overlong paths must be refused, not overflow a kernel stack buffer --
       path_split() copies the parent prefix into a 256-byte stack buffer, but
       paths arrive here up to 511 bytes and the kernel is built
       -fno-stack-protector.  A ~400-character parent used to smash the stack of
       whichever thread called mkdir/creat/unlink/rename.  Each of these must
       fail cleanly and leave the system standing -- reaching the assertions
       below at all is most of the test. */
    static char longpath[480];
    longpath[0] = '/';
    for (uint32_t i = 1; i < sizeof(longpath) - 3; ++i) longpath[i] = 'a';
    longpath[sizeof(longpath) - 3] = '/';
    longpath[sizeof(longpath) - 2] = 'x';
    longpath[sizeof(longpath) - 1] = '\0';

    KTEST_ASSERT(vfs_mkdir(longpath)  != 0);
    KTEST_ASSERT(vfs_creat(longpath)  != 0);
    KTEST_ASSERT(vfs_unlink(longpath) != 0);
    KTEST_ASSERT(vfs_rename(longpath, "/ktest_nope.txt") != 0);
    KTEST_ASSERT(vfs_rename("/hello.txt", longpath)      != 0);
    /* The real file must be untouched by all of that. */
    KTEST_ASSERT(vfs_file_size("/hello.txt") == sz);

    /* ---- rmdir, and unlink's refusal to eat a directory --------------------
       ext2_unlink had no directory check: it took the link count 2 -> 1, left
       "." and ".." in place, never decremented the parent, and leaked every
       block the directory owned. */
    KTEST_ASSERT(vfs_mkdir("/ktest_dir") == 0);

    /* A directory is not unlinkable. */
    KTEST_ASSERT(vfs_unlink("/ktest_dir") != 0);
    /* ...and it is still there afterwards. */
    KTEST_ASSERT(vfs_mkdir("/ktest_dir") != 0);   /* already exists */

    /* A non-empty directory cannot be rmdir'd. */
    KTEST_ASSERT(vfs_creat("/ktest_dir/f.txt") == 0);
    KTEST_ASSERT(vfs_rmdir("/ktest_dir") != 0);

    /* Empty it, and rmdir succeeds. */
    KTEST_ASSERT(vfs_unlink("/ktest_dir/f.txt") == 0);
    KTEST_ASSERT(vfs_rmdir("/ktest_dir") == 0);
    /* Gone: it can be created again. */
    KTEST_ASSERT(vfs_mkdir("/ktest_dir") == 0);
    KTEST_ASSERT(vfs_rmdir("/ktest_dir") == 0);

    /* rmdir must refuse a regular file and the root directory. */
    KTEST_ASSERT(vfs_rmdir("/hello.txt") != 0);
    KTEST_ASSERT(vfs_rmdir("/") != 0);
    KTEST_ASSERT(vfs_file_size("/hello.txt") == sz);

    /* ---- A directory must work past its twelfth block ----------------------
       Directory walks used to stop at the 12 direct blocks, so once a directory
       grew past ~12 KiB new files were still created but became invisible to
       lookup and listing, and dir_add_entry started failing after freeing the
       block it had just allocated.  Long names fill blocks quickly, so this
       crosses the boundary in a couple of hundred entries rather than a
       thousand. */
    {
        /* 60-char leaf: an 8-byte dirent header plus 60 bytes of name is 68,
           so about 15 fit per 1 KiB block and ~190 entries pass 12 blocks. */
        const char *pad = "_padding_to_make_this_name_long_enough_to_fill_blocks";
        char path[128];
        const uint32_t N = 200;
        uint32_t created = 0;

        KTEST_ASSERT(vfs_mkdir("/ktest_big") == 0);

        for (uint32_t i = 0; i < N; ++i) {
            /* "/ktest_big/f<NNN>_<pad>" */
            uint32_t n = 0;
            const char *pfx = "/ktest_big/f";
            for (const char *c = pfx; *c; ++c) path[n++] = *c;
            path[n++] = (char)('0' + (i / 100) % 10);
            path[n++] = (char)('0' + (i / 10) % 10);
            path[n++] = (char)('0' + i % 10);
            for (const char *c = pad; *c; ++c) path[n++] = *c;
            path[n] = '\0';
            if (vfs_creat(path) == 0) created++;
        }
        /* Every create must succeed -- the old code began failing partway. */
        KTEST_ASSERT(created == N);

        /* The last one must be findable: this is the lookup path past block 12. */
        KTEST_ASSERT(vfs_file_size(path) != UINT64_MAX);

        /* And listing must report all of them, not just the first ~180. */
        static char big[64 * 1024];
        uint32_t got = vfs_listdir("/ktest_big", big, sizeof(big), 0);
        KTEST_ASSERT(got > 0);
        uint32_t lines = 0;
        for (uint32_t k = 0; k < got; ++k) if (big[k] == '\n') lines++;
        KTEST_ASSERT(lines == N);

        /* Clean up: also exercises removing a directory that grew an indirect
           block, whose block must be freed by free_inode_blocks. */
        for (uint32_t i = 0; i < N; ++i) {
            uint32_t n = 0;
            const char *pfx = "/ktest_big/f";
            for (const char *c = pfx; *c; ++c) path[n++] = *c;
            path[n++] = (char)('0' + (i / 100) % 10);
            path[n++] = (char)('0' + (i / 10) % 10);
            path[n++] = (char)('0' + i % 10);
            for (const char *c = pad; *c; ++c) path[n++] = *c;
            path[n] = '\0';
            vfs_unlink(path);
        }
        KTEST_ASSERT(vfs_rmdir("/ktest_big") == 0);
    }

    test_vfs_access_and_types(sz);

    test_vfs_concurrency();
}
