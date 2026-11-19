/* Проверка сигналов Linux-процесса. Первый аргумент выбирает режим; успех режима - код 42.
 * Режимы завершения сигналом проверяют код выхода `128 + номер` со стороны клиента. */
#define _GNU_SOURCE
#include <errno.h>
#include <setjmp.h>
#include <signal.h>
#include <stdint.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/syscall.h>
#include <ucontext.h>
#include <unistd.h>

enum {
    UNKNOWN_MODE = 1,
    CHECK_FAILED,
    PASSED = 42,
};

#define PAGE 4096UL
#define ALTSTACK_BYTES 16384UL
#define PRESERVED_X9 0x5eedcafe12345678UL
#define SUPERVISOR_CALL 0xd4000001U

static volatile sig_atomic_t usr1_count, usr2_count, trap_count;
static volatile sig_atomic_t last_code, mask_has_usr1, mask_has_usr2, altstack_eperm;
static volatile uintptr_t last_pc, last_lr, last_addr, handler_sp, nested_sp, trap_target;
static sigjmp_buf jump_env;

long kill_site(long pid, long sig);
extern const unsigned int kill_site_instruction;

__asm__(
    ".text\n"
    ".globl kill_site\n"
    ".type kill_site, %function\n"
    "kill_site:\n"
    "    mov x8, #129\n" /* SYS_kill */
    ".globl kill_site_instruction\n"
    "kill_site_instruction:\n"
    "    svc #0\n"
    "    ret\n"
    ".size kill_site, . - kill_site\n");

static int checked(int passed)
{
    return passed ? PASSED : CHECK_FAILED;
}

static void on_usr1_info(int sig, siginfo_t *info, void *ucontext)
{
    (void)sig;
    usr1_count++;
    last_code = info->si_code;
    ucontext_t *ctx = (ucontext_t *)ucontext;
    last_pc = (uintptr_t)ctx->uc_mcontext.pc;
    last_lr = (uintptr_t)ctx->uc_mcontext.regs[30];
}

static void on_usr2(int sig)
{
    (void)sig;
    usr2_count++;
}

static void on_mask_check(int sig)
{
    (void)sig;
    sigset_t current;
    if (sigprocmask(SIG_SETMASK, NULL, &current) == 0) {
        mask_has_usr1 = sigismember(&current, SIGUSR1) == 1;
        mask_has_usr2 = sigismember(&current, SIGUSR2) == 1;
    }
    usr1_count++;
}

static void on_segv_jump(int sig, siginfo_t *info, void *ucontext)
{
    (void)sig;
    (void)ucontext;
    last_code = info->si_code;
    last_addr = (uintptr_t)info->si_addr;
    siglongjmp(jump_env, 1);
}

static void on_segv_pc_jump(int sig, siginfo_t *info, void *ucontext)
{
    (void)sig;
    last_addr = (uintptr_t)info->si_addr;
    last_pc = (uintptr_t)((ucontext_t *)ucontext)->uc_mcontext.pc;
    siglongjmp(jump_env, 1);
}

static void on_trap_advance(int sig, siginfo_t *info, void *ucontext)
{
    (void)sig;
    trap_count++;
    last_code = info->si_code;
    last_addr = (uintptr_t)info->si_addr;
    ucontext_t *ctx = (ucontext_t *)ucontext;
    last_pc = (uintptr_t)ctx->uc_mcontext.pc;
    ctx->uc_mcontext.pc = (unsigned long)ctx->uc_mcontext.pc + 4;
}

static void on_nested_usr2(int sig)
{
    (void)sig;
    volatile char inner = 2;
    nested_sp = (uintptr_t)&inner;
    usr2_count++;
}

static void on_altstack(int sig)
{
    (void)sig;
    volatile char marker = 1;
    handler_sp = (uintptr_t)&marker;

    static char replacement[ALTSTACK_BYTES];
    stack_t next = {.ss_sp = replacement, .ss_flags = 0, .ss_size = sizeof replacement};
    errno = 0;
    if (sigaltstack(&next, NULL) == -1 && errno == EPERM)
        altstack_eperm = 1;
    /* Вложенный сигнал на альтернативном стеке получает `SS_ONSTACK` в `uc_stack` и продолжает
     * тот же стек без сброса к вершине. */
    (void)raise(SIGUSR2);
}

