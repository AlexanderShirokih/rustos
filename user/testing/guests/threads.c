/* Проверка потоков, futex, сигналов между потоками и имени потока (`prctl`) Linux-процесса.
 * Первый аргумент выбирает режим; успех режима - код 42, кроме режимов со своим кодом выхода. */
#define _GNU_SOURCE
#include <errno.h>
#include <pthread.h>
#include <sched.h>
#include <signal.h>
#include <stdint.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/prctl.h>
#include <sys/syscall.h>
#include <time.h>
#include <unistd.h>

enum { UNKNOWN_MODE = 1, CHECK_FAILED, PASSED = 42 };
enum {
    FUTEX_WAIT_OP = 0,
    FUTEX_WAKE_OP_NR = 1,
    FUTEX_CMP_REQUEUE_OP = 4,
    FUTEX_LOCK_PI_OP = 6,
    FUTEX_WAIT_BITSET_OP = 9,
    FUTEX_PRIVATE_BIT = 128,
    FUTEX_CLOCK_REALTIME_BIT = 256,
};

#define CONTENTION_THREADS 4
#define CONTENTION_STEPS 10000

static volatile sig_atomic_t spin_flag;
static volatile pid_t handler_tid;
static volatile int spin_ready, call_errno, main_leaving;
static volatile long call_ret;
static uint32_t park_word;
static int shared_cell, contended_counter, cond_waiting, cond_ready_value;
static struct timespec sleep_rem;
static pthread_mutex_t counter_mutex = PTHREAD_MUTEX_INITIALIZER;
static pthread_mutex_t cond_mutex = PTHREAD_MUTEX_INITIALIZER;
static pthread_cond_t cond_var = PTHREAD_COND_INITIALIZER;

static int checked(int passed) { return passed ? PASSED : CHECK_FAILED; }

static uint64_t monotonic_ns(void)
{
    struct timespec ts;
    if (clock_gettime(CLOCK_MONOTONIC, &ts) != 0)
        _exit(CHECK_FAILED);
    return (uint64_t)ts.tv_sec * 1000000000ULL + (uint64_t)ts.tv_nsec;
}

static void sleep_ms(long millis)
{
    struct timespec req = {.tv_sec = millis / 1000, .tv_nsec = (millis % 1000) * 1000000L};
    while (nanosleep(&req, &req) == -1 && errno == EINTR) {
    }
}

static int install_handler(int sig, void (*fn)(int))
{
    struct sigaction sa = {0};
    sa.sa_handler = fn;
    return sigaction(sig, &sa, NULL);
}

static void on_usr1_record_tid(int sig)
{
    (void)sig;
    handler_tid = (pid_t)syscall(SYS_gettid);
    spin_flag = 1;
}

static int spawn_ready_worker(pthread_t *th, void *(*fn)(void *), void *arg)
{
    spin_ready = 0;
    if (pthread_create(th, NULL, fn, arg) != 0)
        return -1;
    while (!__atomic_load_n(&spin_ready, __ATOMIC_ACQUIRE))
        sched_yield();
    return 0;
}

static void *worker_return_value(void *arg)
{
    return sched_yield() == 0 ? (void *)((uintptr_t)arg + 19) : NULL;
}

static int mode_join(void)
{
    pthread_t th;
    void *result = NULL;
    return checked(pthread_create(&th, NULL, worker_return_value, (void *)(uintptr_t)23) == 0 &&
                   pthread_join(th, &result) == 0 && (uintptr_t)result == 42);
}

static void *worker_write_shared(void *arg)
{
    (void)arg;
    shared_cell = 0x51a4ed;
    return NULL;
}

static int mode_shared(void)
{
    shared_cell = 0;
    pthread_t th;
    return checked(pthread_create(&th, NULL, worker_write_shared, NULL) == 0 &&
                   pthread_join(th, NULL) == 0 && shared_cell == 0x51a4ed);
}

static int mode_fork(void)
{
    errno = 0;
    return checked(fork() == -1 && errno == ENOSYS);
}

struct raw_clone_state {
    volatile int32_t parent_tid, child_tid, observed_child_tid, gettid_value;
    volatile uint32_t done;
};

