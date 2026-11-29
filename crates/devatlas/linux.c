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

#include <errno.h>
#include <linux/audit.h>
#include <linux/filter.h>
#include <linux/landlock.h>
#include <linux/seccomp.h>
#include <stddef.h>
#include <signal.h>
#include <sys/prctl.h>
#include <sys/resource.h>

int atlas_landlock_abi(void) {
    return syscall(SYS_landlock_create_ruleset, NULL, 0, LANDLOCK_CREATE_RULESET_VERSION);
}

static int worker_limits(void) {
    const struct rlimit memory = { 700 * 1024 * 1024, 700 * 1024 * 1024 };
    const struct rlimit cpu = { 25, 25 };
    const struct rlimit files = { 0, 0 };
    const struct rlimit descriptors = { 128, 128 };
    return setrlimit(RLIMIT_AS, &memory) || setrlimit(RLIMIT_CPU, &cpu) ||
           setrlimit(RLIMIT_FSIZE, &files) || setrlimit(RLIMIT_CORE, &files) ||
           setrlimit(RLIMIT_NOFILE, &descriptors) ? -1 : 0;
}

static int allow_path(int rules, const char *path, uint64_t access, int optional) {
    int fd = open(path, O_PATH | O_CLOEXEC);
    if (fd < 0)
        return optional && errno == ENOENT ? 0 : -1;
    struct landlock_path_beneath_attr rule = { .parent_fd = fd, .allowed_access = access };
    int result = syscall(SYS_landlock_add_rule, rules, LANDLOCK_RULE_PATH_BENEATH, &rule, 0);
    int error = errno;
    close(fd);
    errno = error;
    return result;
}

#define DENY(call) \
    BPF_JUMP(BPF_JMP | BPF_JEQ | BPF_K, SYS_##call, 0, 1), \
    BPF_STMT(BPF_RET | BPF_K, SECCOMP_RET_ERRNO | EPERM)

static int deny_network(void) {
    struct sock_filter filters[] = {
        BPF_STMT(BPF_LD | BPF_W | BPF_ABS, offsetof(struct seccomp_data, arch)),
#if defined(__x86_64__)
        BPF_JUMP(BPF_JMP | BPF_JEQ | BPF_K, AUDIT_ARCH_X86_64, 1, 0),
#elif defined(__aarch64__)
        BPF_JUMP(BPF_JMP | BPF_JEQ | BPF_K, AUDIT_ARCH_AARCH64, 1, 0),
#else
#error Unsupported worker sandbox architecture
#endif
        BPF_STMT(BPF_RET | BPF_K, SECCOMP_RET_KILL_PROCESS),
        BPF_STMT(BPF_LD | BPF_W | BPF_ABS, offsetof(struct seccomp_data, nr)),
        BPF_JUMP(BPF_JMP | BPF_JGE | BPF_K, 0x40000000, 0, 1),
        BPF_STMT(BPF_RET | BPF_K, SECCOMP_RET_KILL_PROCESS),
        DENY(socket), DENY(socketpair), DENY(connect), DENY(io_uring_setup),
        DENY(ptrace), DENY(process_vm_readv), DENY(process_vm_writev), DENY(pidfd_getfd),
        DENY(setpgid), DENY(setsid), DENY(kill), DENY(tkill), DENY(tgkill),
        BPF_STMT(BPF_RET | BPF_K, SECCOMP_RET_ALLOW),
    };
    struct sock_fprog program = { .len = sizeof(filters) / sizeof(filters[0]), .filter = filters };
    return prctl(PR_SET_SECCOMP, SECCOMP_MODE_FILTER, &program);
}

int atlas_restrict_worker(const char *program, const char *scope, const char *assets) {
    pid_t parent = getppid();
    if (prctl(PR_SET_PDEATHSIG, SIGKILL) < 0 || parent == 1 || getppid() != parent) {
        errno = EPIPE;
        return -1;
    }
    int abi = atlas_landlock_abi();
    if (abi < 3) {
        errno = ENOSYS;
        return -1;
    }
    const uint64_t read_file = LANDLOCK_ACCESS_FS_READ_FILE;
    const uint64_t execute = LANDLOCK_ACCESS_FS_EXECUTE;
    const uint64_t read_tree = read_file | LANDLOCK_ACCESS_FS_READ_DIR;
    // ABI 3 introduces TRUNCATE. ABI 5 adds device IOCTL restrictions.
    const struct landlock_ruleset_attr attrs = {
        .handled_access_fs = (1ULL << (abi >= 5 ? 16 : 15)) - 1,
    };
    int rules = syscall(SYS_landlock_create_ruleset, &attrs, sizeof(attrs), 0);
    if (rules < 0)
        return -1;
    int result = allow_path(rules, program, read_file | execute, 0) ||
                 (scope && allow_path(rules, scope, read_tree, 0)) ||
                 (assets && allow_path(rules, assets, read_tree, 0)) ||
                 allow_path(rules, "/usr/lib", read_tree | execute, 0) ||
                 allow_path(rules, "/etc/ld.so.cache", read_file, 1) ||
                 allow_path(rules, "/usr/share/tesseract-ocr", read_tree, 1) ||
                 allow_path(rules, "/usr/share/poppler", read_tree, 1) ||
                 allow_path(rules, "/usr/share/fonts", read_tree, 1) ||
                 allow_path(rules, "/etc/fonts", read_tree, 1) ||
                 worker_limits() ||
                 prctl(PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) ||
                 syscall(SYS_landlock_restrict_self, rules, 0) ||
                 deny_network();
    int error = errno;
    close(rules);
    errno = error;
    return result ? -1 : 0;
}
