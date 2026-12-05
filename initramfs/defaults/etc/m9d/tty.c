// SPDX-License-Identifier: GPL-2.0-only
// M9d: terminals on Jako: a pty's line discipline (canonical lines, echo,
// raw mode, ^C, ^Z), window sizes, job control, and poll/select/epoll/
// eventfd. Built with the host's gcc by `cargo xtask`, and run on the host
// for the reference output.
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <poll.h>
#include <signal.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/epoll.h>
#include <sys/eventfd.h>
#include <sys/ioctl.h>
#include <sys/select.h>
#include <sys/wait.h>
#include <termios.h>
#include <time.h>
#include <unistd.h>

static void show(const char *what, const char *s, size_t n) {
    printf("%s: \"", what);
    for (size_t i = 0; i < n; i++) {
        unsigned char c = (unsigned char)s[i];
        if (c == '\r')
            printf("\\r");
        else if (c == '\n')
            printf("\\n");
        else if (c < 0x20 || c >= 0x7f)
            printf("\\x%02x", c);
        else
            putchar(c);
    }
    printf("\"\n");
}

// Read the master until `want` has arrived (5 s at most); show everything
// read up to and including it.
static char pending[8192];
static size_t npending;

static int expect(int m, const char *what, const char *want) {
    for (int tries = 0; tries < 500; tries++) {
        char *at = memmem(pending, npending, want, strlen(want));
        if (at) {
            size_t n = (size_t)(at - pending) + strlen(want);
            show(what, pending, n);
            memmove(pending, pending + n, npending - n);
            npending -= n;
            return 0;
        }
        struct pollfd p = {m, POLLIN, 0};
        if (poll(&p, 1, 10) == 1) {
            ssize_t r = read(m, pending + npending, sizeof pending - npending);
            if (r > 0)
                npending += (size_t)r;
        }
    }
    show("timed out; had", pending, npending);
    return -1;
}

static int open_pty(char *name) {
    int m = posix_openpt(O_RDWR | O_NOCTTY);
    if (m < 0 || grantpt(m) || unlockpt(m) || ptsname_r(m, name, 64))
        return -1;
    return m;
}

// In a child: a new session with the pty's slave as its terminal.
static void become_terminal(const char *name) {
    setsid();
    int s = open(name, O_RDWR);
    ioctl(s, TIOCSCTTY, 0);
    dup2(s, 0);
    dup2(s, 1);
    dup2(s, 2);
    if (s > 2)
        close(s);
    setvbuf(stdout, NULL, _IONBF, 0);
}

static volatile sig_atomic_t winched;
static void on_winch(int s) { winched = s; }

static void child_line_discipline(void) {
    char line[128];
    if (!fgets(line, sizeof line, stdin))
        _exit(10);
    line[strcspn(line, "\n")] = 0;
    printf("child got: %s|\n", line);
    printf("isatty %d, pgrp is fg %d\n", isatty(0), tcgetpgrp(0) == getpgrp());

    // Raw mode: bytes arrive one by one, ^C is data, no echo.
    struct termios saved, raw;
    tcgetattr(0, &saved);
    raw = saved;
    cfmakeraw(&raw);
    tcsetattr(0, TCSANOW, &raw);
    printf("raw\n");
    unsigned char b[3];
    size_t got = 0;
    while (got < 3) {
        ssize_t r = read(0, b + got, 3 - got);
        if (r <= 0)
            _exit(11);
        got += (size_t)r;
    }
    printf("bytes %02x %02x %02x\r\n", b[0], b[1], b[2]);
    // TCSAFLUSH drops input not read yet: say when it is done, so the
    // next line is typed after it.
    tcsetattr(0, TCSAFLUSH, &saved);
    printf("canonical\n");

    // Erase and kill in canonical mode.
    if (!fgets(line, sizeof line, stdin))
        _exit(12);
    line[strcspn(line, "\n")] = 0;
    printf("edited: %s|\n", line);

    // ^D on an empty line is end of file.
    printf("eof?\n");
    char c;
    printf("read at eof: %zd\n", read(0, &c, 1));

    signal(SIGWINCH, on_winch);
    printf("winch?\n");
    while (!winched)
        pause();
    struct winsize ws;
    ioctl(0, TIOCGWINSZ, &ws);
    printf("winch rows=%d cols=%d\n", ws.ws_row, ws.ws_col);

    printf("reading\n");
    read(0, line, sizeof line);
    _exit(13);
}

