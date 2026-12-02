/* Probe Linux local storage prerequisites in a disposable directory. */
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <linux/openat2.h>
#include <stdio.h>
#include <stdlib.h>
#include <sys/file.h>
#include <sys/stat.h>
#include <sys/statfs.h>
#include <sys/syscall.h>
#include <unistd.h>

static int probe(int root)
{
    int tmp = -1, second = -1, result = 1;
    struct statfs mount;
    struct stat first, final;
    struct open_how how = {
        .flags = O_RDONLY | O_DIRECTORY | O_CLOEXEC,
        .resolve = RESOLVE_BENEATH | RESOLVE_NO_SYMLINKS,
    };
    char source[64];
    if (fstatfs(root, &mount) < 0)
        goto done;
    printf("filesystem magic: 0x%lx\n", (unsigned long)mount.f_type);
    second = syscall(SYS_openat2, root, ".", &how, sizeof(how));
    if (second < 0 || flock(root, LOCK_EX | LOCK_NB) < 0)
        goto done;
    if (flock(second, LOCK_EX | LOCK_NB) != -1 || errno != EWOULDBLOCK)
        goto done;
    if (symlinkat(".", root, "link") < 0 ||
        syscall(SYS_openat2, root, "link", &how, sizeof(how)) != -1 || errno != ELOOP)
        goto done;
    if (mkdirat(root, "pending", 0700) < 0 ||
        syscall(SYS_renameat2, root, "pending", root, "canonical", RENAME_NOREPLACE) < 0 ||
        mkdirat(root, "pending", 0700) < 0 ||
        syscall(SYS_renameat2, root, "pending", root, "canonical", RENAME_NOREPLACE) != -1 ||
        errno != EEXIST)
        goto done;
    puts("openat2 confinement, flock exclusivity, RENAME_NOREPLACE: passed");
    tmp = openat(root, ".", O_TMPFILE | O_RDWR | O_CLOEXEC, 0600);
    if (tmp < 0 || write(tmp, "byte", 4) != 4)
        goto done;
    snprintf(source, sizeof(source), "/proc/self/fd/%d", tmp);
    if (linkat(AT_FDCWD, source, root, "published", AT_SYMLINK_FOLLOW) < 0 ||
        fstat(tmp, &first) < 0 || fstatat(root, "published", &final, AT_SYMLINK_NOFOLLOW) < 0 ||
        first.st_ino != final.st_ino || first.st_dev != final.st_dev || final.st_size != 4 ||
        linkat(AT_FDCWD, source, root, "published", AT_SYMLINK_FOLLOW) != -1 || errno != EEXIST)
        goto done;
    puts("O_TMPFILE and non-replacing link from /proc/self/fd: passed");
    result = 0;
done:
    if (result != 0)
        perror("Required storage behavior unavailable");
    if (second >= 0)
        close(second);
    if (tmp >= 0)
        close(tmp);
    unlinkat(root, "link", 0);
    unlinkat(root, "published", 0);
    unlinkat(root, "pending", AT_REMOVEDIR);
    unlinkat(root, "canonical", AT_REMOVEDIR);
    return result;
}

int main(int argc, char **argv)
{
    char path[4096];
    if (argc != 2 || snprintf(path, sizeof(path), "%s/stashd-capabilities-XXXXXX", argv[1]) >= (int)sizeof(path)) {
        fputs("Usage: storage-capabilities <existing disposable parent>\n", stderr);
        return 2;
    }
    if (!mkdtemp(path)) {
        perror("mkdtemp");
        return 1;
    }
    int fd = open(path, O_RDONLY | O_DIRECTORY | O_CLOEXEC | O_NOFOLLOW);
    int result = fd < 0 ? 1 : probe(fd);
    if (fd >= 0)
        close(fd);
    if (rmdir(path) < 0) {
        perror("rmdir");
        return 1;
    }
    return result;
}