static long raw_clone_thread(int (*fn)(void *), void *stack_top, int flags, void *arg,
                             int32_t *ptid, void *tls, int32_t *ctid)
{
    register long x0 __asm__("x0") = (unsigned int)flags;
    uintptr_t sp = ((uintptr_t)stack_top & ~(uintptr_t)15) - 16;
    ((uintptr_t *)sp)[0] = (uintptr_t)fn;
    ((uintptr_t *)sp)[1] = (uintptr_t)arg;
    register long x1 __asm__("x1") = (long)sp, x2 __asm__("x2") = (long)ptid;
    register long x3 __asm__("x3") = (long)tls, x4 __asm__("x4") = (long)ctid;
    register long x8 __asm__("x8") = SYS_clone;
    __asm__ volatile("svc #0\n\tcbnz x0, 1f\n\tmov x29, #0\n\tldp x1, x0, [sp], #16\n\t"
                     "blr x1\n\tmov x8, %[exit_nr]\n\tsvc #0\n\t1:\n\t"
                     : "+r"(x0), "+r"(x1), "+r"(x2), "+r"(x3), "+r"(x4), "+r"(x8)
                     : [exit_nr] "i"(SYS_exit)
                     : "cc", "memory");
    return x0;
}

static int raw_clone_entry(void *arg)
{
    struct raw_clone_state *st = (struct raw_clone_state *)arg;
    st->observed_child_tid = st->child_tid;
    register long r8 __asm__("x8") = SYS_gettid, r0 __asm__("x0");
    __asm__ volatile("svc #0" : "=r"(r0) : "r"(r8) : "cc", "memory");
    st->gettid_value = (int32_t)r0;
    __atomic_store_n(&st->done, 1, __ATOMIC_SEQ_CST);
    register long fx0 __asm__("x0") = (long)&st->done;
    register long fx1 __asm__("x1") = FUTEX_WAKE_OP_NR | FUTEX_PRIVATE_BIT;
    register long fx2 __asm__("x2") = 1, fx8 __asm__("x8") = SYS_futex;
    __asm__ volatile("svc #0" : "+r"(fx0) : "r"(fx1), "r"(fx2), "r"(fx8) : "cc", "memory");
    return 0;
}

static int mode_tids(void)
{
    static _Alignas(16) char raw_stack[32768];
    struct raw_clone_state st = {0};
    int flags = CLONE_VM | CLONE_FS | CLONE_FILES | CLONE_SIGHAND | CLONE_THREAD |
                CLONE_SYSVSEM | CLONE_PARENT_SETTID | CLONE_CHILD_SETTID;
    long ret = raw_clone_thread(raw_clone_entry, raw_stack + sizeof raw_stack, flags, &st,
                                (int32_t *)&st.parent_tid, NULL, (int32_t *)&st.child_tid);
    if (ret <= 0)
        return CHECK_FAILED;
    while (__atomic_load_n(&st.done, __ATOMIC_SEQ_CST) == 0)
        (void)syscall(SYS_futex, &st.done, FUTEX_WAIT_OP | FUTEX_PRIVATE_BIT, 0, NULL, 0, 0);
    return checked(st.parent_tid == ret && st.gettid_value == ret &&
                   st.observed_child_tid == ret && ret != getpid());
}

static void *worker_exit_last(void *arg)
{
    (void)arg;
    while (!__atomic_load_n(&main_leaving, __ATOMIC_ACQUIRE))
        sched_yield();
    sleep_ms(30);
    syscall(SYS_exit, 7);
    return NULL;
}

static int mode_main_exit(void)
{
    pthread_t th;
    if (pthread_create(&th, NULL, worker_exit_last, NULL) != 0 || pthread_detach(th) != 0)
        return CHECK_FAILED;
    __atomic_store_n(&main_leaving, 1, __ATOMIC_RELEASE);
    pthread_exit(NULL);
}

static void *worker_exit_group(void *arg)
{
    (void)arg;
    sleep_ms(20);
    _exit(5);
}

static int mode_exit_group(void)
{
    pthread_t th;
    if (pthread_create(&th, NULL, worker_exit_group, NULL) != 0)
        return CHECK_FAILED;
    sleep_ms(10000);
    return CHECK_FAILED;
}

