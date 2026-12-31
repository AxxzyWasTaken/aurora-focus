#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <poll.h>
#include <sched.h>
#include <signal.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/epoll.h>
#include <sys/file.h>
#include <sys/inotify.h>
#include <sys/prctl.h>
#include <sys/resource.h>
#include <sys/signalfd.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <sys/timerfd.h>
#include <sys/un.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

static int set_sock_timeout_ms(int fd, int64_t timeout_ms) {
    struct timeval tv;
    if (timeout_ms < 0) timeout_ms = 0;
    tv.tv_sec = timeout_ms / 1000;
    tv.tv_usec = (timeout_ms % 1000) * 1000;
    if (setsockopt(fd, SOL_SOCKET, SO_SNDTIMEO, &tv, sizeof(tv)) < 0) return -errno;
    if (setsockopt(fd, SOL_SOCKET, SO_RCVTIMEO, &tv, sizeof(tv)) < 0) return -errno;
    return 0;
}

static int connect_unix_raw(const uint8_t *bytes, uint64_t len, int is_abstract, int64_t timeout_ms) {
    struct sockaddr_un addr;
    memset(&addr, 0, sizeof(addr));
    addr.sun_family = AF_UNIX;
    size_t max_len = sizeof(addr.sun_path);
    if (is_abstract) {
        if (len == 0 || len >= max_len) return -ENAMETOOLONG;
        addr.sun_path[0] = '\0';
        memcpy(addr.sun_path + 1, bytes, (size_t)len);
    } else {
        if (len == 0 || len >= max_len) return -ENAMETOOLONG;
        memcpy(addr.sun_path, bytes, (size_t)len);
        addr.sun_path[len] = '\0';
    }
    socklen_t addr_len = (socklen_t)(offsetof(struct sockaddr_un, sun_path) + len + 1);
    int fd = socket(AF_UNIX, SOCK_STREAM | SOCK_CLOEXEC, 0);
    if (fd < 0) return -errno;
    int rc = set_sock_timeout_ms(fd, timeout_ms);
    if (rc < 0) {
        close(fd);
        return rc;
    }
    for (;;) {
        if (connect(fd, (const struct sockaddr *)&addr, addr_len) == 0) return fd;
        int e = errno;
        if (e == EINTR) continue;
        close(fd);
        if (e == EAGAIN || e == EINPROGRESS || e == ETIMEDOUT) return -ETIMEDOUT;
        return -e;
    }
}

int32_t af_unix_connect_path(const uint8_t *bytes, uint64_t len, int64_t timeout_ms) {
    return (int32_t)connect_unix_raw(bytes, len, 0, timeout_ms);
}

int32_t af_unix_connect_abstract(const uint8_t *bytes, uint64_t len, int64_t timeout_ms) {
    return (int32_t)connect_unix_raw(bytes, len, 1, timeout_ms);
}

int32_t af_fd_set_nonblock(int32_t fd, int32_t nonblock) {
    int flags = fcntl(fd, F_GETFL, 0);
    if (flags < 0) return -errno;
    if (nonblock) flags |= O_NONBLOCK;
    else flags &= ~O_NONBLOCK;
    if (fcntl(fd, F_SETFL, flags) < 0) return -errno;
    return 0;
}

int32_t af_fd_set_timeout_ms(int32_t fd, int64_t timeout_ms) {
    return (int32_t)set_sock_timeout_ms(fd, timeout_ms);
}

int64_t af_fd_read(int32_t fd, uint8_t *buf, uint64_t len) {
    for (;;) {
        ssize_t n = read(fd, buf, (size_t)len);
        if (n >= 0) return (int64_t)n;
        int e = errno;
        if (e == EINTR) continue;
        return -(int64_t)e;
    }
}

int64_t af_fd_write(int32_t fd, const uint8_t *buf, uint64_t len) {
    for (;;) {
        ssize_t n = send(fd, buf, (size_t)len, MSG_NOSIGNAL);
        if (n >= 0) return (int64_t)n;
        int e = errno;
        if (e == ENOTSOCK) {
            n = write(fd, buf, (size_t)len);
            if (n >= 0) return (int64_t)n;
            e = errno;
        }
        if (e == EINTR) continue;
        return -(int64_t)e;
    }
}

int32_t af_fd_close(int32_t fd) {
    if (fd < 0) return 0;
    return close(fd) == 0 ? 0 : -errno;
}