static void on_corrupt_frame(int sig, siginfo_t *info, void *ucontext)
{
    (void)sig;
    (void)info;
    memset(((ucontext_t *)ucontext)->uc_mcontext.__reserved, 0, 16);
}

static void on_clobber_x9(int sig)
{
    (void)sig;
    __asm__ volatile("mov x9, #0xdead" ::: "x9");
    usr1_count++;
}

static int install_handler(int sig, void (*fn)(int), int flags, const sigset_t *mask)
{
    struct sigaction sa;
    memset(&sa, 0, sizeof sa);
    sa.sa_handler = fn;
    sa.sa_flags = flags;
    if (mask != NULL)
        sa.sa_mask = *mask;
    else
        sigemptyset(&sa.sa_mask);
    return sigaction(sig, &sa, NULL);
}

static int install_siginfo(int sig, void (*fn)(int, siginfo_t *, void *), int flags)
{
    struct sigaction sa;
    memset(&sa, 0, sizeof sa);
    sa.sa_sigaction = fn;
    sa.sa_flags = flags | SA_SIGINFO;
    sigemptyset(&sa.sa_mask);
    return sigaction(sig, &sa, NULL);
}

static int mode_pids(void)
{
    pid_t pid = (pid_t)syscall(SYS_getpid);
    pid_t tid = (pid_t)syscall(SYS_gettid);
    if (pid <= 0 || tid != pid || getpid() != pid)
        return CHECK_FAILED;
    char line[32], digits[16];
    int len = 0, n = 0;
    for (pid_t value = pid; value > 0; value /= 10)
        digits[n++] = (char)('0' + (value % 10));
    while (n > 0)
        line[len++] = digits[--n];
    line[len++] = '\n';
    return checked(write(STDOUT_FILENO, line, (size_t)len) == len);
}

static int mode_action_mask(void)
{
    struct sigaction first, previous, dfl;
    memset(&first, 0, sizeof first);
    first.sa_sigaction = on_usr1_info;
    first.sa_flags = SA_SIGINFO | SA_NODEFER;
    sigemptyset(&first.sa_mask);
    sigaddset(&first.sa_mask, SIGUSR2);
    if (sigaction(SIGUSR1, &first, NULL) != 0)
        return CHECK_FAILED;

    memset(&dfl, 0, sizeof dfl);
    dfl.sa_handler = SIG_DFL;
    sigemptyset(&dfl.sa_mask);
    if (sigaction(SIGUSR1, &dfl, &previous) != 0)
        return CHECK_FAILED;
    if (previous.sa_sigaction != on_usr1_info ||
        (previous.sa_flags & (SA_SIGINFO | SA_NODEFER)) != (SA_SIGINFO | SA_NODEFER) ||
        sigismember(&previous.sa_mask, SIGUSR2) != 1)
        return CHECK_FAILED;

    int bad_calls =
        (syscall(SYS_rt_sigaction, SIGKILL, &dfl, NULL, 8) == -1 && errno == EINVAL) &&
        (errno = 0, syscall(SYS_rt_sigaction, SIGSTOP, &dfl, NULL, 8) == -1 && errno == EINVAL) &&
        (errno = 0, syscall(SYS_rt_sigaction, 0, NULL, NULL, 8) == -1 && errno == EINVAL) &&
        (errno = 0, syscall(SYS_rt_sigaction, 65, NULL, NULL, 8) == -1 && errno == EINVAL) &&
        (errno = 0, syscall(SYS_rt_sigaction, SIGUSR1, NULL, NULL, 4) == -1 && errno == EINVAL);
    if (!bad_calls)
        return CHECK_FAILED;

    uint64_t ask = (1ULL << (SIGKILL - 1)) | (1ULL << (SIGSTOP - 1)) | (1ULL << (SIGUSR1 - 1));
    uint64_t current = 0, clean = 0;
    if (syscall(SYS_rt_sigprocmask, SIG_SETMASK, &ask, NULL, 8) != 0 ||
        syscall(SYS_rt_sigprocmask, SIG_SETMASK, NULL, &current, 8) != 0)
        return CHECK_FAILED;
    (void)syscall(SYS_rt_sigprocmask, SIG_SETMASK, &clean, NULL, 8);
    return checked(current == (1ULL << (SIGUSR1 - 1)));
}