static void line_discipline(void) {
    char name[64];
    int m = open_pty(name);
    printf("pty: open %d, master isatty %d, name is /dev/pts/N %d\n", m >= 0, isatty(m),
           strncmp(name, "/dev/pts/", 9) == 0);
    pid_t c = fork();
    if (c == 0) {
        close(m);
        become_terminal(name);
        child_line_discipline();
    }
    write(m, "hello\r", 6);
    expect(m, "line", "child got: hello|\r\n");
    expect(m, "tty", "fg 1\r\n");
    expect(m, "mode", "raw\n");
    write(m, "\x03" "ab", 3);
    expect(m, "raw read", "bytes 03 61 62\r\n");
    expect(m, "mode", "canonical\r\n");
    write(m, "wrong\x15rihgt\x7f\x7f\x7fght\r", 18);
    expect(m, "edit", "edited: right|\r\n");
    expect(m, "prompt", "eof?\r\n");
    write(m, "\x04", 1);
    expect(m, "eof", "read at eof: 0\r\n");
    expect(m, "prompt", "winch?\r\n");
    struct winsize ws = {.ws_row = 40, .ws_col = 100};
    ioctl(m, TIOCSWINSZ, &ws);
    expect(m, "size", "cols=100\r\n");
    expect(m, "prompt", "reading\r\n");
    write(m, "\x03", 1);
    expect(m, "interrupt", "^C");
    int st;
    waitpid(c, &st, 0);
    printf("child: signaled %d by %d, exit status %d\n", WIFSIGNALED(st),
           WIFSIGNALED(st) ? WTERMSIG(st) : -1, WIFEXITED(st) ? WEXITSTATUS(st) : -1);
    close(m);
}

// A shell-like session leader on the pty starts a job in its own process
// group, gives it the terminal, and reports what happens to it. (A job
// alone in its session would be an orphaned group, where ^Z is ignored.)
static void shell(void) {
    pid_t j = fork();
    if (j == 0) {
        setpgid(0, 0);
        for (;;)
            pause();
    }
    setpgid(j, j);
    tcsetpgrp(0, j);
    printf("running\n");
    int st;
    waitpid(j, &st, WUNTRACED);
    printf("^Z: stopped %d by %d\n", WIFSTOPPED(st), WIFSTOPPED(st) ? WSTOPSIG(st) : -1);
    kill(j, SIGCONT);
    waitpid(j, &st, WCONTINUED);
    printf("SIGCONT: continued %d\n", WIFCONTINUED(st));
    kill(j, SIGSTOP);
    waitpid(j, &st, WUNTRACED);
    printf("SIGSTOP: stopped %d by %d\n", WIFSTOPPED(st), WIFSTOPPED(st) ? WSTOPSIG(st) : -1);
    kill(j, SIGTERM);
    kill(j, SIGCONT);
    waitpid(j, &st, 0);
    printf("SIGTERM: signaled %d by %d\n", WIFSIGNALED(st), WIFSIGNALED(st) ? WTERMSIG(st) : -1);
    _exit(0);
}

static void job_control(void) {
    char name[64];
    int m = open_pty(name);
    pid_t c = fork();
    if (c == 0) {
        close(m);
        become_terminal(name);
        shell();
    }
    expect(m, "job", "running\r\n");
    write(m, "\x1a", 1);
    expect(m, "job", "by 20\r\n");
    expect(m, "job", "continued 1\r\n");
    expect(m, "job", "by 19\r\n");
    expect(m, "job", "by 15\r\n");
    int st;
    waitpid(c, &st, 0);
    printf("shell: exited %d\n", WIFEXITED(st) ? WEXITSTATUS(st) : -1);
    close(m);
}

