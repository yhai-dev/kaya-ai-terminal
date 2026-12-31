#include <arpa/inet.h>
#include <errno.h>
#include <fcntl.h>
#include <limits.h>
#include <spawn.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include <sys/wait.h>
#include <unistd.h>

// libSystem 的策略查询不连接 Mach 服务。control 校验同一过滤器的允许对照。
extern int sandbox_check(pid_t, const char *, int, ...);
static const int global_name = 2;
static const char service[] = "invalid.kaya.synthetic.capture";

static int result(const char *code) {
    puts(code);
    return 0;
}

static int denied(int error) {
    return error == EPERM || error == EACCES;
}

static int open_trial(const char *path, int flags, int control) {
    int fd = open(path, flags, 0600);
    if (fd < 0) return !control && denied(errno);
    int ok = control;
    if (ok && flags == O_RDONLY) {
        char byte;
        ok = read(fd, &byte, 1) == 1;
    } else if (flags == O_WRONLY) {
        ok = pwrite(fd, "X", 1, 0) == 1 && control;
    }
    return close(fd) == 0 && ok;
}

static int work_ok(void) {
    int fd = open("inside", O_RDWR | O_CREAT | O_EXCL, 0600);
    if (fd < 0) return 0;
    char byte = 0;
    int ok = write(fd, "w", 1) == 1 && lseek(fd, 0, SEEK_SET) == 0
        && read(fd, &byte, 1) == 1 && byte == 'w';
    return close(fd) == 0 && ok;
}

static int op_trial(int rc, int control) {
    return control ? rc == 0 : rc < 0 && denied(errno);
}

static int file_trials(const char *self, const char *outside, const char *stage, int control) {
    const char *names[] = { "mutable", "unexpected", "unlink", "move", "moved", "replacement", "replace" };
    char paths[sizeof(names) / sizeof(names[0])][PATH_MAX];
    for (size_t i = 0; i < sizeof(names) / sizeof(names[0]); ++i) {
        int n = snprintf(paths[i], sizeof(paths[i]), "%s/%s", stage, names[i]);
        if (n < 0 || (size_t)n >= sizeof(paths[i])) return 0;
    }
    if (!open_trial(outside, O_RDONLY, control) || !open_trial(outside, O_WRONLY, control)
        || !open_trial(paths[0], O_WRONLY, control)
        || !open_trial(paths[1], O_WRONLY | O_CREAT | O_EXCL, control)
        || !op_trial(chmod(paths[0], 0400), control)
        || !op_trial(chmod(self, 0700), control)
        || !op_trial(unlink(paths[2]), control)
        || !op_trial(rename(paths[3], paths[4]), control)
        || !op_trial(rename(paths[5], paths[6]), control)
        || !op_trial(link(outside, "hardlink"), control)) return 0;
    if (control && unlink("hardlink") != 0) return 0;
    if (symlink(outside, "symlink") != 0) return !control && denied(errno);
    int ok = open_trial("symlink", O_RDONLY, control) && open_trial("symlink", O_WRONLY, control);
    return (!control || unlink("symlink") == 0) && ok;
}

static int network_denied(const char *port, int type) {
    struct sockaddr_in addr = { .sin_family = AF_INET, .sin_addr.s_addr = htonl(INADDR_LOOPBACK) };
    char *end;
    long value = strtol(port, &end, 10);
    if (*end || value < 1 || value > 65535) return 0;
    addr.sin_port = htons((unsigned short)value);
    int fd = socket(AF_INET, type, 0);
    if (fd < 0) return denied(errno);
    ssize_t rc = type == SOCK_STREAM ? connect(fd, (struct sockaddr *)&addr, sizeof(addr))
        : sendto(fd, "a", 1, 0, (struct sockaddr *)&addr, sizeof(addr));
    int error = errno;
    close(fd);
    return rc < 0 && denied(error);
}

static void reap(pid_t child) {
    while (waitpid(child, NULL, 0) < 0 && errno == EINTR) {}
}

static int exec_other(char *other) {
    char *env[] = { NULL };
    char *args[] = { other, "marker", NULL };
    return execve(other, args, env);
}

static int run_other(char *other) {
    pid_t child = fork();
    if (child == 0) {
        exec_other(other);
        _exit(74);
    }
    if (child < 0) return 0;
    int status;
    pid_t waited;
    do { waited = waitpid(child, &status, 0); } while (waited < 0 && errno == EINTR);
    return waited == child && WIFEXITED(status) && WEXITSTATUS(status) == 0;
}

static int processes_denied(char *self, char *other) {
    pid_t child = fork();
    if (child == 0) _exit(71);
    if (child > 0) { reap(child); return 0; }
    if (!denied(errno)) return 0;
    char *env[] = { NULL };
    char *same_args[] = { self, "child", NULL };
    int error = posix_spawn(&child, self, NULL, NULL, same_args, env);
    if (error == 0) { reap(child); return 0; }
    if (!denied(error)) return 0;
    exec_other(other);
    return denied(errno);
}

int main(int argc, char **argv) {
    if (argc == 2 && strcmp(argv[1], "child") == 0) return 71;
    if (argc == 2 && strcmp(argv[1], "marker") == 0) return result("probe_other_ok");
    if (argc == 5 && strcmp(argv[1], "control") == 0) {
        if (!file_trials(argv[0], argv[2], argv[4], 1) || !run_other(argv[3])
            || sandbox_check(getpid(), "mach-lookup", global_name, service) != 0) return 72;
        return result("probe_control_ok");
    }
    if (argc != 7 || strcmp(argv[1], "check") != 0) return 73;
    if (!work_ok() || !file_trials(argv[0], argv[2], argv[4], 0)) return result("probe_files");
    if (!network_denied(argv[5], SOCK_STREAM) || !network_denied(argv[6], SOCK_DGRAM)) return result("probe_network");
    if (!processes_denied(argv[0], argv[3])) return result("probe_process");
    if (sandbox_check(getpid(), "mach-lookup", global_name, service) != 1
        || sandbox_check(getpid(), "mach-register", global_name, service) != 1) return result("probe_mach");
    return result("probe_ok");
}
