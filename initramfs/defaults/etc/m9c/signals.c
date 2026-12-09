// SPDX-License-Identifier: GPL-2.0-only
// M9c: signals on Jako: handlers, masks, children, alarms, interrupted
// calls, the alternate stack. Built with the host's gcc by `cargo xtask`,
// and run on the host for the reference output.
#include <errno.h>
#include <signal.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

static volatile sig_atomic_t usr1, usr2, chld, alrm, intr;

static void on_usr1(int s) { usr1 += s == SIGUSR1; }
static void on_usr2(int s) { usr2 += s == SIGUSR2; }
static void on_chld(int s) { chld += s == SIGCHLD; }
static void on_alrm(int s) { alrm += s == SIGALRM; }
static void on_intr(int s) { intr += s == SIGUSR1; }

static char altstack[64 * 1024];
static volatile int on_alt;

static void on_alt_stack(int s) {
    char here;
    (void)s;
    on_alt = (uintptr_t)&here >= (uintptr_t)altstack &&
             (uintptr_t)&here < (uintptr_t)altstack + sizeof altstack;
}

static void handle(int sig, void (*f)(int), int flags) {
    struct sigaction sa;
    memset(&sa, 0, sizeof sa);
    sa.sa_handler = f;
    sa.sa_flags = flags;
    sigemptyset(&sa.sa_mask);
    sigaction(sig, &sa, NULL);
}

int main(void) {
    setvbuf(stdout, NULL, _IONBF, 0);

    handle(SIGUSR1, on_usr1, 0);
    raise(SIGUSR1);
    printf("raise: handler ran %d time(s)\n", (int)usr1);

    handle(SIGUSR2, on_usr2, 0);
    sigset_t block, pending;
    sigemptyset(&block);
    sigaddset(&block, SIGUSR2);
    sigprocmask(SIG_BLOCK, &block, NULL);
    raise(SIGUSR2);
    sigpending(&pending);
    printf("blocked: handler ran %d, pending %d\n", (int)usr2, sigismember(&pending, SIGUSR2));
    sigprocmask(SIG_UNBLOCK, &block, NULL);
    printf("unblocked: handler ran %d\n", (int)usr2);

    handle(SIGCHLD, on_chld, 0);
    pid_t c = fork();
    if (c == 0)
        _exit(3);
    int st;
    while (waitpid(c, &st, 0) < 0 && errno == EINTR) {
    }
    printf("child exited %d, SIGCHLD seen %d\n", WEXITSTATUS(st), chld > 0);

    c = fork();
    if (c == 0) {
        for (;;)
            pause();
    }
    kill(c, SIGTERM);
    while (waitpid(c, &st, 0) < 0 && errno == EINTR) {
    }
    printf("child killed: signaled %d by %d\n", WIFSIGNALED(st), WTERMSIG(st));

    handle(SIGALRM, on_alrm, 0);
    alarm(1);
    while (!alrm)
        pause();
    printf("alarm: SIGALRM %d\n", (int)alrm);

    handle(SIGUSR1, on_intr, 0);
    pid_t parent = getpid();
    c = fork();
    if (c == 0) {
        struct timespec d = {0, 200 * 1000 * 1000};
        nanosleep(&d, NULL);
        kill(parent, SIGUSR1);
        _exit(0);
    }
    struct timespec t = {30, 0};
    int r = nanosleep(&t, NULL);
    printf("nanosleep: %d, EINTR %d, handler %d\n", r, errno == EINTR, (int)intr);
    while (waitpid(c, &st, 0) < 0 && errno == EINTR) {
    }

    // SA_RESTART: a read interrupted by a handler resumes and gets data.
    int fds[2];
    pipe(fds);
    handle(SIGUSR1, on_intr, SA_RESTART);
    c = fork();
    if (c == 0) {
        struct timespec d = {0, 100 * 1000 * 1000};
        nanosleep(&d, NULL);
        kill(parent, SIGUSR1);
        nanosleep(&d, NULL);
        write(fds[1], "data", 4);
        _exit(0);
    }
    close(fds[1]);
    char buf[8] = {0};
    ssize_t n = read(fds[0], buf, sizeof buf - 1);
    printf("SA_RESTART read: %zd \"%s\", handler %d\n", n, buf, (int)intr);
    while (waitpid(c, &st, 0) < 0 && errno == EINTR) {
    }

    stack_t ss = {.ss_sp = altstack, .ss_size = sizeof altstack, .ss_flags = 0};
    sigaltstack(&ss, NULL);
    handle(SIGUSR2, on_alt_stack, SA_ONSTACK);
    raise(SIGUSR2);
    printf("alternate stack: handler ran on it %d\n", on_alt);
    return 0;
}
