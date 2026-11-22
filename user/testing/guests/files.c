/* Проверка файлов Linux-процесса. Первый аргумент выбирает режим, второй называет путь на томе с
 * записью для режимов `write`, `end`, `vectors`, `write-only`, `mkdir`, `rmdir`,
 * `rmdir-nonempty`, `dup3-output`, `getfl-append` и `getfl-redirect`. Успех режима - код 42. */
#include <dirent.h>
#include <errno.h>
#include <fcntl.h>
#include <string.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <sys/sysmacros.h>
#include <sys/uio.h>
#include <unistd.h>

enum {
    UNKNOWN_MODE = 1,
    CHECK_FAILED,
    PASSED = 42,
};

#define IMAGE_DIRECTORY "/boot/testrunner"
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

#define LISTING_ENTRIES 64
#define LISTING_NAME_BYTES 64
#define LISTING_BUFFER_BYTES 512
#define DIRENT_ALIGN 8
#define DIRENT_NAME_OFFSET 19

struct listing {
    int count;
    char name[LISTING_ENTRIES][LISTING_NAME_BYTES];
    unsigned char type[LISTING_ENTRIES];
    long long offset[LISTING_ENTRIES];
    unsigned long long inode[LISTING_ENTRIES];
};

/* Читает каталог до конца и проверяет раскладку каждой записи. */
static int list_directory(int fd, struct listing *out)
{
    char buffer[LISTING_BUFFER_BYTES];
    out->count = 0;
    for (;;) {
        long bytes = syscall(SYS_getdents64, fd, buffer, sizeof buffer);
        if (bytes < 0)
            return -1;
        if (bytes == 0)
            return 0;
        for (long position = 0; position < bytes;) {
            struct dirent *entry = (struct dirent *)(buffer + position);
            size_t length = strlen(entry->d_name);
            if (entry->d_reclen % DIRENT_ALIGN != 0 || entry->d_reclen < DIRENT_NAME_OFFSET + length + 1 ||
                out->count >= LISTING_ENTRIES || length >= LISTING_NAME_BYTES || entry->d_ino == 0 ||
                entry->d_off != out->count + 1)
                return -1;
            strcpy(out->name[out->count], entry->d_name);
            out->type[out->count] = entry->d_type;
            out->offset[out->count] = entry->d_off;
            out->inode[out->count] = entry->d_ino;
            out->count++;
            position += entry->d_reclen;
        }
    }
}

static int has_entry(const struct listing *listing, const char *name, unsigned char type)
{
    for (int i = 0; i < listing->count; i++)
        if (strcmp(listing->name[i], name) == 0)
            return listing->type[i] == type;
    return 0;
}

static int same_listing(const struct listing *first, const struct listing *second)
{
    if (first->count != second->count)
        return 0;
    for (int i = 0; i < first->count; i++)
        if (strcmp(first->name[i], second->name[i]) != 0)
            return 0;
    return 1;
}

static int listing(void)
{
    struct listing found;
    int fd = open(IMAGE_DIRECTORY, O_RDONLY | O_DIRECTORY);
    return checked(fd >= 0 && list_directory(fd, &found) == 0 && found.count >= 2 &&
                   has_entry(&found, "sample", DT_REG) && has_entry(&found, "guests", DT_DIR) &&
                   !has_entry(&found, ".", DT_DIR) && !has_entry(&found, "..", DT_DIR));
}

static int listing_small(void)
{
    char buffer[8];
    int fd = open(IMAGE_DIRECTORY, O_RDONLY | O_DIRECTORY);
    return checked(fd >= 0 && syscall(SYS_getdents64, fd, buffer, sizeof buffer) == -1 &&
                   errno == EINVAL);
}

static int listing_file(void)
{
    char buffer[LISTING_BUFFER_BYTES];
    int fd = open(IMAGE_FILE, O_RDONLY);
    return checked(fd >= 0 && syscall(SYS_getdents64, fd, buffer, sizeof buffer) == -1 &&
                   errno == ENOTDIR);
}

