#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <poll.h>
#include <signal.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/epoll.h>
#include <sys/inotify.h>
#include <sys/prctl.h>
#include <sys/signalfd.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include <sys/timerfd.h>
#include <sys/un.h>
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
