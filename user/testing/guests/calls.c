/* Проверка пути вызова Linux-процесса. Первый аргумент выбирает режим, успех режима - код 42.
 * Каждый режим исполняет вызовы с одного места `call_site_instruction`. Режим `waiting` пишет
 * строку `WRITTEN` в стандартный вывод двумя вызовами. Режим `bench` пишет строку с временем
 * `brk(0)` и `ioctl` в наносекундах с места образа и с места в отображении гостя. */
#define _GNU_SOURCE
#include <stdio.h>
#include <pthread.h>
#include <signal.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/syscall.h>
#include <time.h>
#include <unistd.h>

enum {
    UNKNOWN_MODE = 1,
    CHECK_FAILED,
    PASSED = 42,
};

#define PAGE 4096UL
#define SUPERVISOR_CALL 0xd4000001U
#define WRITTEN "written from one call site\n"
#define WRITTEN_HEAD_BYTES 13L
#define PAUSE_NANOS 1000000L
#define BENCH_ROUNDS 4096UL
#define BENCH_WINDOWS 8

long call_site(long number, long first, long second, long third);
long registers_survive(long number, long first);
long call_on_stack(long number, long first, long second, long third, void *stack);
extern const unsigned int call_site_instruction;

/* `registers_survive` заполняет регистры образцом, исполняет вызов `number` с аргументом `first` с
 * места `call_site_instruction` и возвращает ноль, если от образца отличается только `x0`. Образец
 * `x1`-`x29` равен 0x100 плюс номер регистра, байты `v0`-`v31` равны номеру регистра плюс один,
 * флаги условий взведены все. */
__asm__(
    ".text\n"
    ".globl call_site\n"
    ".type call_site, %function\n"
    "call_site:\n"
    "    mov x8, x0\n"
    "    mov x0, x1\n"
    "    mov x1, x2\n"
    "    mov x2, x3\n"
    ".globl call_site_instruction\n"
    "call_site_instruction:\n"
    "    svc #0\n"
    "    ret\n"
    ".size call_site, . - call_site\n"

    ".globl call_on_stack\n"
    "call_on_stack:\n"
    "    stp x19, x30, [sp, #-16]!\n"
    "    mov x19, sp\n"
    "    mov sp, x4\n"
    "    bl call_site\n"
    "    mov sp, x19\n"
    "    ldp x19, x30, [sp], #16\n"
    "    ret\n"

    ".globl registers_survive\n"
    ".type registers_survive, %function\n"
    "registers_survive:\n"
    "    stp x29, x30, [sp, #-176]!\n"
    "    stp x19, x20, [sp, #16]\n"
    "    stp x21, x22, [sp, #32]\n"
    "    stp x23, x24, [sp, #48]\n"
    "    stp x25, x26, [sp, #64]\n"
    "    stp x27, x28, [sp, #80]\n"
    "    stp d8, d9, [sp, #96]\n"
    "    stp d10, d11, [sp, #112]\n"
    "    stp d12, d13, [sp, #128]\n"
    "    stp d14, d15, [sp, #144]\n"
    "    stp x0, x1, [sp, #160]\n"
    "    mov x19, sp\n"
    "    mov x0, #0xf0000000\n"
    "    msr nzcv, x0\n"
    ".irp n, 1,2,3,4,5,6,7,9,10,11,12,13,14,15,16,17,18,20,21,22,23,24,25,26,27,28,29\n"
    "    mov x\\n, #(0x100 + \\n)\n"
    ".endr\n"
    ".irp n, 0,1,2,3,4,5,6,7,8,9,10,11,12,13,14,15,16,17,18,19,20,21,22,23,24,25,26,27,28,29,30,31\n"
    "    movi v\\n\\().16b, #(\\n + 1)\n"
    ".endr\n"
    "    ldp x8, x0, [sp, #160]\n"
    "    bl call_site_instruction\n"
    "    mrs x0, nzcv\n"
    "    eor x0, x0, #0xf0000000\n"
    "    cbnz x0, 1f\n"
    "    mov x0, sp\n"
    "    sub x0, x0, x19\n"
    "    cbnz x0, 1f\n"
    "    ldr x0, [x19, #160]\n"
    "    sub x0, x8, x0\n"
    "    cbnz x0, 1f\n"
    ".irp n, 1,2,3,4,5,6,7,9,10,11,12,13,14,15,16,17,18,20,21,22,23,24,25,26,27,28,29\n"
    "    sub x0, x\\n, #(0x100 + \\n)\n"
    "    cbnz x0, 1f\n"
    ".endr\n"
    "    mov x1, #0x0101010101010101\n"
    ".irp n, 0,1,2,3,4,5,6,7,8,9,10,11,12,13,14,15,16,17,18,19,20,21,22,23,24,25,26,27,28,29,30,31\n"
    "    mov x2, #(\\n + 1)\n"
    "    mul x2, x1, x2\n"
    "    umov x0, v\\n\\().d[0]\n"
    "    cmp x0, x2\n"
    "    b.ne 1f\n"
    "    umov x0, v\\n\\().d[1]\n"
    "    cmp x0, x2\n"
    "    b.ne 1f\n"
    ".endr\n"
    "    mov x0, #0\n"
    "    b 2f\n"
    "1:\n"
    "    mov x0, #1\n"
    "2:\n"
    "    mov sp, x19\n"
    "    ldp x19, x20, [sp, #16]\n"
    "    ldp x21, x22, [sp, #32]\n"
    "    ldp x23, x24, [sp, #48]\n"
    "    ldp x25, x26, [sp, #64]\n"
    "    ldp x27, x28, [sp, #80]\n"
    "    ldp d8, d9, [sp, #96]\n"
    "    ldp d10, d11, [sp, #112]\n"
    "    ldp d12, d13, [sp, #128]\n"
    "    ldp d14, d15, [sp, #144]\n"
    "    ldp x29, x30, [sp], #176\n"
    "    ret\n"
    ".size registers_survive, . - registers_survive\n");