int32_t af_fd_poll_read(int32_t fd, int32_t timeout_ms) {
    struct pollfd pfd;
    pfd.fd = fd;
    pfd.events = POLLIN;
    pfd.revents = 0;
    for (;;) {
        int rc = poll(&pfd, 1, timeout_ms);
        if (rc >= 0) return rc;
        if (errno == EINTR) continue;
        return -errno;
    }
}

int32_t af_epoll_create(void) {
    int fd = epoll_create1(EPOLL_CLOEXEC);
    return fd >= 0 ? fd : -errno;
}

int32_t af_epoll_add(int32_t epfd, int32_t fd, uint64_t token) {
    struct epoll_event ev;
    memset(&ev, 0, sizeof(ev));
    ev.events = EPOLLIN | EPOLLHUP | EPOLLERR;
    ev.data.u64 = token;
    return epoll_ctl(epfd, EPOLL_CTL_ADD, fd, &ev) == 0 ? 0 : -errno;
}

int32_t af_epoll_del(int32_t epfd, int32_t fd) {
    return epoll_ctl(epfd, EPOLL_CTL_DEL, fd, NULL) == 0 ? 0 : -errno;
}

int32_t af_epoll_wait_one(int32_t epfd, int32_t timeout_ms, uint64_t *out_token, uint32_t *out_events) {
    struct epoll_event ev;
    for (;;) {
        int rc = epoll_wait(epfd, &ev, 1, timeout_ms);
        if (rc > 0) {
            if (out_token) *out_token = ev.data.u64;
            if (out_events) *out_events = ev.events;
            return 1;
        }
        if (rc == 0) return 0;
        if (errno == EINTR) continue;
        return -errno;
    }
}

int32_t af_signalfd_create(void) {
    sigset_t mask;
    sigemptyset(&mask);
    sigaddset(&mask, SIGTERM);
    sigaddset(&mask, SIGINT);
    sigaddset(&mask, SIGHUP);
    if (sigprocmask(SIG_BLOCK, &mask, NULL) < 0) return -errno;
    int fd = signalfd(-1, &mask, SFD_NONBLOCK | SFD_CLOEXEC);
    return fd >= 0 ? fd : -errno;
}

int32_t af_signalfd_read(int32_t sfd) {
    struct signalfd_siginfo info;
    ssize_t n = read(sfd, &info, sizeof(info));
    if (n == (ssize_t)sizeof(info)) return (int32_t)info.ssi_signo;
    if (n < 0) return -errno;
    return 0;
}

int32_t af_timerfd_create(void) {
    int fd = timerfd_create(CLOCK_MONOTONIC, TFD_NONBLOCK | TFD_CLOEXEC);
    return fd >= 0 ? fd : -errno;
}

int32_t af_timerfd_arm_ns(int32_t tfd, uint64_t delay_ns) {
    struct itimerspec its;
    memset(&its, 0, sizeof(its));
    its.it_value.tv_sec = (time_t)(delay_ns / 1000000000ULL);
    its.it_value.tv_nsec = (long)(delay_ns % 1000000000ULL);
    return timerfd_settime(tfd, 0, &its, NULL) == 0 ? 0 : -errno;
}

uint64_t af_timerfd_drain(int32_t tfd) {
    uint64_t exp = 0;
    ssize_t n = read(tfd, &exp, sizeof(exp));
    return n == (ssize_t)sizeof(exp) ? exp : 0;
}

int32_t af_inotify_create(void) {
    int fd = inotify_init1(IN_NONBLOCK | IN_CLOEXEC);
    return fd >= 0 ? fd : -errno;
}

int32_t af_inotify_add_watch(int32_t ifd, const uint8_t *path, uint64_t len, uint32_t mask) {
    char buf[4096];
    if (len == 0 || len >= sizeof(buf)) return -ENAMETOOLONG;
    memcpy(buf, path, (size_t)len);
    buf[len] = '\0';
    int wd = inotify_add_watch(ifd, buf, mask);
    return wd >= 0 ? wd : -errno;
}

int32_t af_inotify_rm_watch(int32_t ifd, int32_t wd) {
    return inotify_rm_watch(ifd, wd) == 0 ? 0 : -errno;
}

int32_t af_set_timerslack_ns(uint64_t ns) {
    if (prctl(PR_SET_TIMERSLACK, (unsigned long)ns, 0, 0, 0) == 0) return 0;
    return -errno;
}

uint32_t af_getuid(void) { return (uint32_t)getuid(); }
int32_t af_getpid(void) { return (int32_t)getpid(); }

