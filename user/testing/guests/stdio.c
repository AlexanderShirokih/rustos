/* Проверка стандартных потоков Linux-процесса. Первый аргумент выбирает режим, успех режима -
 * код 42. Режим `tail` пишет в поток ошибок строку без перевода строки и выходит кодом 0. */
#include <errno.h>
#include <string.h>
#include <unistd.h>

enum {
    UNKNOWN_MODE = 1,
    CHECK_FAILED,
    PASSED = 42,
};

#define TAIL "stderr tail without a newline"

static int checked(int passed)
{
    return passed ? PASSED : CHECK_FAILED;
}

int main(int argc, char **argv)
{
    if (argc != 2)
        return UNKNOWN_MODE;

    const char *mode = argv[1];
    char buffer[8];
    errno = 0;

    if (strcmp(mode, "tail") == 0) {
        (void)write(STDERR_FILENO, TAIL, strlen(TAIL));
        return 0;
    }
    if (strcmp(mode, "closed") == 0) {
        if (close(STDOUT_FILENO) != 0)
            return CHECK_FAILED;
        return checked(write(STDOUT_FILENO, "x", 1) == -1 && errno == EBADF);
    }
    if (strcmp(mode, "input") == 0)
        return checked(read(STDIN_FILENO, buffer, sizeof buffer) == 0);
    if (strcmp(mode, "null") == 0) {
        const void *volatile null = NULL;
        return checked(write(STDOUT_FILENO, null, 8) == -1 && errno == EFAULT);
    }
    if (strcmp(mode, "terminal") == 0)
        return checked(isatty(STDOUT_FILENO) == 0 && errno == ENOTTY);

    return UNKNOWN_MODE;
}