static int mode_futex_wait(void)
{
    uint32_t word = 10, second = 0;
    if ((errno = 0, syscall(SYS_futex, &word, FUTEX_WAIT_OP | FUTEX_PRIVATE_BIT, 11, 0, 0, 0) != -1) ||
        errno != EAGAIN ||
        (errno = 0, syscall(SYS_futex, (void *)((uintptr_t)&word + 2), FUTEX_WAIT_OP, 0, 0, 0, 0) != -1) ||
        errno != EINVAL ||
        (errno = 0, syscall(SYS_futex, (void *)4, FUTEX_WAIT_OP, 0, 0, 0, 0) != -1) || errno != EFAULT ||
        (errno = 0, syscall(SYS_futex, &word, FUTEX_CMP_REQUEUE_OP, 1, 1, &second, 99) != -1) ||
        errno != EAGAIN)
        return CHECK_FAILED;

    struct timespec limit = {.tv_sec = 0, .tv_nsec = 20 * 1000000L}, abs_mono, past_rt = {0};
    uint64_t before = monotonic_ns();
    if ((errno = 0, syscall(SYS_futex, &word, FUTEX_WAIT_OP | FUTEX_PRIVATE_BIT, 10, &limit, 0, 0) != -1) ||
        errno != ETIMEDOUT || monotonic_ns() - before < 20000000ULL ||
        clock_gettime(CLOCK_MONOTONIC, &abs_mono) != 0)
        return CHECK_FAILED;

    abs_mono.tv_nsec += 20 * 1000000L;
    if (abs_mono.tv_nsec >= 1000000000L) {
        abs_mono.tv_sec += 1;
        abs_mono.tv_nsec -= 1000000000L;
    }
    before = monotonic_ns();
    if ((errno = 0, syscall(SYS_futex, &word, FUTEX_WAIT_BITSET_OP | FUTEX_PRIVATE_BIT, 10, &abs_mono, 0, ~0U) != -1) ||
        errno != ETIMEDOUT || monotonic_ns() - before < 20000000ULL)
        return CHECK_FAILED;

    errno = 0;
    return checked(syscall(SYS_futex, &word, FUTEX_WAIT_BITSET_OP | FUTEX_CLOCK_REALTIME_BIT, 10,
                           &past_rt, 0, ~0U) == -1 &&
                   errno == ETIMEDOUT);
}

static void *worker_increment(void *arg)
{
    (void)arg;
    for (int i = 0; i < CONTENTION_STEPS; i++) {
        if (pthread_mutex_lock(&counter_mutex) != 0)
            _exit(CHECK_FAILED);
        contended_counter++;
        if (pthread_mutex_unlock(&counter_mutex) != 0)
            _exit(CHECK_FAILED);
    }
    return NULL;
}

static int mode_mutex(void)
{
    contended_counter = 0;
    pthread_t threads[CONTENTION_THREADS];
    for (int i = 0; i < CONTENTION_THREADS; i++)
        if (pthread_create(&threads[i], NULL, worker_increment, NULL) != 0)
            return CHECK_FAILED;
    for (int i = 0; i < CONTENTION_THREADS; i++)
        if (pthread_join(threads[i], NULL) != 0)
            return CHECK_FAILED;
    return checked(contended_counter == CONTENTION_THREADS * CONTENTION_STEPS);
}

static void *worker_cond_wait(void *arg)
{
    if (pthread_mutex_lock(&cond_mutex) != 0)
        _exit(CHECK_FAILED);
    cond_waiting++;
    while (cond_ready_value == 0)
        if (pthread_cond_wait(&cond_var, &cond_mutex) != 0)
            _exit(CHECK_FAILED);
    *(int *)arg = cond_ready_value;
    if (pthread_mutex_unlock(&cond_mutex) != 0)
        _exit(CHECK_FAILED);
    return NULL;
}

