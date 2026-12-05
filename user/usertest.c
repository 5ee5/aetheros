/* Ring-3 ABI checks for aetheros-rs, built against the reference tinylibc
   with the reference flags. Not part of the reference userland. */
#include <stdio.h>
#include <string.h>
#include <unistd.h>

static int failures;

static void check(int ok, const char *what)
{
    if (!ok) {
        printf("usertest: FAIL %s\n", what);
        failures++;
    }
}

static long raw_syscall3(long nr, long a, long b, long c)
{
    long r;
    __asm__ volatile("syscall" : "=a"(r) : "0"(nr), "D"(a), "S"(b), "d"(c) : "rcx", "r11", "memory");
    return r;
}

/* Every register except rax/rcx/r11 must survive a syscall. */
static int registers_preserved(void)
{
    static unsigned long in[12], out[12];
    for (int i = 0; i < 12; i++)
        in[i] = 0x1111111111111111UL * (unsigned long)(i + 1);
    /* Operands may live in any register we overwrite, so park both pointers
       first: `out` on the stack, `in` in r11 (clobbered by syscall anyway). */
    __asm__ volatile(
        "push %[out]\n"
        "mov %[in], %%r11\n"
        "push %%rbp\n"
        "push %%rbx\n"
        "push %%r12\n"
        "push %%r13\n"
        "push %%r14\n"
        "push %%r15\n"
        "mov 0(%%r11), %%rbx\n"
        "mov 8(%%r11), %%rbp\n"
        "mov 16(%%r11), %%rdi\n"
        "mov 24(%%r11), %%rsi\n"
        "mov 32(%%r11), %%rdx\n"
        "mov 40(%%r11), %%r8\n"
        "mov 48(%%r11), %%r9\n"
        "mov 56(%%r11), %%r10\n"
        "mov 64(%%r11), %%r12\n"
        "mov 72(%%r11), %%r13\n"
        "mov 80(%%r11), %%r14\n"
        "mov 88(%%r11), %%r15\n"
        "mov $39, %%eax\n"
        "syscall\n"
        "mov 48(%%rsp), %%rax\n"
        "mov %%rbx, 0(%%rax)\n"
        "mov %%rbp, 8(%%rax)\n"
        "mov %%rdi, 16(%%rax)\n"
        "mov %%rsi, 24(%%rax)\n"
        "mov %%rdx, 32(%%rax)\n"
        "mov %%r8, 40(%%rax)\n"
        "mov %%r9, 48(%%rax)\n"
        "mov %%r10, 56(%%rax)\n"
        "mov %%r12, 64(%%rax)\n"
        "mov %%r13, 72(%%rax)\n"
        "mov %%r14, 80(%%rax)\n"
        "mov %%r15, 88(%%rax)\n"
        "pop %%r15\n"
        "pop %%r14\n"
        "pop %%r13\n"
        "pop %%r12\n"
        "pop %%rbx\n"
        "pop %%rbp\n"
        "add $8, %%rsp\n"
        :
        : [in] "r"(in), [out] "r"(out)
        : "rax", "rcx", "rdx", "rsi", "rdi", "r8", "r9", "r10", "r11", "memory");
    for (int i = 0; i < 12; i++)
        if (in[i] != out[i]) return 0;
    return 1;
}

int main(int argc, char **argv)
{
    if (argc > 1 && strcmp(argv[1], "quiet") == 0)
        return 0;
    if (argc > 1 && strcmp(argv[1], "spin") == 0) {
        printf("usertest: spinning\n");
        for (;;)
            __asm__ volatile("" ::: "memory");
    }
    if (argc > 1 && strcmp(argv[1], "fault") == 0) {
        *(volatile int *)0 = 1;
        return 1;
    }
    if (argc > 1 && strcmp(argv[1], "kernel-read") == 0) {
        return *(volatile int *)0xffffffff80000000UL;
    }
    if (argc > 1 && strcmp(argv[1], "privileged") == 0) {
        __asm__ volatile("hlt");
        return 1;
    }

    printf("usertest: argc=%d", argc);
    for (int i = 0; i < argc; i++)
        printf(" [%s]", argv[i]);
    printf("\n");

    check(write(1, (void *)0x1000, 4) == -14, "write from unmapped user page");
    check(write(1, (void *)0xffff800000000000UL, 4) == -14, "write from kernel address");
    check(write(1, (void *)0x7ffffffffffeUL, 16) == -14, "write across the user limit");
    check(read(0, (void *)0xffffffff80000000UL, 8) == -14, "read into kernel address");
    check(write(5, "x", 1) == -9, "write to a closed fd");
    check(raw_syscall3(9999, 0, 0, 0) == -38, "unknown syscall");
    check(waitpid(12345, 0, 0) == -10, "waitpid on a non-child");
    check(getpid() > 0, "getpid");
    check(registers_preserved(), "registers preserved across syscall");

    /* Stack and data are usable and distinct per process. */
    static char big[64 * 1024];
    memset(big, 0x5a, sizeof(big));
    check(big[sizeof(big) - 1] == 0x5a, "bss writable");

    if (failures == 0)
        printf("usertest: ok\n");
    return failures ? 1 : 7;
}