static int mode_raise(void)
{
    usr1_count = 0;
    last_code = 0;
    last_pc = 0;
    last_lr = 0;
    if (install_siginfo(SIGUSR1, on_usr1_info, 0) != 0 || raise(SIGUSR1) != 0)
        return CHECK_FAILED;
    uintptr_t fn = (uintptr_t)&raise;
    /* `raise` в musl маскирует сигналы и доставляет их в `__restore_sigs`, куда `raise`
     * передаёт управление с возвратом в `x30` либо хвостовым переходом. */
    int in_raise = (last_pc >= fn && last_pc < fn + 256) || (last_lr >= fn && last_lr < fn + 256);
    return checked(usr1_count == 1 && last_code == SI_TKILL && last_pc != 0 && in_raise);
}

static int mode_block_pending(void)
{
    usr1_count = 0;
    if (install_siginfo(SIGUSR1, on_usr1_info, 0) != 0)
        return CHECK_FAILED;
    sigset_t set, pending;
    sigemptyset(&set);
    sigaddset(&set, SIGUSR1);
    if (sigprocmask(SIG_BLOCK, &set, NULL) != 0 || raise(SIGUSR1) != 0 || usr1_count != 0)
        return CHECK_FAILED;
    if (sigpending(&pending) != 0 || sigismember(&pending, SIGUSR1) != 1)
        return CHECK_FAILED;
    if (install_handler(SIGUSR1, SIG_IGN, 0, NULL) != 0)
        return CHECK_FAILED;
    if (sigpending(&pending) != 0 || sigismember(&pending, SIGUSR1) != 0)
        return CHECK_FAILED;
    if (install_siginfo(SIGUSR1, on_usr1_info, 0) != 0 || kill(getpid(), SIGUSR1) != 0 ||
        usr1_count != 0)
        return CHECK_FAILED;
    if (sigprocmask(SIG_UNBLOCK, &set, NULL) != 0)
        return CHECK_FAILED;
    return checked(usr1_count == 1 && last_code == SI_USER);
}

static int mode_two_pending(void)
{
    usr1_count = 0;
    usr2_count = 0;
    if (install_siginfo(SIGUSR1, on_usr1_info, 0) != 0 ||
        install_handler(SIGUSR2, on_usr2, 0, NULL) != 0)
        return CHECK_FAILED;
    sigset_t set;
    sigemptyset(&set);
    sigaddset(&set, SIGUSR1);
    sigaddset(&set, SIGUSR2);
    if (sigprocmask(SIG_BLOCK, &set, NULL) != 0)
        return CHECK_FAILED;
    if (raise(SIGUSR2) != 0 || raise(SIGUSR1) != 0 || raise(SIGUSR1) != 0)
        return CHECK_FAILED;
    if (usr1_count != 0 || usr2_count != 0 || sigprocmask(SIG_UNBLOCK, &set, NULL) != 0)
        return CHECK_FAILED;
    return checked(usr1_count == 1 && usr2_count == 1);
}

static int mode_handler_mask(void)
{
    usr1_count = 0;
    mask_has_usr1 = 0;
    mask_has_usr2 = 0;
    sigset_t extra, after;
    sigemptyset(&extra);
    sigaddset(&extra, SIGUSR2);
    if (install_handler(SIGUSR1, on_mask_check, 0, &extra) != 0 || raise(SIGUSR1) != 0 ||
        sigprocmask(SIG_SETMASK, NULL, &after) != 0)
        return CHECK_FAILED;
    return checked(usr1_count == 1 && mask_has_usr1 == 1 && mask_has_usr2 == 1 &&
                   sigismember(&after, SIGUSR1) == 0 && sigismember(&after, SIGUSR2) == 0);
}