static int mode_condvar(void)
{
    cond_waiting = cond_ready_value = 0;
    int seen[2] = {0, 0};
    pthread_t first, second;
    if (pthread_create(&first, NULL, worker_cond_wait, &seen[0]) != 0 ||
        pthread_create(&second, NULL, worker_cond_wait, &seen[1]) != 0)
        return CHECK_FAILED;
    for (;;) {
        pthread_mutex_lock(&cond_mutex);
        int ready = (cond_waiting == 2);
        pthread_mutex_unlock(&cond_mutex);
        if (ready)
            break;
        sched_yield();
    }
    pthread_mutex_lock(&cond_mutex);
    cond_ready_value = 77;
    pthread_cond_broadcast(&cond_var);
    pthread_mutex_unlock(&cond_mutex);
    return checked(pthread_join(first, NULL) == 0 && pthread_join(second, NULL) == 0 &&
                   seen[0] == 77 && seen[1] == 77);
}

static int mode_futex_pi(void)
{
    uint32_t word = 0;
    errno = 0;
    return checked(syscall(SYS_futex, &word, FUTEX_LOCK_PI_OP, 0, 0, 0, 0) == -1 && errno == ENOSYS);
}

static void *worker_spin_until_signal(void *arg)
{
    *(pid_t *)arg = (pid_t)syscall(SYS_gettid);
    __atomic_store_n(&spin_ready, 1, __ATOMIC_RELEASE);
    while (!spin_flag)
        __asm__ volatile("" ::: "memory");
    return NULL;
}

static int mode_pthread_kill_spin(void)
{
    spin_flag = 0;
    handler_tid = 0;
    pid_t worker_tid = 0;
    pthread_t th;
    if (install_handler(SIGUSR1, on_usr1_record_tid) != 0 ||
        spawn_ready_worker(&th, worker_spin_until_signal, &worker_tid) != 0)
        return CHECK_FAILED;
    sleep_ms(10);
    return checked(pthread_kill(th, SIGUSR1) == 0 && pthread_join(th, NULL) == 0 &&
                   spin_flag == 1 && handler_tid == worker_tid && worker_tid != getpid());
}

static int mode_clone_signal_race(void)
{
    if (install_handler(SIGUSR1, on_usr1_record_tid) != 0)
        return CHECK_FAILED;
    static _Alignas(16) char race_stacks[8][16384];
    int flags = CLONE_VM | CLONE_FS | CLONE_FILES | CLONE_SIGHAND | CLONE_THREAD |
                CLONE_SYSVSEM | CLONE_CHILD_CLEARTID;
    for (int i = 0; i < 8; i++) {
        struct raw_clone_state st = {.child_tid = 1};
        long tid = raw_clone_thread(raw_clone_entry, race_stacks[i] + sizeof race_stacks[i],
                                    flags, &st, NULL, NULL, (int32_t *)&st.child_tid);
        if (tid <= 0)
            return CHECK_FAILED;
        (void)syscall(SYS_tkill, tid, SIGUSR1);
        while (__atomic_load_n(&st.done, __ATOMIC_SEQ_CST) == 0)
            (void)syscall(SYS_futex, &st.done, FUTEX_WAIT_OP | FUTEX_PRIVATE_BIT, 0, NULL, 0, 0);
        while (__atomic_load_n(&st.child_tid, __ATOMIC_SEQ_CST) != 0)
            (void)syscall(SYS_futex, &st.child_tid, FUTEX_WAIT_OP, st.child_tid, NULL, 0, 0);
    }
    return PASSED;
}

static void *worker_unblocked_waiter(void *arg)
{
    *(pid_t *)arg = (pid_t)syscall(SYS_gettid);
    __atomic_store_n(&spin_ready, 1, __ATOMIC_RELEASE);
    while (!spin_flag)
        (void)syscall(SYS_futex, &park_word, FUTEX_WAIT_OP, 0, NULL, 0, 0);
    return NULL;
}

static int mode_kill_mask(void)
{
    spin_flag = 0;
    handler_tid = 0;
    park_word = 0;
    pid_t worker_tid = 0;
    pthread_t th;
    sigset_t block;
    sigemptyset(&block);
    sigaddset(&block, SIGUSR1);
    if (install_handler(SIGUSR1, on_usr1_record_tid) != 0 ||
        spawn_ready_worker(&th, worker_unblocked_waiter, &worker_tid) != 0 ||
        pthread_sigmask(SIG_BLOCK, &block, NULL) != 0 || kill(getpid(), SIGUSR1) != 0 ||
        pthread_join(th, NULL) != 0)
        return CHECK_FAILED;
    return checked(spin_flag == 1 && handler_tid == worker_tid && worker_tid != getpid());
}