static int listing_rewind(void)
{
    struct listing first, second;
    int fd = open(IMAGE_DIRECTORY, O_RDONLY | O_DIRECTORY);
    if (fd < 0 || list_directory(fd, &first) != 0 || first.count < 2)
        return CHECK_FAILED;
    return checked(lseek(fd, 0, SEEK_SET) == 0 && list_directory(fd, &second) == 0 &&
                   same_listing(&first, &second));
}

static int listing_seek(void)
{
    struct listing first;
    char buffer[LISTING_BUFFER_BYTES];
    int fd = open(IMAGE_DIRECTORY, O_RDONLY | O_DIRECTORY);
    if (fd < 0 || list_directory(fd, &first) != 0 || first.count < 2)
        return CHECK_FAILED;
    if (lseek(fd, 0, SEEK_CUR) != first.count)
        return CHECK_FAILED;
    if (lseek(fd, first.offset[0], SEEK_SET) != first.offset[0] ||
        lseek(fd, 0, SEEK_CUR) != first.offset[0])
        return CHECK_FAILED;
    long bytes = syscall(SYS_getdents64, fd, buffer, sizeof buffer);
    const struct dirent *entry = (const struct dirent *)buffer;
    if (bytes <= 0 || strcmp(entry->d_name, first.name[1]) != 0 || entry->d_off != first.offset[1])
        return CHECK_FAILED;
    /* Смещение за концом ставит обход в конец. */
    return checked(lseek(fd, first.count + 100, SEEK_SET) == first.count + 100 &&
                   syscall(SYS_getdents64, fd, buffer, sizeof buffer) == 0);
}

static int listing_seek_end(void)
{
    int fd = open(IMAGE_DIRECTORY, O_RDONLY | O_DIRECTORY);
    return checked(fd >= 0 && lseek(fd, 0, SEEK_END) == -1 && errno == EINVAL &&
                   lseek(fd, 1, SEEK_CUR) == -1 && errno == EINVAL);
}

static int make_directory(const char *path)
{
    struct stat node;
    char child[128];
    strcpy(child, path);
    strcat(child, "/missing/child");
    if (mkdir(path, 0755) != 0 || stat(path, &node) != 0 || !S_ISDIR(node.st_mode))
        return CHECK_FAILED;
    if (mkdir(path, 0755) != -1 || errno != EEXIST)
        return CHECK_FAILED;
    if (mkdir(child, 0755) != -1 || errno != ENOENT)
        return CHECK_FAILED;
    int fd = open(IMAGE_DIRECTORY, O_RDONLY | O_DIRECTORY);
    return checked(fd >= 0 && mkdirat(fd, "relative", 0755) == -1 && errno == ENOTSUP);
}

static int remove_directory(const char *path)
{
    struct stat node;
    if (mkdir(path, 0755) != 0 || rmdir(path) != 0)
        return CHECK_FAILED;
    if (stat(path, &node) != -1 || errno != ENOENT)
        return CHECK_FAILED;
    if (rmdir(path) != -1 || errno != ENOENT || unlink(path) != -1 || errno != ENOENT)
        return CHECK_FAILED;
    return checked(syscall(SYS_unlinkat, AT_FDCWD, path, 1) == -1 && errno == EINVAL);
}

static int remove_nonempty(const char *path)
{
    char file[128];
    strcpy(file, path);
    strcat(file, "/file");
    if (mkdir(path, 0755) != 0)
        return CHECK_FAILED;
    int fd = open(file, O_WRONLY | O_CREAT | O_TRUNC, 0644);
    if (fd < 0 || close(fd) != 0)
        return CHECK_FAILED;
    if (rmdir(path) != -1 || errno != ENOTEMPTY)
        return CHECK_FAILED;
    return checked(unlink(file) == 0 && rmdir(path) == 0);
}

static int image_directory(void)
{
    return checked(mkdir(IMAGE_DIRECTORY "/created", 0755) == -1 && errno == EROFS);
}