static int mode_nodefer(void)
{
    usr1_count = 0;
    mask_has_usr1 = 1;
    if (install_handler(SIGUSR1, on_mask_check, SA_NODEFER, NULL) != 0 || raise(SIGUSR1) != 0)
        return CHECK_FAILED;
    return checked(usr1_count == 1 && mask_has_usr1 == 0);
}

static int mode_resethand(void)
{
    usr1_count = 0;
    if (install_handler(SIGUSR1, on_mask_check, SA_RESETHAND, NULL) != 0 || raise(SIGUSR1) != 0 ||
        usr1_count != 1)
        return CHECK_FAILED;
    (void)raise(SIGUSR1);
    return CHECK_FAILED;
}

static int mode_segv_jump(void)
{
    last_code = 0;
    last_addr = 1;
    if (install_siginfo(SIGSEGV, on_segv_jump, 0) != 0)
        return CHECK_FAILED;
    if (sigsetjmp(jump_env, 1) == 0) {
        volatile int *null = (volatile int *)0;
        (void)*null;
        return CHECK_FAILED;
    }
    return checked(last_code == SEGV_MAPERR && last_addr == 0);
}

static int mode_segv_accerr(void)
{
    void *page = mmap(NULL, PAGE, PROT_READ, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    if (page == MAP_FAILED || install_siginfo(SIGSEGV, on_segv_jump, 0) != 0)
        return CHECK_FAILED;
    last_code = 0;
    last_addr = 0;
    if (sigsetjmp(jump_env, 1) == 0) {
        *(volatile char *)page = 1;
        return CHECK_FAILED;
    }
    return checked(last_code == SEGV_ACCERR && last_addr == (uintptr_t)page);
}

static int mode_segv_blocked(void)
{
    sigset_t set;
    sigemptyset(&set);
    sigaddset(&set, SIGSEGV);
    if (install_siginfo(SIGSEGV, on_segv_jump, 0) != 0 || sigprocmask(SIG_BLOCK, &set, NULL) != 0)
        return CHECK_FAILED;
    volatile int *null = (volatile int *)0;
    (void)*null;
    return CHECK_FAILED;
}

static int mode_ill_trap(void)
{
    last_code = 0;
    last_addr = 0;
    trap_target = 0;
    if (install_siginfo(SIGILL, on_segv_jump, 0) != 0)
        return CHECK_FAILED;
    if (sigsetjmp(jump_env, 1) == 0) {
        uintptr_t udf_pc = 0;
        __asm__ volatile("adr %[pc], 1f\n\tstr %[pc], [%[slot]]\n\t1: udf #0\n\t"
                         : [pc] "=&r"(udf_pc)
                         : [slot] "r"(&trap_target)
                         : "memory");
        return CHECK_FAILED;
    }
    if (last_code != ILL_ILLOPC || last_addr != trap_target || trap_target == 0)
        return CHECK_FAILED;

    trap_count = 0;
    last_code = 0;
    last_addr = 0;
    last_pc = 0;
    if (install_siginfo(SIGTRAP, on_trap_advance, 0) != 0)
        return CHECK_FAILED;
    uintptr_t brk_pc = 0;
    __asm__ volatile("adr %[pc], 1f\n\t1: brk #1\n\t" : [pc] "=&r"(brk_pc));
    return checked(trap_count == 1 && last_code == TRAP_BRKPT && last_addr == brk_pc &&
                   last_pc == brk_pc);
}

static int mode_altstack(void)
{
    static char alt[ALTSTACK_BYTES];
    stack_t small = {.ss_sp = alt, .ss_flags = 0, .ss_size = 5119};
    stack_t min_kernel = {.ss_sp = alt, .ss_flags = 0, .ss_size = 5120};
    stack_t bad_flags = {.ss_sp = alt, .ss_flags = 0x40, .ss_size = sizeof alt};
    if (syscall(SYS_sigaltstack, &small, NULL) != -1 || errno != ENOMEM)
        return CHECK_FAILED;
    if (syscall(SYS_sigaltstack, &min_kernel, NULL) != 0)
        return CHECK_FAILED;
    errno = 0;
    if (syscall(SYS_sigaltstack, &bad_flags, NULL) != -1 || errno != EINVAL)
        return CHECK_FAILED;

    stack_t ss = {.ss_sp = alt, .ss_flags = 0, .ss_size = sizeof alt};
    if (sigaltstack(&ss, NULL) != 0)
        return CHECK_FAILED;
    handler_sp = 0;
    nested_sp = 0;
    usr2_count = 0;
    altstack_eperm = 0;
    if (install_handler(SIGUSR2, on_nested_usr2, SA_ONSTACK, NULL) != 0 ||
        install_handler(SIGUSR1, on_altstack, SA_ONSTACK, NULL) != 0 || raise(SIGUSR1) != 0)
        return CHECK_FAILED;

    uintptr_t base = (uintptr_t)alt;
    return checked(handler_sp >= base && handler_sp < base + sizeof alt && nested_sp >= base &&
                   nested_sp < handler_sp && usr2_count == 1 && altstack_eperm == 1);
}

static int mode_corrupt_frame(void)
{
    if (install_siginfo(SIGUSR1, on_corrupt_frame, 0) != 0)
        return CHECK_FAILED;
    (void)raise(SIGUSR1);
    return CHECK_FAILED;
}

static int mode_preserve_reg(void)
{
    usr1_count = 0;
    if (install_handler(SIGUSR1, on_clobber_x9, 0, NULL) != 0)
        return CHECK_FAILED;
    long pid = syscall(SYS_getpid), ret = -1;
    unsigned long kept = 0;
    __asm__ volatile(
        "mov x9, %[seed]\n\tmov x0, %[pid]\n\tmov x1, %[sig]\n\tmov x8, %[nr]\n\tsvc #0\n\t"
        "mov %[ret], x0\n\tmov %[kept], x9\n\t"
        : [ret] "=&r"(ret), [kept] "=&r"(kept)
        : [seed] "r"(PRESERVED_X9), [pid] "r"(pid), [sig] "r"((long)SIGUSR1), [nr] "i"(SYS_tkill)
        : "x0", "x1", "x8", "x9", "memory");
    return checked(ret == 0 && usr1_count == 1 && kept == PRESERVED_X9);
}

static int mode_replaced_site(void)
{
    usr1_count = 0;
    if (install_siginfo(SIGUSR1, on_usr1_info, 0) != 0)
        return CHECK_FAILED;
    long pid = syscall(SYS_getpid);
    /* Нулевой сигнал только проверяет адресата, и первый вызов заменяет место. */
    volatile const unsigned int *site = &kill_site_instruction;
    if (kill_site(pid, 0) != 0 || *site == SUPERVISOR_CALL)
        return CHECK_FAILED;

    /* Оба обработчика возвращаются через одно место `rt_sigreturn` в musl. */
    uintptr_t after_site = (uintptr_t)&kill_site_instruction + 4;
    for (int round = 1; round <= 2; round++) {
        last_pc = 0;
        if (kill_site(pid, SIGUSR1) != 0 || usr1_count != round || last_pc != after_site)
            return CHECK_FAILED;
    }
    return PASSED;
}

static int mode_stub_fault(void)
{
    static char alt[ALTSTACK_BYTES];
    stack_t ss = {.ss_sp = alt, .ss_flags = 0, .ss_size = sizeof alt};
    long pid = syscall(SYS_getpid);
    volatile const unsigned int *site = &kill_site_instruction;
    if (sigaltstack(&ss, NULL) != 0 ||
        install_siginfo(SIGSEGV, on_segv_pc_jump, SA_ONSTACK) != 0 || kill_site(pid, 0) != 0 ||
        *site == SUPERVISOR_CALL)
        return CHECK_FAILED;

    long result = -1;
    if (sigsetjmp(jump_env, 1) == 0) {
        __asm__ volatile("mov x19, sp\n\tmov x9, #0\n\tmov sp, x9\n\t"
                         "mov x0, %[pid]\n\tmov x1, #0\n\tmov x8, %[nr]\n\t"
                         "bl kill_site_instruction\n\tmov sp, x19\n\tmov %[result], x0\n\t"
                         : [result] "=r"(result)
                         : [pid] "r"(pid), [nr] "i"(SYS_kill)
                         : "x0", "x1", "x8", "x9", "x19", "x30", "memory");
        return checked(result == 0);
    }
    return CHECK_FAILED;
}

static int mode_foreign_pid(void)
{
    pid_t self = getpid();
    return checked(
        kill(self, 0) == 0 && (errno = 0, kill(self + 1000, SIGUSR1) == -1 && errno == ESRCH) &&
        (errno = 0, syscall(SYS_tkill, self + 1000, SIGUSR1) == -1 && errno == ESRCH) &&
        (errno = 0, syscall(SYS_tgkill, self, self + 1000, SIGUSR1) == -1 && errno == ESRCH));
}

static int mode_stack_overflow(void)
{
    void *unmapped = mmap(NULL, 4 * PAGE, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    if (unmapped == MAP_FAILED || munmap(unmapped, 4 * PAGE) != 0)
        return CHECK_FAILED;
    if (install_handler(SIGUSR1, on_usr2, 0, NULL) != 0)
        return CHECK_FAILED;
    long pid = syscall(SYS_getpid);
    uintptr_t bad_sp = (uintptr_t)unmapped + 4 * PAGE;
    __asm__ volatile("mov x0, %[pid]\n\tmov x1, %[sig]\n\tmov x8, %[nr]\n\tmov sp, %[sp]\n\tsvc #0\n\t"
                     :
                     : [pid] "r"(pid), [sig] "r"((long)SIGUSR1), [nr] "i"(SYS_tkill), [sp] "r"(bad_sp)
                     : "x0", "x1", "x8");
    return CHECK_FAILED;
}

int main(int argc, char **argv)
{
    if (argc != 2)
        return UNKNOWN_MODE;
    const char *mode = argv[1];
    errno = 0;

    if (strcmp(mode, "pids") == 0)
        return mode_pids();
    if (strcmp(mode, "action-mask") == 0)
        return mode_action_mask();
    if (strcmp(mode, "raise") == 0)
        return mode_raise();
    if (strcmp(mode, "block-pending") == 0)
        return mode_block_pending();
    if (strcmp(mode, "two-pending") == 0)
        return mode_two_pending();
    if (strcmp(mode, "handler-mask") == 0)
        return mode_handler_mask();
    if (strcmp(mode, "nodefer") == 0)
        return mode_nodefer();
    if (strcmp(mode, "resethand") == 0)
        return mode_resethand();
    if (strcmp(mode, "segv-jump") == 0)
        return mode_segv_jump();
    if (strcmp(mode, "segv-accerr") == 0)
        return mode_segv_accerr();
    if (strcmp(mode, "segv-blocked") == 0)
        return mode_segv_blocked();
    if (strcmp(mode, "ill-trap") == 0)
        return mode_ill_trap();
    if (strcmp(mode, "altstack") == 0)
        return mode_altstack();
    if (strcmp(mode, "corrupt-frame") == 0)
        return mode_corrupt_frame();
    if (strcmp(mode, "preserve-reg") == 0)
        return mode_preserve_reg();
    if (strcmp(mode, "abort") == 0)
        abort();
    if (strcmp(mode, "sigchld") == 0)
        return checked(raise(SIGCHLD) == 0 && raise(SIGWINCH) == 0 && raise(SIGURG) == 0 &&
                       raise(SIGCONT) == 0);
    if (strcmp(mode, "sigtstp") == 0)
        return (void)raise(SIGTSTP), CHECK_FAILED;
    if (strcmp(mode, "replaced-site") == 0)
        return mode_replaced_site();
    if (strcmp(mode, "stub-fault") == 0)
        return mode_stub_fault();
    if (strcmp(mode, "foreign-pid") == 0)
        return mode_foreign_pid();
    if (strcmp(mode, "stack-overflow") == 0)
        return mode_stack_overflow();

    return UNKNOWN_MODE;
}