static void *worker_futex_eintr(void *arg)
{
    (void)arg;
    __atomic_store_n(&spin_ready, 1, __ATOMIC_RELEASE);
    errno = 0;
    call_ret = syscall(SYS_futex, &park_word, FUTEX_WAIT_OP, 0, NULL, 0, 0);
    call_errno = errno;
    return NULL;
}

static int mode_futex_eintr(void)
{
    spin_flag = 0;
    park_word = 0;
    call_ret = 0;
    call_errno = 0;
    pthread_t th;
    if (install_handler(SIGUSR1, on_usr1_record_tid) != 0 ||
        spawn_ready_worker(&th, worker_futex_eintr, NULL) != 0)
        return CHECK_FAILED;
    sleep_ms(20);
    return checked(pthread_kill(th, SIGUSR1) == 0 && pthread_join(th, NULL) == 0 &&
                   spin_flag == 1 && call_ret == -1 && call_errno == EINTR);
}

static int mode_sigterm_waiter(void)
{
    park_word = 0;
    pthread_t th;
    if (spawn_ready_worker(&th, worker_futex_eintr, NULL) != 0)
        return CHECK_FAILED;
    sleep_ms(20);
    (void)pthread_kill(th, SIGTERM);
    sleep_ms(10000);
    return CHECK_FAILED;
}

static void *worker_sleep_interrupted(void *arg)
{
    (void)arg;
    struct timespec req = {.tv_sec = 10, .tv_nsec = 0};
    memset(&sleep_rem, 0, sizeof sleep_rem);
    __atomic_store_n(&spin_ready, 1, __ATOMIC_RELEASE);
    errno = 0;
    call_ret = nanosleep(&req, &sleep_rem);
    call_errno = errno;
    return NULL;
}

static int mode_sleep_eintr(void)
{
    spin_flag = 0;
    call_ret = 0;
    call_errno = 0;
    pthread_t th;
    if (install_handler(SIGUSR1, on_usr1_record_tid) != 0 ||
        spawn_ready_worker(&th, worker_sleep_interrupted, NULL) != 0)
        return CHECK_FAILED;
    sleep_ms(20);
    return checked(pthread_kill(th, SIGUSR1) == 0 && pthread_join(th, NULL) == 0 &&
                   spin_flag == 1 && call_ret == -1 && call_errno == EINTR &&
                   sleep_rem.tv_sec >= 9);
}

#define COMM_BYTES 16
#define COMM_PAGE 4096

static volatile int comm_go, comm_inherited, comm_own;

/* Имя потока читается целиком: 16 байт, имя и нули до конца. */
static int comm_is(const char *expected)
{
    char name[COMM_BYTES];
    memset(name, '#', sizeof name);
    return prctl(PR_GET_NAME, name, 0, 0, 0) == 0 && name[COMM_BYTES - 1] == 0 &&
           strncmp(name, expected, COMM_BYTES) == 0;
}

static int comm_set(const void *address)
{
    return prctl(PR_SET_NAME, address, 0, 0, 0);
}

static int mode_comm(void)
{
    static const char embedded[] = {'a', 'b', 0, 'c', 'd', 0};
    /* Начальное имя - последний компонент пути программы. */
    if (!comm_is("threads") || comm_set("renamed") != 0 || !comm_is("renamed"))
        return CHECK_FAILED;
    /* Имя длиннее 15 байт усекается, нуль обрывает имя. */
    if (comm_set("0123456789abcdefghij") != 0 || !comm_is("0123456789abcde"))
        return CHECK_FAILED;
    if (comm_set(embedded) != 0 || !comm_is("ab"))
        return CHECK_FAILED;
    return checked(prctl(0x7fff, 0, 0, 0, 0) == -1 && errno == EINVAL);
}

/* Имя читается не дальше нуля и не дальше 15 байт, следующая страница читается только при
 * необходимости. */