static int output_to_file(const char *path)
{
    char buffer[64];
    int fd = open(path, O_RDWR | O_CREAT | O_TRUNC, 0644);
    if (fd < 0 || dup3(fd, STDOUT_FILENO, 0) != STDOUT_FILENO)
        return CHECK_FAILED;
    if (write(STDOUT_FILENO, WRITTEN, strlen(WRITTEN)) != (ssize_t)strlen(WRITTEN))
        return CHECK_FAILED;
    if (lseek(fd, 0, SEEK_SET) != 0)
        return CHECK_FAILED;
    ssize_t count = read(fd, buffer, sizeof buffer);
    return checked(count == (ssize_t)strlen(WRITTEN) && memcmp(buffer, WRITTEN, count) == 0);
}

static int duplicate_from_ten(void)
{
    int copy = fcntl(STDOUT_FILENO, F_DUPFD_CLOEXEC, 10);
    if (copy != 10 || fcntl(copy, F_GETFD) != FD_CLOEXEC)
        return CHECK_FAILED;
    int next = fcntl(STDOUT_FILENO, F_DUPFD, 10);
    if (next != 11 || fcntl(next, F_GETFD) != 0)
        return CHECK_FAILED;
    if (fcntl(99, F_DUPFD, 0) != -1 || errno != EBADF)
        return CHECK_FAILED;
    if (dup3(STDOUT_FILENO, STDOUT_FILENO, 0) != -1 || errno != EINVAL)
        return CHECK_FAILED;
    if (dup3(STDOUT_FILENO, 12, O_NONBLOCK) != -1 || errno != EINVAL)
        return CHECK_FAILED;
    return checked(dup3(99, 12, 0) == -1 && errno == EBADF);
}

static int shared_position(void)
{
    char buffer[8];
    int fd = open(IMAGE_FILE, O_RDONLY);
    int copy = fd < 0 ? -1 : fcntl(fd, F_DUPFD, 0);
    return checked(copy >= 0 && copy != fd && read(copy, buffer, 3) == 3 &&
                   lseek(fd, 0, SEEK_CUR) == 3);
}

static int descriptor_flags(void)
{
    return checked(fcntl(STDIN_FILENO, F_GETFD) == 0 && fcntl(99, F_GETFD) == -1 && errno == EBADF);
}

static int status_flags(void)
{
    int file = open(IMAGE_FILE, O_RDONLY);
    int directory = open(IMAGE_DIRECTORY, O_RDONLY | O_DIRECTORY);
    return checked(fcntl(STDIN_FILENO, F_GETFL) == O_RDONLY && fcntl(STDOUT_FILENO, F_GETFL) == O_WRONLY &&
                   fcntl(STDERR_FILENO, F_GETFL) == O_WRONLY && file >= 0 && fcntl(file, F_GETFL) == O_RDONLY && directory >= 0 &&
                   fcntl(directory, F_GETFL) == O_RDONLY && fcntl(99, F_GETFL) == -1 && errno == EBADF);
}

/* `O_APPEND` принадлежит описанию: копии видят его, а запись через них идёт в конец. */
static int status_flags_append(const char *path)
{
    char buffer[8];
    struct stat node;
    int appending = open(path, O_WRONLY | O_CREAT | O_TRUNC | O_APPEND, 0644);
    int plain = open(path, O_RDWR);
    if (appending < 0 || plain < 0)
        return CHECK_FAILED;
    /* Флаги создания не остаются в состоянии описания. */
    if (fcntl(appending, F_GETFL) != (O_WRONLY | O_APPEND) || fcntl(plain, F_GETFL) != O_RDWR)
        return CHECK_FAILED;
    int duplicate = fcntl(appending, F_DUPFD, 0);
    int marked = fcntl(appending, F_DUPFD_CLOEXEC, 0);
    int onto = dup3(appending, 30, O_CLOEXEC);
    int plain_copy = fcntl(plain, F_DUPFD, 0);
    if (duplicate < 0 || marked < 0 || onto != 30 || plain_copy < 0)
        return CHECK_FAILED;
    if (fcntl(duplicate, F_GETFL) != (O_WRONLY | O_APPEND) || fcntl(marked, F_GETFL) != (O_WRONLY | O_APPEND) ||
        fcntl(onto, F_GETFL) != (O_WRONLY | O_APPEND) || fcntl(plain_copy, F_GETFL) != O_RDWR)
        return CHECK_FAILED;
    /* Состояние совпадает с действием: запись через копию идёт в конец при позиции в начале. */
    if (write(appending, "ab", 2) != 2 || lseek(appending, 0, SEEK_SET) != 0 || write(duplicate, "cd", 2) != 2)
        return CHECK_FAILED;
    if (fstat(plain, &node) != 0 || node.st_size != 4 || lseek(plain, 0, SEEK_SET) != 0 ||
        write(plain, "Z", 1) != 1)
        return CHECK_FAILED;
    return checked(lseek(plain, 0, SEEK_SET) == 0 && read(plain, buffer, sizeof buffer) == 4 &&
                   memcmp(buffer, "Zbcd", 4) == 0 && fcntl(appending, F_GETFL) == (O_WRONLY | O_APPEND));
}