uint64_t af_monotonic_ns(void) {
    struct timespec ts;
    if (clock_gettime(CLOCK_MONOTONIC, &ts) != 0) return 0;
    return (uint64_t)ts.tv_sec * 1000000000ULL + (uint64_t)ts.tv_nsec;
}

uint64_t af_boottime_ns(void) {
    struct timespec ts;
#ifdef CLOCK_BOOTTIME
    if (clock_gettime(CLOCK_BOOTTIME, &ts) == 0) {
        return (uint64_t)ts.tv_sec * 1000000000ULL + (uint64_t)ts.tv_nsec;
    }
#endif
    if (clock_gettime(CLOCK_MONOTONIC, &ts) != 0) return 0;
    return (uint64_t)ts.tv_sec * 1000000000ULL + (uint64_t)ts.tv_nsec;
}

int64_t af_stat_mtime_ns(const uint8_t *path, uint64_t len) {
    char buf[4096];
    if (len == 0 || len >= sizeof(buf)) return -ENAMETOOLONG;
    memcpy(buf, path, (size_t)len);
    buf[len] = '\0';
    struct stat st;
    if (stat(buf, &st) != 0) return -errno;
    return (int64_t)st.st_mtim.tv_sec * 1000000000LL + (int64_t)st.st_mtim.tv_nsec;
}

int32_t af_chmod_mode(const uint8_t *path, uint64_t len, uint32_t mode) {
    char buf[4096];
    if (len == 0 || len >= sizeof(buf)) return -ENAMETOOLONG;
    memcpy(buf, path, (size_t)len);
    buf[len] = '\0';
    return chmod(buf, (mode_t)mode) == 0 ? 0 : -errno;
}

int32_t af_unlink(const uint8_t *path, uint64_t len) {
    char buf[4096];
    if (len == 0 || len >= sizeof(buf)) return -ENAMETOOLONG;
    memcpy(buf, path, (size_t)len);
    buf[len] = '\0';
    return unlink(buf) == 0 ? 0 : -errno;
}

int32_t af_rename(const uint8_t *src, uint64_t slen, const uint8_t *dst, uint64_t dlen) {
    char sbuf[4096], dbuf[4096];
    if (slen == 0 || slen >= sizeof(sbuf) || dlen == 0 || dlen >= sizeof(dbuf)) return -ENAMETOOLONG;
    memcpy(sbuf, src, (size_t)slen); sbuf[slen] = '\0';
    memcpy(dbuf, dst, (size_t)dlen); dbuf[dlen] = '\0';
    return rename(sbuf, dbuf) == 0 ? 0 : -errno;
}

int32_t af_kill_zero(int32_t pid) {
    if (kill((pid_t)pid, 0) == 0) return 0;
    return -errno;
}

int32_t af_flock_open(const uint8_t *path, uint64_t len) {
    char buf[4096];
    if (len == 0 || len >= sizeof(buf)) return -ENAMETOOLONG;
    memcpy(buf, path, (size_t)len);
    buf[len] = '\0';
    int fd = open(buf, O_WRONLY | O_CREAT | O_CLOEXEC, 0666);
    if (fd < 0) return -errno;
    if (flock(fd, LOCK_EX | LOCK_NB) != 0) {
        int e = errno;
        close(fd);
        return -e;
    }
    return fd;
}

