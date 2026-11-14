/* Проверка часов, сна и случайных байтов Linux-процесса. Первый аргумент выбирает режим, успех
 * режима - код 42. Режим `realtime` ждёт стенд со службой часов, режим `epoch` - стенд без неё. */
#include <errno.h>
#include <string.h>
#include <sys/random.h>
#include <sys/syscall.h>
#include <sys/time.h>
#include <time.h>
#include <unistd.h>

enum {
    UNKNOWN_MODE = 1,
    CHECK_FAILED,
    PASSED = 42,
};

#define NANOSECONDS_PER_SECOND 1000000000LL
#define EPOCH_2020_SECONDS 1577836800LL
#define EPOCH_LAG_MAX (2 * NANOSECONDS_PER_SECOND)
#define SLEEP_NANOSECONDS 20000000LL
#define UNKNOWN_CLOCK 99
#define UNKNOWN_RANDOM_FLAG 0x8
#define RANDOM_BYTES 32

static int checked(int passed)
{
    return passed ? PASSED : CHECK_FAILED;
}

static long long nanoseconds(clockid_t clock)
{
    struct timespec time;
    if (clock_gettime(clock, &time) != 0)
        return -1;
    return time.tv_sec * NANOSECONDS_PER_SECOND + time.tv_nsec;
}

static int monotonic(void)
{
    struct timespec resolution;
    long long first = nanoseconds(CLOCK_MONOTONIC);
    long long second = nanoseconds(CLOCK_MONOTONIC);

    return checked(first >= 0 && second >= first &&
                   clock_getres(CLOCK_MONOTONIC, &resolution) == 0 && resolution.tv_sec == 0 &&
                   resolution.tv_nsec > 0 && clock_getres(CLOCK_MONOTONIC, NULL) == 0);
}

static int unknown_clock(void)
{
    struct timespec time;

    return checked(clock_gettime(UNKNOWN_CLOCK, &time) == -1 && errno == EINVAL);
}

static int realtime(void)
{
    struct timeval time;
    struct timezone zone;
    memset(&zone, 0xff, sizeof zone);
    long long now = nanoseconds(CLOCK_REALTIME);

    /* musl исполняет `gettimeofday` через `clock_gettime`, поэтому вызов идёт напрямую. */
    return checked(now / NANOSECONDS_PER_SECOND > EPOCH_2020_SECONDS &&
                   syscall(SYS_gettimeofday, &time, &zone) == 0 &&
                   time.tv_sec >= now / NANOSECONDS_PER_SECOND && zone.tz_minuteswest == 0 &&
                   zone.tz_dsttime == 0);
}

static int epoch(void)
{
    long long now = nanoseconds(CLOCK_REALTIME);
    long long monotonic = nanoseconds(CLOCK_MONOTONIC);

    /* Снимок без службы часов берёт целые секунды монотонных часов, и реальное время отстаёт
     * от них меньше чем на секунду и время вызовов. */
    return checked(now >= 0 && now <= monotonic && monotonic - now < EPOCH_LAG_MAX);
}

static int sleep_term(void)
{
    struct timespec term = {0, SLEEP_NANOSECONDS};
    struct timespec past = {0, 0};
    long long before = nanoseconds(CLOCK_MONOTONIC);
    if (nanosleep(&term, NULL) != 0)
        return CHECK_FAILED;
    long long slept = nanoseconds(CLOCK_MONOTONIC);

    long long deadline = slept + SLEEP_NANOSECONDS;
    struct timespec until = {deadline / NANOSECONDS_PER_SECOND, deadline % NANOSECONDS_PER_SECOND};
    if (clock_nanosleep(CLOCK_MONOTONIC, TIMER_ABSTIME, &until, NULL) != 0 ||
        clock_nanosleep(CLOCK_MONOTONIC, TIMER_ABSTIME, &past, NULL) != 0)
        return CHECK_FAILED;
    long long woken = nanoseconds(CLOCK_MONOTONIC);

    return checked(slept - before >= SLEEP_NANOSECONDS && woken >= deadline);
}

static int invalid_term(void)
{
    struct timespec whole_second = {0, NANOSECONDS_PER_SECOND};
    struct timespec negative = {-1, 0};
    if (nanosleep(&whole_second, NULL) != -1 || errno != EINVAL)
        return CHECK_FAILED;
    errno = 0;

    return checked(nanosleep(&negative, NULL) == -1 && errno == EINVAL);
}

static int random_bytes(void)
{
    unsigned char first[RANDOM_BYTES];
    unsigned char second[RANDOM_BYTES];
    memset(first, 0, sizeof first);
    memset(second, 0, sizeof second);
    if (getrandom(first, sizeof first, 0) != RANDOM_BYTES ||
        getrandom(second, sizeof second, GRND_NONBLOCK) != RANDOM_BYTES)
        return CHECK_FAILED;

    return checked(memcmp(first, second, sizeof first) != 0 &&
                   getrandom(first, sizeof first, UNKNOWN_RANDOM_FLAG) == -1 && errno == EINVAL);
}

int main(int argc, char **argv)
{
    if (argc != 2)
        return UNKNOWN_MODE;

    const char *mode = argv[1];
    errno = 0;

    if (strcmp(mode, "monotonic") == 0)
        return monotonic();
    if (strcmp(mode, "unknown") == 0)
        return unknown_clock();
    if (strcmp(mode, "realtime") == 0)
        return realtime();
    if (strcmp(mode, "epoch") == 0)
        return epoch();
    if (strcmp(mode, "sleep") == 0)
        return sleep_term();
    if (strcmp(mode, "invalid") == 0)
        return invalid_term();
    if (strcmp(mode, "random") == 0)
        return random_bytes();

    return UNKNOWN_MODE;
}