#define APPENDING (O_WRONLY | O_APPEND)

/* Все пути создания копии: результат кладёт в `copies` три номера и `onto` с `O_CLOEXEC`. */
static int copy_all_ways(int fd, int onto, int copies[4])
{
    copies[0] = fcntl(fd, F_DUPFD, 0);
    copies[1] = fcntl(fd, F_DUPFD_CLOEXEC, 0);
    copies[2] = dup3(fd, onto, 0);
    copies[3] = dup3(fd, onto + 1, O_CLOEXEC);
    return copies[0] >= 0 && copies[1] >= 0 && copies[2] == onto && copies[3] == onto + 1;
}

static int all_report(const int copies[4], int flags)
{
    for (int i = 0; i < 4; i++)
        if (fcntl(copies[i], F_GETFL) != flags)
            return 0;
    return 1;
}

/* `O_APPEND` устройства не меняет запись, но остаётся в состоянии описания и в копиях. */
static int status_flags_device(void)
{
    int copies[4], plain_copies[4];
    int appending = open("/dev/null", APPENDING);
    int plain = open("/dev/null", O_RDWR);
    int reading = open("/dev/zero", O_RDONLY | O_APPEND);
    if (appending < 0 || plain < 0 || reading < 0)
        return CHECK_FAILED;
    /* Два открытия одного узла независимы. */
    if (fcntl(appending, F_GETFL) != APPENDING || fcntl(plain, F_GETFL) != O_RDWR ||
        fcntl(reading, F_GETFL) != (O_RDONLY | O_APPEND))
        return CHECK_FAILED;
    if (!copy_all_ways(appending, 40, copies) || !copy_all_ways(plain, 50, plain_copies))
        return CHECK_FAILED;
    if (!all_report(copies, APPENDING) || !all_report(plain_copies, O_RDWR))
        return CHECK_FAILED;
    /* `FD_CLOEXEC` принадлежит записи дескриптора и не входит в состояние описания. */
    if (fcntl(copies[0], F_SETFD, FD_CLOEXEC) != 0 || fcntl(copies[0], F_GETFL) != APPENDING ||
        fcntl(appending, F_GETFD) != 0 || fcntl(appending, F_GETFL) != APPENDING)
        return CHECK_FAILED;
    /* Запись в устройство принимается как прежде. */
    return checked(write(copies[2], "ab", 2) == 2 && write(plain, "cd", 2) == 2 &&
                   fcntl(reading, F_GETFL) == (O_RDONLY | O_APPEND));
}

/* `O_APPEND` каталога остаётся в состоянии описания и в копиях, обычное открытие его не наследует. */
static int status_flags_directory(void)
{
    int copies[4];
    int appending = open(IMAGE_DIRECTORY, O_RDONLY | O_DIRECTORY | O_APPEND);
    int plain = open(IMAGE_DIRECTORY, O_RDONLY | O_DIRECTORY);
    if (appending < 0 || plain < 0)
        return CHECK_FAILED;
    if (fcntl(appending, F_GETFL) != (O_RDONLY | O_APPEND) || fcntl(plain, F_GETFL) != O_RDONLY)
        return CHECK_FAILED;
    if (!copy_all_ways(appending, 40, copies) || !all_report(copies, O_RDONLY | O_APPEND))
        return CHECK_FAILED;
    return checked(fcntl(plain, F_GETFL) == O_RDONLY);
}