static int mode_comm_memory(void)
{
    char *pages = mmap(NULL, 2 * COMM_PAGE, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    if (pages == MAP_FAILED || mprotect(pages + COMM_PAGE, COMM_PAGE, PROT_NONE) != 0)
        return CHECK_FAILED;
    char *edge = pages + COMM_PAGE;
    /* Нуль на этой странице: следующая страница не читается. */
    memcpy(edge - 3, "ab", 3);
    if (comm_set(edge - 3) != 0 || !comm_is("ab"))
        return CHECK_FAILED;
    /* Ровно 15 байт до границы: читать дальше не нужно. */
    memset(edge - 15, 'x', 15);
    if (comm_set(edge - 15) != 0 || !comm_is("xxxxxxxxxxxxxxx"))
        return CHECK_FAILED;
    /* Пять байт без нуля и недоступная страница: отказ без смены имени. */
    memset(edge - 5, 'z', 5);
    if (comm_set(edge - 5) != -1 || errno != EFAULT || !comm_is("xxxxxxxxxxxxxxx"))
        return CHECK_FAILED;
    if (comm_set(NULL) != -1 || errno != EFAULT || !comm_is("xxxxxxxxxxxxxxx"))
        return CHECK_FAILED;
    /* Запись имени в буфер, часть которого недоступна. */
    if (prctl(PR_GET_NAME, edge - 8, 0, 0, 0) != -1 || errno != EFAULT)
        return CHECK_FAILED;
    /* Имя через границу доступных страниц читается целиком до предела 15 байт. */
    if (mprotect(pages + COMM_PAGE, COMM_PAGE, PROT_READ | PROT_WRITE) != 0)
        return CHECK_FAILED;
    memset(edge - 5, 'y', 20);
    if (comm_set(edge - 5) != 0 || !comm_is("yyyyyyyyyyyyyyy"))
        return CHECK_FAILED;
    /* Нуль на второй странице обрывает имя. */
    memcpy(edge - 2, "ab", 2);
    memcpy(edge, "cd", 3);
    return checked(comm_set(edge - 2) == 0 && comm_is("abcd"));
}

static void *worker_comm(void *arg)
{
    (void)arg;
    __atomic_store_n(&spin_ready, 1, __ATOMIC_RELEASE);
    while (!__atomic_load_n(&comm_go, __ATOMIC_ACQUIRE))
        sched_yield();
    /* Имя создателя на момент `clone`, а не на момент чтения. */
    comm_inherited = comm_is("parent");
    comm_own = comm_set("child") == 0 && comm_is("child");
    return NULL;
}

static int mode_comm_threads(void)
{
    pthread_t th;
    comm_go = 0;
    if (comm_set("parent") != 0 || spawn_ready_worker(&th, worker_comm, NULL) != 0)
        return CHECK_FAILED;
    if (comm_set("late") != 0 || !comm_is("late"))
        return CHECK_FAILED;
    __atomic_store_n(&comm_go, 1, __ATOMIC_RELEASE);
    /* Имя потока не влияет на имя создателя. */
    return checked(pthread_join(th, NULL) == 0 && comm_inherited && comm_own && comm_is("late"));
}

int main(int argc, char **argv)
{
    static const struct {
        const char *name;
        int (*run)(void);
    } modes[] = {
        {"join", mode_join},
        {"shared", mode_shared},
        {"fork", mode_fork},
        {"tids", mode_tids},
        {"main-exit", mode_main_exit},
        {"exit-group", mode_exit_group},
        {"futex-wait", mode_futex_wait},
        {"mutex", mode_mutex},
        {"condvar", mode_condvar},
        {"futex-pi", mode_futex_pi},
        {"pthread-kill-spin", mode_pthread_kill_spin},
        {"clone-signal-race", mode_clone_signal_race},
        {"kill-mask", mode_kill_mask},
        {"futex-eintr", mode_futex_eintr},
        {"sigterm-waiter", mode_sigterm_waiter},
        {"sleep-eintr", mode_sleep_eintr},
        {"comm", mode_comm},
        {"comm-memory", mode_comm_memory},
        {"comm-threads", mode_comm_threads},
    };
    if (argc != 2)
        return UNKNOWN_MODE;
    errno = 0;
    for (size_t i = 0; i < sizeof modes / sizeof modes[0]; i++)
        if (strcmp(argv[1], modes[i].name) == 0)
            return modes[i].run();
    return UNKNOWN_MODE;
}
