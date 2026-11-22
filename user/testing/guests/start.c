/* Проверка начального состояния Linux-процесса: аргументы, окружение, auxv и вызов без
 * реализации. Каждая непройденная проверка даёт свой код выхода, успех - 42. Первый аргумент
 * `fault` переводит гостя в чтение нулевого адреса, `spin` - в бесконечный цикл, `credentials`
 * сверяет идентификаторы пользователя и группы с auxv и читает родителя. */
#include <errno.h>
#include <stdlib.h>
#include <string.h>
#include <sys/auxv.h>
#include <unistd.h>

enum {
    ARGUMENT_COUNT_FAILED = 1,
    FIRST_ARGUMENT_FAILED,
    SECOND_ARGUMENT_FAILED,
    ENVIRONMENT_FAILED,
    PAGE_SIZE_FAILED,
    RANDOM_FAILED,
    UNKNOWN_CALL_FAILED,
    FAULT_SURVIVED,
    CREDENTIALS_FAILED,
    PASSED = 42,
};

#define UNKNOWN_CALL_NUMBER 4095L

static int credentials(void)
{
    int matches = getuid() == getauxval(AT_UID) && geteuid() == getauxval(AT_EUID) &&
                  getgid() == getauxval(AT_GID) && getegid() == getauxval(AT_EGID);
    return matches && getppid() == 0 ? PASSED : CREDENTIALS_FAILED;
}

int main(int argc, char **argv)
{
    if (argc > 1 && strcmp(argv[1], "fault") == 0) {
        volatile const int *null = NULL;
        (void)*null;
        return FAULT_SURVIVED;
    }
    if (argc > 1 && strcmp(argv[1], "spin") == 0) {
        for (volatile int turn = 0;; turn++) {
        }
    }
    if (argc > 1 && strcmp(argv[1], "credentials") == 0)
        return credentials();
    if (argc != 3)
        return ARGUMENT_COUNT_FAILED;
    if (strcmp(argv[1], "first") != 0)
        return FIRST_ARGUMENT_FAILED;
    if (strcmp(argv[2], "second") != 0)
        return SECOND_ARGUMENT_FAILED;

    const char *name = getenv("GUEST_NAME");
    if (name == NULL || strcmp(name, "start") != 0)
        return ENVIRONMENT_FAILED;
    if (getauxval(AT_PAGESZ) != 4096)
        return PAGE_SIZE_FAILED;
    if (getauxval(AT_RANDOM) == 0)
        return RANDOM_FAILED;

    errno = 0;
    if (syscall(UNKNOWN_CALL_NUMBER) != -1 || errno != ENOSYS)
        return UNKNOWN_CALL_FAILED;

    return PASSED;
}