int32_t af_spawn_pw_dump(int32_t monitor, int32_t *out_pid, int32_t *out_fd) {
    int pfd[2];
    if (pipe2(pfd, O_CLOEXEC) != 0) return -errno;
    int errp[2];
    if (pipe2(errp, O_CLOEXEC) != 0) {
        int e = errno;
        close(pfd[0]);
        close(pfd[1]);
        return -e;
    }

    pid_t pid = fork();
    if (pid < 0) {
        int e = errno;
        close(pfd[0]); close(pfd[1]);
        close(errp[0]); close(errp[1]);
        return -e;
    }

    if (pid == 0) {
        close(pfd[0]);
        close(errp[0]);

        sigset_t mask;
        sigemptyset(&mask);
        sigaddset(&mask, SIGTERM);
        sigaddset(&mask, SIGINT);
        sigaddset(&mask, SIGHUP);
        sigprocmask(SIG_UNBLOCK, &mask, NULL);
        prctl(PR_SET_PDEATHSIG, SIGTERM, 0, 0, 0);

        int devnull = open("/dev/null", O_RDWR);
        if (devnull >= 0) {
            dup2(devnull, STDIN_FILENO);
            dup2(devnull, STDERR_FILENO);
            if (devnull > STDERR_FILENO) close(devnull);
        }
        dup2(pfd[1], STDOUT_FILENO);
        if (pfd[1] > STDERR_FILENO) close(pfd[1]);

        if (monitor) {
            char *argv[] = { "pw-dump", "--monitor", "--no-colors", NULL };
            execvp("pw-dump", argv);
        } else {
            char *argv[] = { "pw-dump", "--no-colors", NULL };
            execvp("pw-dump", argv);
        }

        int e = errno;
        ssize_t ignored = write(errp[1], &e, sizeof(e));
        (void)ignored;
        _exit(127);
    }

    close(pfd[1]);
    close(errp[1]);

    int child_err = 0;
    ssize_t n;
    for (;;) {
        n = read(errp[0], &child_err, sizeof(child_err));
        if (n < 0 && errno == EINTR) continue;
        break;
    }
    close(errp[0]);

    if (n == (ssize_t)sizeof(child_err)) {
        int st = 0;
        while (waitpid(pid, &st, 0) < 0 && errno == EINTR) {}
        close(pfd[0]);
        return child_err > 0 ? -child_err : -ENOENT;
    }

    int flags = fcntl(pfd[0], F_GETFL, 0);
    if (flags < 0 || fcntl(pfd[0], F_SETFL, flags | O_NONBLOCK) < 0) {
        int e = errno;
        close(pfd[0]);
        kill(pid, SIGKILL);
        int st = 0;
        while (waitpid(pid, &st, 0) < 0 && errno == EINTR) {}
        return -e;
    }

    if (out_pid) *out_pid = (int32_t)pid;
    if (out_fd) *out_fd = (int32_t)pfd[0];
    return 0;
}

int32_t af_child_kill_wait(int32_t pid) {
    if (pid <= 0) return 0;
    (void)kill((pid_t)pid, SIGKILL);
    int st = 0;
    for (;;) {
        if (waitpid((pid_t)pid, &st, 0) >= 0) return 0;
        if (errno == EINTR) continue;
        if (errno == ECHILD) return 0;
        return -errno;
    }
}

int32_t af_child_try_wait(int32_t pid, int32_t *out_status) {
    if (pid <= 0) return -ECHILD;
    int st = 0;
    for (;;) {
        pid_t rc = waitpid((pid_t)pid, &st, WNOHANG);
        if (rc == 0) return 0;
        if (rc > 0) {
            if (out_status) {
                if (WIFEXITED(st)) *out_status = WEXITSTATUS(st);
                else if (WIFSIGNALED(st)) *out_status = -WTERMSIG(st);
                else *out_status = -1;
            }
            return 1;
        }
        if (errno == EINTR) continue;
        return -errno;
    }
}

int32_t af_sleep_ms(uint64_t ms) {
    struct timespec ts;
    ts.tv_sec = (time_t)(ms / 1000ULL);
    ts.tv_nsec = (long)((ms % 1000ULL) * 1000000ULL);
    while (nanosleep(&ts, &ts) < 0) {
        if (errno == EINTR) continue;
        return -errno;
    }
    return 0;
}

int32_t af_sched_setaffinity(int32_t tid, const uint32_t *cpus, uint64_t count) {
    if (tid <= 0 || !cpus || count == 0) return -EINVAL;
    cpu_set_t set;
    CPU_ZERO(&set);
    for (uint64_t i = 0; i < count; i++) {
        if (cpus[i] < (uint32_t)CPU_SETSIZE) {
            CPU_SET((int)cpus[i], &set);
        }
    }
    if (CPU_COUNT(&set) == 0) return -EINVAL;
    return sched_setaffinity((pid_t)tid, sizeof(set), &set) == 0 ? 0 : -errno;
}

int64_t af_sched_getaffinity(int32_t tid, uint32_t *out_cpus, uint64_t cap) {
    if (tid <= 0) return -EINVAL;
    cpu_set_t set;
    CPU_ZERO(&set);
    if (sched_getaffinity((pid_t)tid, sizeof(set), &set) != 0) {
        return -(int64_t)errno;
    }
    uint64_t n = 0;
    for (int c = 0; c < CPU_SETSIZE; c++) {
        if (CPU_ISSET(c, &set)) {
            if (out_cpus && n < cap) {
                out_cpus[n] = (uint32_t)c;
            }
            n++;
        }
    }
    return (int64_t)n;
}

int32_t af_raise_tid_nice(int32_t tid, int32_t min_nice) {
    if (tid <= 0) return -EINVAL;
    errno = 0;
    int cur = getpriority(PRIO_PROCESS, (id_t)tid);
    if (cur == -1 && errno != 0) return -errno;
    if (cur < 0) return -EPERM;
    if (cur >= min_nice) return 0;
    return setpriority(PRIO_PROCESS, (id_t)tid, min_nice) == 0 ? 0 : -errno;
}