static int checked(int passed)
{
    return passed ? PASSED : CHECK_FAILED;
}

static unsigned long heap_break(void)
{
    return (unsigned long)call_site(SYS_brk, 0, 0, 0);
}

static int repeat(void)
{
    unsigned long first = heap_break();
    unsigned long second = heap_break();
    return checked(first != 0 && first == second);
}

static int replaced(void)
{
    unsigned long first = heap_break();
    volatile const unsigned int *site = &call_site_instruction;
    if (*site == SUPERVISOR_CALL)
        return CHECK_FAILED;
    return checked(first != 0 && heap_break() == first);
}

static int registers(void)
{
    if (heap_break() == 0)
        return CHECK_FAILED;
    /* Сон ждёт таймера ядра, и образец проходит через вызов с ожиданием. */
    struct timespec pause = {.tv_sec = 0, .tv_nsec = PAUSE_NANOS};
    return checked(registers_survive(SYS_brk, 0) == 0 &&
                   registers_survive(SYS_nanosleep, (long)&pause) == 0);
}

static int waiting(void)
{
    if (heap_break() == 0)
        return CHECK_FAILED;
    long tail_bytes = (long)strlen(WRITTEN) - WRITTEN_HEAD_BYTES;
    if (call_site(SYS_write, STDOUT_FILENO, (long)WRITTEN, WRITTEN_HEAD_BYTES) !=
        WRITTEN_HEAD_BYTES)
        return CHECK_FAILED;
    return checked(call_site(SYS_write, STDOUT_FILENO, (long)WRITTEN + WRITTEN_HEAD_BYTES,
                             tail_bytes) == tail_bytes);
}

typedef unsigned long (*plain_call)(void);

/* Место вызова `number` лежит в отображении, которое гость создал сам, вне образа программы. */
static unsigned int *outside_code(unsigned int number)
{
    const unsigned int code[] = {
        0xd2800008 | number << 5, /* mov x8, #number */
        0xd2800000,               /* mov x0, #0 */
        SUPERVISOR_CALL,
        0xd65f03c0, /* ret */
    };
    unsigned int *page = mmap(NULL, PAGE, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS,
                              -1, 0);
    if (page == MAP_FAILED)
        return NULL;
    memcpy(page, code, sizeof(code));
    if (mprotect(page, PAGE, PROT_READ | PROT_EXEC) != 0)
        return NULL;
    __builtin___clear_cache((char *)page, (char *)page + sizeof(code));
    return page;
}

static int outside(void)
{
    unsigned int *page = outside_code(SYS_brk);
    if (page == NULL)
        return CHECK_FAILED;

    plain_call call = (plain_call)page;
    unsigned long first = call();
    unsigned long second = call();
    volatile const unsigned int *site = &page[2];
    return checked(first != 0 && first == second && *site == SUPERVISOR_CALL);
}

static unsigned long nanos(void)
{
    struct timespec now;
    clock_gettime(CLOCK_MONOTONIC, &now);
    return (unsigned long)now.tv_sec * 1000000000UL + (unsigned long)now.tv_nsec;
}

/* Минимум по окнам отсекает окна, в которые вклинились прерывания. */
static unsigned long fastest_window(plain_call call)
{
    unsigned long fastest = ~0UL;
    for (int window = 0; window < BENCH_WINDOWS; window++) {
        unsigned long start = nanos();
        for (unsigned long round = 0; round < BENCH_ROUNDS; round++)
            call();
        unsigned long spent = (nanos() - start) / BENCH_ROUNDS;
        if (spent < fastest)
            fastest = spent;
    }
    return fastest;
}

