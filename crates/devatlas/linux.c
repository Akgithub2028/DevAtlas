#define _GNU_SOURCE
#include <fcntl.h>
#include <linux/openat2.h>
#include <stdint.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include <sys/statvfs.h>
#include <sys/syscall.h>
#include <unistd.h>

int atlas_open(int fd, const char *path, int directory, int scoped) {
    struct open_how how = {
        .flags = O_CLOEXEC | (directory ? O_RDONLY | O_DIRECTORY : O_PATH),
        .resolve = RESOLVE_NO_SYMLINKS | RESOLVE_NO_MAGICLINKS |
                   (scoped ? RESOLVE_BENEATH | RESOLVE_NO_XDEV : 0),
    };
    return syscall(SYS_openat2, fd, path, &how, sizeof(how));
}

int atlas_peer_uid(int fd) {
    struct ucred cred;
    socklen_t len = sizeof(cred);
    if (getsockopt(fd, SOL_SOCKET, SO_PEERCRED, &cred, &len) != 0)
        return -1;
    return cred.uid;
}

uint64_t atlas_space(const char *path) {
    struct statvfs stats;
    if (statvfs(path, &stats) != 0)
        return 0;
    return (uint64_t)stats.f_bavail * stats.f_frsize;
}

int atlas_disconnected(int fd) {
    char data;
    return recv(fd, &data, 1, MSG_DONTWAIT | MSG_PEEK) == 0;
}

int64_t atlas_birth(int fd) {
    struct statx stats = {0};
    if (statx(fd, "", AT_EMPTY_PATH, STATX_BTIME, &stats) != 0 ||
        !(stats.stx_mask & STATX_BTIME))
        return 0;
    return stats.stx_btime.tv_sec * (int64_t)1000000000 + stats.stx_btime.tv_nsec;
}