int64_t af_clk_tck(void) {
    long hz = sysconf(_SC_CLK_TCK);
    return hz > 0 ? (int64_t)hz : 100;
}

/* Linux UAPI struct sched_attr (SCHED_ATTR_SIZE_VER1 = 56 bytes, x86_64 & aarch64). */
struct af_sched_attr {
    uint32_t size;
    uint32_t sched_policy;
    uint64_t sched_flags;
    int32_t  sched_nice;
    uint32_t sched_priority;
    uint64_t sched_runtime;
    uint64_t sched_deadline;
    uint64_t sched_period;
    uint32_t sched_util_min;
    uint32_t sched_util_max;
};

#define AF_SCHED_FLAG_KEEP_POLICY    0x08ULL
#define AF_SCHED_FLAG_KEEP_PARAMS    0x10ULL
#define AF_SCHED_FLAG_UTIL_CLAMP_MIN 0x20ULL

int32_t af_sched_get_uclamp(int32_t tid, uint32_t *out_min, uint32_t *out_max, uint64_t *out_flags) {
    if (tid <= 0) return -EINVAL;
#ifdef SYS_sched_getattr
    struct af_sched_attr attr;
    memset(&attr, 0, sizeof(attr));
    if (syscall(SYS_sched_getattr, (pid_t)tid, &attr, (unsigned int)sizeof(attr), 0U) != 0) {
        return -errno;
    }
    if (attr.size < (uint32_t)sizeof(attr)) {
        return -EOPNOTSUPP;
    }
    if (out_min) *out_min = (attr.sched_util_min <= 1024U) ? attr.sched_util_min : 0U;
    if (out_max) *out_max = (attr.sched_util_max <= 1024U) ? attr.sched_util_max : 1024U;
    if (out_flags) *out_flags = attr.sched_flags;
    return 0;
#else
    (void)out_min;
    (void)out_max;
    (void)out_flags;
    return -ENOSYS;
#endif
}

/* Set per-thread uclamp.min (0..=1024) or reset to kernel default (UINT32_MAX / UCLAMP_NONE).
 * Always passes KEEP_POLICY | KEEP_PARAMS | UTIL_CLAMP_MIN so the kernel atomically preserves
 * policy, nice, RT priority, slice, and sched_reset_on_fork (zero TOCTOU policy demotion and
 * zero permanent ROF=1 leak). Checks cur.sched_util_max first (-ERANGE if util_min > util_max)
 * so intentionally capped threads are never fought with repeated -EINVAL. */
int32_t af_sched_set_uclamp_min(int32_t tid, uint32_t util_min) {
    if (tid <= 0 || (util_min > 1024U && util_min != UINT32_MAX)) return -EINVAL;
#if defined(SYS_sched_setattr) && defined(SYS_sched_getattr)
    struct af_sched_attr cur;
    memset(&cur, 0, sizeof(cur));
    if (syscall(SYS_sched_getattr, (pid_t)tid, &cur, (unsigned int)sizeof(cur), 0U) != 0) {
        return -errno;
    }
    if (cur.size < (uint32_t)sizeof(cur)) {
        return -EOPNOTSUPP;
    }

    struct af_sched_attr attr;
    memset(&attr, 0, sizeof(attr));
    attr.size = (uint32_t)sizeof(attr);
    attr.sched_flags = AF_SCHED_FLAG_KEEP_POLICY | AF_SCHED_FLAG_KEEP_PARAMS | AF_SCHED_FLAG_UTIL_CLAMP_MIN;

    if (util_min == UINT32_MAX) {
        attr.sched_util_min = UINT32_MAX;
        if (syscall(SYS_sched_setattr, (pid_t)tid, &attr, 0U) == 0) return 0;
        int e = errno;
        if (e == EINVAL) {
            attr.sched_util_min = 0U;
            return syscall(SYS_sched_setattr, (pid_t)tid, &attr, 0U) == 0 ? 0 : -errno;
        }
        return -e;
    }

    uint32_t cur_max = (cur.sched_util_max <= 1024U) ? cur.sched_util_max : 1024U;
    if (util_min > cur_max) return -ERANGE;

    attr.sched_util_min = util_min;
    return syscall(SYS_sched_setattr, (pid_t)tid, &attr, 0U) == 0 ? 0 : -errno;
#else
    return -ENOSYS;
#endif
}