/* Номер 0, 1 или 2 не задаёт вид описания: перенаправленное описание приносит своё состояние. */
static int status_flags_redirect(const char *path)
{
    char buffer[8];
    int stderr_copy = fcntl(STDERR_FILENO, F_DUPFD, 60);
    int device = open("/dev/null", APPENDING);
    int file = open(path, O_WRONLY | O_CREAT | O_TRUNC | O_APPEND, 0644);
    int plain = open("/dev/null", O_RDWR);
    if (stderr_copy < 0 || device < 0 || file < 0 || plain < 0)
        return CHECK_FAILED;
    if (fcntl(stderr_copy, F_GETFL) != O_WRONLY || fcntl(STDOUT_FILENO, F_GETFL) != O_WRONLY)
        return CHECK_FAILED;
    if (dup3(device, STDOUT_FILENO, 0) != STDOUT_FILENO || dup3(file, STDERR_FILENO, O_CLOEXEC) != STDERR_FILENO ||
        dup3(device, STDIN_FILENO, 0) != STDIN_FILENO)
        return CHECK_FAILED;
    if (fcntl(STDOUT_FILENO, F_GETFL) != APPENDING || fcntl(STDERR_FILENO, F_GETFL) != APPENDING ||
        fcntl(STDIN_FILENO, F_GETFL) != APPENDING)
        return CHECK_FAILED;
    /* Копия прежнего потока и независимое открытие сохраняют своё состояние. */
    if (fcntl(stderr_copy, F_GETFL) != O_WRONLY || fcntl(plain, F_GETFL) != O_RDWR)
        return CHECK_FAILED;
    /* Копии перенаправленного номера несут то же состояние, а прежнее описание номера не мешает. */
    int onto_copies[4];
    if (!copy_all_ways(STDOUT_FILENO, 70, onto_copies) || !all_report(onto_copies, APPENDING))
        return CHECK_FAILED;
    if (dup3(plain, STDOUT_FILENO, 0) != STDOUT_FILENO || fcntl(STDOUT_FILENO, F_GETFL) != O_RDWR ||
        !all_report(onto_copies, APPENDING))
        return CHECK_FAILED;
    /* Состояние файла совпадает с действием: запись через стандартный номер при позиции в начале идёт в конец. */
    int reader = open(path, O_RDONLY);
    if (reader < 0 || write(file, "ab", 2) != 2 || lseek(file, 0, SEEK_SET) != 0 ||
        write(STDERR_FILENO, "cd", 2) != 2)
        return CHECK_FAILED;
    return checked(read(reader, buffer, sizeof buffer) == 4 && memcmp(buffer, "abcd", 4) == 0);
}

static int cloexec_flags(void)
{
    if (fcntl(STDIN_FILENO, F_SETFD, FD_CLOEXEC) != 0 || fcntl(STDIN_FILENO, F_GETFD) != FD_CLOEXEC)
        return CHECK_FAILED;
    return checked(fcntl(STDIN_FILENO, F_SETFD, 0) == 0 && fcntl(STDIN_FILENO, F_GETFD) == 0);
}

static int cloexec_copies(void)
{
    int plain = fcntl(STDOUT_FILENO, F_DUPFD, 20);
    int marked = fcntl(STDOUT_FILENO, F_DUPFD_CLOEXEC, 21);
    int dup_plain = dup3(STDOUT_FILENO, 22, 0);
    int dup_marked = dup3(STDOUT_FILENO, 23, O_CLOEXEC);
    if (plain != 20 || marked != 21 || dup_plain != 22 || dup_marked != 23)
        return CHECK_FAILED;
    if (fcntl(plain, F_GETFD) != 0 || fcntl(marked, F_GETFD) != FD_CLOEXEC ||
        fcntl(dup_plain, F_GETFD) != 0 || fcntl(dup_marked, F_GETFD) != FD_CLOEXEC)
        return CHECK_FAILED;
    /* Признак копии не меняет признаки остальных дескрипторов. */
    if (fcntl(plain, F_SETFD, FD_CLOEXEC) != 0 || fcntl(marked, F_SETFD, 0) != 0)
        return CHECK_FAILED;
    return checked(fcntl(plain, F_GETFD) == FD_CLOEXEC && fcntl(marked, F_GETFD) == 0 &&
                   fcntl(dup_plain, F_GETFD) == 0 && fcntl(dup_marked, F_GETFD) == FD_CLOEXEC &&
                   fcntl(STDOUT_FILENO, F_GETFD) == 0);
}