static unsigned long terminal_request(void)
{
    return (unsigned long)call_site(SYS_ioctl, STDIN_FILENO, 0, 0);
}

static int bench(void)
{
    unsigned int *brk_page = outside_code(SYS_brk);
    unsigned int *ioctl_page = outside_code(SYS_ioctl);
    if (brk_page == NULL || ioctl_page == NULL || heap_break() == 0)
        return CHECK_FAILED;

    unsigned long stub = fastest_window(heap_break);
    unsigned long exception = fastest_window((plain_call)brk_page);
    unsigned long ioctl_stub = fastest_window(terminal_request);
    unsigned long ioctl_exception = fastest_window((plain_call)ioctl_page);
    dprintf(STDOUT_FILENO,
            "stub_ns_per_op=%lu exception_ns_per_op=%lu ioctl_stub_ns_per_op=%lu "
            "ioctl_exception_ns_per_op=%lu\n",
            stub, exception, ioctl_stub, ioctl_exception);
    return PASSED;
}

static int sleeping(void)
{
    if (heap_break() == 0)
        return CHECK_FAILED;
    volatile const unsigned int *site = &call_site_instruction;
    if (*site == SUPERVISOR_CALL)
        return CHECK_FAILED;

    struct timespec pause = {.tv_sec = 0, .tv_nsec = PAUSE_NANOS};
    unsigned long start = nanos();
    for (int round = 0; round < 2; round++) {
        if (call_site(SYS_nanosleep, (long)&pause, 0, 0) != 0)
            return CHECK_FAILED;
    }
    return checked(nanos() - start >= 2 * (unsigned long)PAUSE_NANOS);
}

static int unavailable_stack(void)
{
    unsigned long expected = heap_break();
    if (expected == 0 || (unsigned long)call_on_stack(SYS_brk, 0, 0, 0, NULL) != expected)
        return CHECK_FAILED;
    void *page = mmap(NULL, PAGE, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    if (page == MAP_FAILED)
        return CHECK_FAILED;
    void *top = (char *)page + PAGE;
    if (call_on_stack(SYS_mprotect, (long)page, PAGE, PROT_NONE, top) != 0)
        return CHECK_FAILED;
    if ((unsigned long)call_on_stack(SYS_brk, 0, 0, 0, top) != expected)
        return CHECK_FAILED;
    if (mprotect(page, PAGE, PROT_READ | PROT_WRITE) != 0)
        return CHECK_FAILED;
    if (call_on_stack(SYS_munmap, (long)page, PAGE, 0, top) != 0)
        return CHECK_FAILED;
    return checked((unsigned long)call_on_stack(SYS_brk, 0, 0, 0, top) == expected);
}

static int signal_stop, signal_count;

static void record_signal(int signal)
{
    (void)signal;
    __atomic_fetch_add(&signal_count, 1, __ATOMIC_RELAXED);
}

static void *send_signals(void *target)
{
    while (!__atomic_load_n(&signal_stop, __ATOMIC_ACQUIRE)) {
        if (pthread_kill(*(pthread_t *)target, SIGUSR1) != 0)
            _exit(CHECK_FAILED);
        sched_yield();
    }
    return NULL;
}

static int interrupted_calls(void)
{
    struct sigaction action = {.sa_handler = record_signal};
    pthread_t target = pthread_self(), sender;
    if (heap_break() == 0 || sigaction(SIGUSR1, &action, NULL) != 0 ||
        pthread_create(&sender, NULL, send_signals, &target) != 0)
        return CHECK_FAILED;
    for (int round = 0; round < 10000; round++) {
        if (registers_survive(SYS_brk, 0) != 0)
            _exit(CHECK_FAILED);
    }
    __atomic_store_n(&signal_stop, 1, __ATOMIC_RELEASE);
    return checked(pthread_join(sender, NULL) == 0 &&
                   __atomic_load_n(&signal_count, __ATOMIC_RELAXED) != 0);
}

int main(int argc, char **argv)
{
    if (argc != 2)
        return UNKNOWN_MODE;

    const char *mode = argv[1];

    if (strcmp(mode, "repeat") == 0)
        return repeat();
    if (strcmp(mode, "replaced") == 0)
        return replaced();
    if (strcmp(mode, "registers") == 0)
        return registers();
    if (strcmp(mode, "waiting") == 0)
        return waiting();
    if (strcmp(mode, "outside") == 0)
        return outside();
    if (strcmp(mode, "sleep") == 0)
        return sleeping();
    if (strcmp(mode, "unavailable-stack") == 0)
        return unavailable_stack();
    if (strcmp(mode, "interrupted-calls") == 0)
        return interrupted_calls();
    if (strcmp(mode, "bench") == 0)
        return bench();

    return UNKNOWN_MODE;
}
