/* Проверка памяти Linux-процесса. Первый аргумент выбирает режим, успех режима - код 42.
 * Режимы `guard` и `unmap-middle` проверяют доступные страницы, пишут строку `KEPT` в
 * стандартный вывод и завершаются обращением к недоступной странице. */
#define _GNU_SOURCE
#include <errno.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/syscall.h>
#include <unistd.h>

enum {
    UNKNOWN_MODE = 1,
    CHECK_FAILED,
    PASSED = 42,
};

#define PAGE 4096UL
#define HEAP_GROWTH (64 * 1024UL)
#define HEAP_BEYOND_RESERVE (2UL << 30)
#define HEAP_REGROWTH (512 * 1024UL)
#define BLOCK (1024 * 1024UL)
#define NO_ACCESS_BYTES (1UL << 30)
#define FILLER 0x5a
#define KEPT "accessible pages kept\n"

static int checked(int passed)
{
    return passed ? PASSED : CHECK_FAILED;
}

/* `brk` и `sbrk` musl не меняют границу, поэтому куча растёт прямым вызовом. */
static unsigned long heap_break(unsigned long address)
{
    return (unsigned long)syscall(SYS_brk, address);
}

static volatile char *mapped(size_t pages)
{
    void *memory = mmap(NULL, pages * PAGE, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS,
                        -1, 0);
    return memory == MAP_FAILED ? NULL : memory;
}

static int heap(void)
{
    unsigned long start = heap_break(0);
    unsigned long end = start + HEAP_GROWTH;
    if (heap_break(end) != end)
        return CHECK_FAILED;
    volatile char *last = (volatile char *)(end - 1);
    *last = FILLER;
    return checked(*last == FILLER);
}

static int heap_regrowth(void)
{
    unsigned long start = heap_break(0);
    unsigned long end = start + HEAP_REGROWTH;
    unsigned long low = start + PAGE;
    if (heap_break(end) != end)
        return CHECK_FAILED;
    *(volatile char *)low = FILLER;
    *(volatile char *)(end - 1) = FILLER;
    if (heap_break(low) != low)
        return CHECK_FAILED;
    /* Страница выше границы без прав получает при росте кучи чтение, запись и нули. */
    (void)mprotect((void *)low, PAGE, PROT_NONE);
    if (heap_break(end) != end)
        return CHECK_FAILED;
    return checked(*(volatile char *)low == 0 && *(volatile char *)(end - 1) == 0);
}

static int heap_limit(void)
{
    unsigned long start = heap_break(0);
    return checked(heap_break(start + HEAP_BEYOND_RESERVE) == start);
}

static int large_block(void)
{
    char *volatile block = malloc(BLOCK);
    if (block == NULL)
        return CHECK_FAILED;
    memset(block, FILLER, BLOCK);
    int filled = block[BLOCK - 1] == FILLER;
    free(block);
    return checked(filled);
}

static int file(void)
{
    void *memory = mmap(NULL, PAGE, PROT_READ, MAP_PRIVATE, STDIN_FILENO, 0);
    return checked(memory == MAP_FAILED && errno == ENODEV);
}

static int fixed(void)
{
    volatile char *pages = mapped(4);
    if (pages == NULL)
        return CHECK_FAILED;
    for (size_t page = 0; page < 4; page++)
        pages[page * PAGE] = FILLER;
    void *second = mmap((void *)(pages + PAGE), PAGE, PROT_READ | PROT_WRITE,
                        MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED, -1, 0);
    if (second != (void *)(pages + PAGE))
        return CHECK_FAILED;
    return checked(pages[0] == FILLER && pages[PAGE] == 0 && pages[2 * PAGE] == FILLER &&
                   pages[3 * PAGE] == FILLER);
}

static int no_access(void)
{
    void *memory = mmap(NULL, NO_ACCESS_BYTES, PROT_NONE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    if (memory == MAP_FAILED)
        return CHECK_FAILED;
    volatile char *last = (volatile char *)memory + NO_ACCESS_BYTES - PAGE;
    if (mprotect((void *)last, PAGE, PROT_READ | PROT_WRITE) != 0 || *last != 0)
        return CHECK_FAILED;
    *last = FILLER;
    return checked(*last == FILLER);
}

static int guard(void)
{
    volatile char *pages = mapped(3);
    if (pages == NULL || mprotect((void *)(pages + PAGE), PAGE, PROT_NONE) != 0)
        return CHECK_FAILED;
    pages[0] = FILLER;
    pages[2 * PAGE] = FILLER;
    if (pages[0] != FILLER || pages[2 * PAGE] != FILLER)
        return CHECK_FAILED;
    (void)write(STDOUT_FILENO, KEPT, strlen(KEPT));
    (void)pages[PAGE];
    return CHECK_FAILED;
}

/* `read` пишет в буфер, поэтому страница без права записи даёт `EFAULT`. */
static int read_only(volatile char *page)
{
    return read(STDIN_FILENO, (void *)page, 1) == -1 && errno == EFAULT && *page == FILLER;
}

static int protect_two(void)
{
    volatile char *pages = mapped(2);
    if (pages == NULL)
        return CHECK_FAILED;
    void *second = mmap((void *)(pages + PAGE), PAGE, PROT_READ | PROT_WRITE,
                        MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED, -1, 0);
    if (second != (void *)(pages + PAGE))
        return CHECK_FAILED;
    pages[0] = FILLER;
    pages[PAGE] = FILLER;
    if (mprotect((void *)pages, 2 * PAGE, PROT_READ) != 0)
        return CHECK_FAILED;
    return checked(read_only(pages) && read_only(pages + PAGE));
}

static int unmap_middle(void)
{
    volatile char *pages = mapped(3);
    if (pages == NULL)
        return CHECK_FAILED;
    for (size_t page = 0; page < 3; page++)
        pages[page * PAGE] = FILLER;
    if (munmap((void *)(pages + PAGE), PAGE) != 0)
        return CHECK_FAILED;
    if (pages[0] != FILLER || pages[2 * PAGE] != FILLER)
        return CHECK_FAILED;
    (void)write(STDOUT_FILENO, KEPT, strlen(KEPT));
    (void)pages[PAGE];
    return CHECK_FAILED;
}

static int write_unmapped(void)
{
    volatile char *page = mapped(1);
    if (page == NULL || munmap((void *)page, PAGE) != 0)
        return CHECK_FAILED;
    return checked(write(STDOUT_FILENO, (const void *)page, 1) == -1 && errno == EFAULT);
}

int main(int argc, char **argv)
{
    if (argc != 2)
        return UNKNOWN_MODE;

    const char *mode = argv[1];
    errno = 0;

    if (strcmp(mode, "heap") == 0)
        return heap();
    if (strcmp(mode, "heap-regrowth") == 0)
        return heap_regrowth();
    if (strcmp(mode, "heap-limit") == 0)
        return heap_limit();
    if (strcmp(mode, "malloc") == 0)
        return large_block();
    if (strcmp(mode, "file") == 0)
        return file();
    if (strcmp(mode, "fixed") == 0)
        return fixed();
    if (strcmp(mode, "no-access") == 0)
        return no_access();
    if (strcmp(mode, "guard") == 0)
        return guard();
    if (strcmp(mode, "protect-two") == 0)
        return protect_two();
    if (strcmp(mode, "unmap-middle") == 0)
        return unmap_middle();
    if (strcmp(mode, "write-unmapped") == 0)
        return write_unmapped();

    return UNKNOWN_MODE;
}