static int cloexec_open(void)
{
    int marked = open(IMAGE_FILE, O_RDONLY | O_CLOEXEC);
    int plain = open(IMAGE_FILE, O_RDONLY);
    return checked(marked >= 0 && plain >= 0 && fcntl(marked, F_GETFD) == FD_CLOEXEC &&
                   fcntl(plain, F_GETFD) == 0);
}

static int unknown_command(void)
{
    struct flock lock = {0};
    return checked(fcntl(STDIN_FILENO, F_GETLK, &lock) == -1 && errno == EINVAL);
}

static int current_directory(void)
{
    char buffer[64];
    memset(buffer, 'x', sizeof buffer);
    if (getcwd(buffer, sizeof buffer) != buffer || strcmp(buffer, "/") != 0)
        return CHECK_FAILED;
    return checked(getcwd(buffer, 1) == NULL && errno == ERANGE);
}

static int directory_stat(void)
{
    struct stat opened, by_path;
    int fd = open(IMAGE_DIRECTORY, O_RDONLY | O_DIRECTORY);
    return checked(fd >= 0 && fstat(fd, &opened) == 0 && stat(IMAGE_DIRECTORY, &by_path) == 0 &&
                   S_ISDIR(opened.st_mode) && opened.st_ino == by_path.st_ino);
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
    if (strcmp(mode, "listing") == 0)
        return listing();
    if (strcmp(mode, "listing-small") == 0)
        return listing_small();
    if (strcmp(mode, "listing-file") == 0)
        return listing_file();
    if (strcmp(mode, "listing-rewind") == 0)
        return listing_rewind();
    if (strcmp(mode, "listing-seek") == 0)
        return listing_seek();
    if (strcmp(mode, "listing-seek-end") == 0)
        return listing_seek_end();
    if (strcmp(mode, "mkdir") == 0)
        return make_directory(path);
    if (strcmp(mode, "mkdir-image") == 0)
        return image_directory();
    if (strcmp(mode, "rmdir") == 0)
        return remove_directory(path);
    if (strcmp(mode, "rmdir-nonempty") == 0)
        return remove_nonempty(path);
    if (strcmp(mode, "dup3-output") == 0)
        return output_to_file(path);
    if (strcmp(mode, "dupfd") == 0)
        return duplicate_from_ten();
    if (strcmp(mode, "dup-position") == 0)
        return shared_position();
    if (strcmp(mode, "getfd") == 0)
        return descriptor_flags();
    if (strcmp(mode, "getfl") == 0)
        return status_flags();
    if (strcmp(mode, "getfl-append") == 0)
        return status_flags_append(path);
    if (strcmp(mode, "getfl-device") == 0)
        return status_flags_device();
    if (strcmp(mode, "getfl-directory") == 0)
        return status_flags_directory();
    if (strcmp(mode, "getfl-redirect") == 0)
        return status_flags_redirect(path);
    if (strcmp(mode, "cloexec-flags") == 0)
        return cloexec_flags();
    if (strcmp(mode, "cloexec-copies") == 0)
        return cloexec_copies();
    if (strcmp(mode, "cloexec-open") == 0)
        return cloexec_open();
    if (strcmp(mode, "fcntl-unknown") == 0)
        return unknown_command();
    if (strcmp(mode, "getcwd") == 0)
        return current_directory();
    if (strcmp(mode, "directory-stat") == 0)
        return directory_stat();

    return UNKNOWN_MODE;
}