static void polling(void) {
    int p[2];
    pipe(p);
    struct pollfd f[2] = {{p[0], POLLIN, 0}, {p[1], POLLOUT, 0}};
    int n = poll(f, 2, 0);
    printf("poll empty pipe: %d ready, in %d, out %d\n", n, !!(f[0].revents & POLLIN),
           !!(f[1].revents & POLLOUT));
    write(p[1], "x", 1);
    n = poll(f, 1, 1000);
    printf("poll after write: %d, in %d\n", n, !!(f[0].revents & POLLIN));

    fd_set rd;
    FD_ZERO(&rd);
    FD_SET(p[0], &rd);
    struct timeval tv = {0, 0};
    printf("select: %d, set %d\n", select(p[0] + 1, &rd, NULL, NULL, &tv), FD_ISSET(p[0], &rd));

    int ep = epoll_create1(EPOLL_CLOEXEC);
    struct epoll_event ev = {.events = EPOLLIN, .data.u64 = 42};
    epoll_ctl(ep, EPOLL_CTL_ADD, p[0], &ev);
    struct epoll_event out[4];
    n = epoll_wait(ep, out, 4, 0);
    printf("epoll: %d, data %llu, in %d\n", n, n > 0 ? (unsigned long long)out[0].data.u64 : 0ULL,
           n > 0 && (out[0].events & EPOLLIN));
    char c;
    read(p[0], &c, 1);
    n = epoll_wait(ep, out, 4, 50);
    printf("epoll drained: %d\n", n);

    int e = eventfd(0, EFD_NONBLOCK);
    ev.data.u64 = 7;
    epoll_ctl(ep, EPOLL_CTL_ADD, e, &ev);
    uint64_t v = 5;
    write(e, &v, 8);
    v = 2;
    write(e, &v, 8);
    n = epoll_wait(ep, out, 4, 1000);
    printf("eventfd: epoll %d, data %llu\n", n, n > 0 ? (unsigned long long)out[0].data.u64 : 0ULL);
    v = 0;
    read(e, &v, 8);
    int seven = v == 7;
    ssize_t again = read(e, &v, 8);
    printf("eventfd: read 7 %d, again %zd errno EAGAIN %d\n", seven, again, errno == EAGAIN);
    epoll_ctl(ep, EPOLL_CTL_DEL, e, NULL);

    // A pipe whose writer is gone: readable (end of file) and POLLHUP.
    close(p[1]);
    f[0].revents = 0;
    n = poll(f, 1, 1000);
    printf("poll closed pipe: %d, hup %d\n", n, !!(f[0].revents & POLLHUP));

    struct timespec t0, t1, ts = {0, 50 * 1000 * 1000};
    int q[2];
    pipe(q);
    struct pollfd g = {q[0], POLLIN, 0};
    clock_gettime(CLOCK_MONOTONIC, &t0);
    n = ppoll(&g, 1, &ts, NULL);
    clock_gettime(CLOCK_MONOTONIC, &t1);
    long ms = (t1.tv_sec - t0.tv_sec) * 1000 + (t1.tv_nsec - t0.tv_nsec) / 1000000;
    printf("ppoll timeout: %d, waited 50ms+ %d\n", n, ms >= 49);

    // A pty master polls readable when the program wrote.
    char name[64];
    int m = open_pty(name);
    int s = open(name, O_RDWR | O_NOCTTY);
    struct pollfd pm = {m, POLLIN, 0};
    printf("pty master idle: %d\n", poll(&pm, 1, 0));
    write(s, "hi\n", 3);
    printf("pty master after write: %d\n", poll(&pm, 1, 1000));
    char buf[16];
    ssize_t r = read(m, buf, sizeof buf);
    show("pty master read", buf, r > 0 ? (size_t)r : 0);
    close(s);
    close(m);
}

int main(void) {
    setvbuf(stdout, NULL, _IONBF, 0);
    line_discipline();
    job_control();
    polling();
    return 0;
}
