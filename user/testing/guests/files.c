/* Проверка файлов Linux-процесса. Первый аргумент выбирает режим, второй называет файл на томе с
 * записью для режимов `write`, `end`, `vectors` и `write-only`. Успех режима - код 42. */
#include <errno.h>
#include <fcntl.h>
#include <string.h>
#include <sys/stat.h>
#include <sys/sysmacros.h>
#include <sys/uio.h>
#include <unistd.h>

enum {
    UNKNOWN_MODE = 1,
    CHECK_FAILED,
    PASSED = 42,
};

#define IMAGE_FILE "/boot/testrunner/sample"
#define IMAGE_BODY "hello from the userland image\n"
#define WRITTEN "written and read back"
#define TEN_BYTES "0123456789"

static int checked(int passed)
{
    return passed ? PASSED : CHECK_FAILED;
}

static int read_image(void)
{
    char buffer[64];
    int fd = open(IMAGE_FILE, O_RDONLY);
    if (fd < 0)
        return CHECK_FAILED;
    ssize_t count = read(fd, buffer, sizeof buffer);
    int matches = count == (ssize_t)strlen(IMAGE_BODY) && memcmp(buffer, IMAGE_BODY, count) == 0;
    return checked(matches && read(fd, buffer, sizeof buffer) == 0 && close(fd) == 0);
}

static int write_back(const char *path)
{
    char buffer[64];
    int fd = open(path, O_RDWR | O_CREAT | O_TRUNC, 0644);
    if (fd < 0 || write(fd, WRITTEN, strlen(WRITTEN)) != (ssize_t)strlen(WRITTEN))
        return CHECK_FAILED;
    if (lseek(fd, 0, SEEK_SET) != 0)
        return CHECK_FAILED;
    ssize_t count = read(fd, buffer, sizeof buffer);
    return checked(count == (ssize_t)strlen(WRITTEN) && memcmp(buffer, WRITTEN, count) == 0);
}

static int position_from_end(const char *path)
{
    int fd = open(path, O_RDWR | O_CREAT | O_TRUNC, 0644);
    if (fd < 0 || write(fd, TEN_BYTES, 10) != 10)
        return CHECK_FAILED;
    return checked(lseek(fd, 0, SEEK_END) == 10);
}

static int vectors(const char *path)
{
    char first[2], second[2];
    struct iovec out[] = {{"ab", 2}, {"cd", 2}};
    struct iovec in[] = {{first, sizeof first}, {second, sizeof second}};
    int fd = open(path, O_RDWR | O_CREAT | O_TRUNC, 0644);
    if (fd < 0 || writev(fd, out, 2) != 4 || lseek(fd, 0, SEEK_SET) != 0)
        return CHECK_FAILED;
    return checked(readv(fd, in, 2) == 4 && memcmp(first, "ab", 2) == 0 &&
                   memcmp(second, "cd", 2) == 0);
}

static int write_only(const char *path)
{
    struct stat node;
    const void *volatile null = NULL;
    int fd = open(path, O_WRONLY | O_CREAT | O_TRUNC, 0644);
    if (fd < 0 || write(fd, TEN_BYTES, 10) != 10 || fstat(fd, &node) != 0 || node.st_size != 10)
        return CHECK_FAILED;
    if (lseek(fd, 0, SEEK_END) != 10)
        return CHECK_FAILED;
    if (read(fd, (void *)null, 8) != -1 || errno != EBADF)
        return CHECK_FAILED;
    if (open(path, O_WRONLY | O_TRUNC | O_DIRECTORY) != -1 || errno != ENOTDIR)
        return CHECK_FAILED;
    return checked(stat(path, &node) == 0 && node.st_size == 10);
}

static int directory(void)
{
    char buffer[8];
    int fd = open("/boot", O_RDONLY | O_DIRECTORY);
    return checked(fd >= 0 && read(fd, buffer, sizeof buffer) == -1 && errno == EISDIR);
}

static int metadata(void)
{
    struct stat file, by_path, output;
    int fd = open(IMAGE_FILE, O_RDONLY);
    if (fd < 0 || fstat(fd, &file) != 0 || stat(IMAGE_FILE, &by_path) != 0)
        return CHECK_FAILED;
    if (fstat(STDOUT_FILENO, &output) != 0)
        return CHECK_FAILED;
    return checked(S_ISREG(file.st_mode) && file.st_size == (off_t)strlen(IMAGE_BODY) &&
                   by_path.st_ino == file.st_ino && S_ISCHR(output.st_mode) &&
                   lseek(STDOUT_FILENO, 0, SEEK_CUR) == -1 && errno == ESPIPE);
}

static int random_bytes(void)
{
    unsigned char first[32], second[32];
    int fd = open("/dev/urandom", O_RDONLY);
    if (fd < 0)
        return CHECK_FAILED;
    return checked(read(fd, first, sizeof first) == 32 && read(fd, second, sizeof second) == 32 &&
                   memcmp(first, second, sizeof first) != 0);
}

static int zeros(void)
{
    static char buffer[4096];
    memset(buffer, 1, sizeof buffer);
    int fd = open("/dev/zero", O_RDONLY);
    if (fd < 0 || read(fd, buffer, sizeof buffer) != (ssize_t)sizeof buffer)
        return CHECK_FAILED;
    for (size_t i = 0; i < sizeof buffer; i++)
        if (buffer[i] != 0)
            return CHECK_FAILED;
    return PASSED;
}

static int null(void)
{
    char buffer[8];
    int fd = open("/dev/null", O_RDWR);
    struct stat node;
    if (fd < 0 || fstat(fd, &node) != 0)
        return CHECK_FAILED;
    return checked(write(fd, "dropped", 7) == 7 && read(fd, buffer, sizeof buffer) == 0 &&
                   S_ISCHR(node.st_mode) && node.st_rdev == makedev(1, 3));
}

int main(int argc, char **argv)
{
    if (argc < 2)
        return UNKNOWN_MODE;

    const char *mode = argv[1];
    const char *path = argc > 2 ? argv[2] : "";
    errno = 0;

    if (strcmp(mode, "read") == 0)
        return read_image();
    if (strcmp(mode, "missing") == 0)
        return checked(open("/boot/testrunner/missing", O_RDONLY) == -1 && errno == ENOENT);
    if (strcmp(mode, "reuse") == 0)
        return checked(close(STDIN_FILENO) == 0 && open(IMAGE_FILE, O_RDONLY) == STDIN_FILENO);
    if (strcmp(mode, "not-directory") == 0)
        return checked(open(IMAGE_FILE, O_RDONLY | O_DIRECTORY) == -1 && errno == ENOTDIR);
    if (strcmp(mode, "write") == 0)
        return write_back(path);
    if (strcmp(mode, "end") == 0)
        return position_from_end(path);
    if (strcmp(mode, "vectors") == 0)
        return vectors(path);
    if (strcmp(mode, "write-only") == 0)
        return write_only(path);
    if (strcmp(mode, "directory") == 0)
        return directory();
    if (strcmp(mode, "metadata") == 0)
        return metadata();
    if (strcmp(mode, "random") == 0)
        return random_bytes();
    if (strcmp(mode, "zero") == 0)
        return zeros();
    if (strcmp(mode, "null") == 0)
        return null();

    return UNKNOWN_MODE;
}
