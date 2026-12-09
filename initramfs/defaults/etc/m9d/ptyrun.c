// SPDX-License-Identifier: GPL-2.0-only
// M9d: run a program on a pty and type at it, like a person at a terminal.
//
//   ptyrun [-o FILE] [-s SCREEN] KEYS PROGRAM [ARGS...]
//
// KEYS is typed after the program has had 0.5 s to start. In it, `\e` is
// Escape, `\r` Return, `\x03` ^C, and `~` waits 0.3 s. The screen output
// is read (and thrown away) all along, so the program never blocks on a
// full terminal. The program's HOME is /tmp/ptyrun-home. Prints how the
// program ended, and then FILE. With -s, the screen output is saved to
// SCREEN (for looking at a failure). Built with the host's gcc by
// `cargo xtask`; the M9d tests run nvim (and less, htop) through it.
#define _GNU_SOURCE
#include <fcntl.h>
#include <poll.h>
#include <signal.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/ioctl.h>
#include <sys/stat.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

static long long now_ms(void) {
    struct timespec t;
    clock_gettime(CLOCK_MONOTONIC, &t);
    return (long long)t.tv_sec * 1000 + t.tv_nsec / 1000000;
}

static long long screen_bytes;
static FILE *screen_copy;
// The last screen bytes, for a report when the program doesn't end.
static char tail[512];
static size_t tail_len;

// Read the screen for `ms` milliseconds.
static void drain(int m, int ms) {
    long long end = now_ms() + ms;
    for (;;) {
        long long left = end - now_ms();
        if (left <= 0)
            return;
        struct pollfd p = {m, POLLIN, 0};
        if (poll(&p, 1, (int)left) == 1) {
            char buf[4096];
            ssize_t r = read(m, buf, sizeof buf);
            if (r > 0) {
                screen_bytes += r;
                if (screen_copy)
                    fwrite(buf, 1, (size_t)r, screen_copy);
                for (ssize_t i = 0; i < r; i++) {
                    if (tail_len == sizeof tail) {
                        memmove(tail, tail + 1, sizeof tail - 1);
                        tail_len--;
                    }
                    tail[tail_len++] = buf[i];
                }
            }
            else
                return;
        }
    }
}

static void print_file(const char *path) {
    if (!path)
        return;
    printf("--- file\n");
    FILE *f = fopen(path, "r");
    if (!f) {
        printf("(none)\n");
        return;
    }
    int c;
    while ((c = fgetc(f)) != EOF)
        putchar(c);
    fclose(f);
}

int main(int argc, char **argv) {
    const char *leaves = NULL;
    for (;;) {
        if (argc > 2 && strcmp(argv[1], "-o") == 0)
            leaves = argv[2];
        else if (argc > 2 && strcmp(argv[1], "-s") == 0)
            screen_copy = fopen(argv[2], "w");
        else
            break;
        argv += 2;
        argc -= 2;
    }
    if (argc < 3) {
        fprintf(stderr, "usage: ptyrun [-o FILE] KEYS PROGRAM [ARGS...]\n");
        return 2;
    }
    int m = posix_openpt(O_RDWR | O_NOCTTY);
    char name[64];
    if (m < 0 || grantpt(m) || unlockpt(m) || ptsname_r(m, name, sizeof name)) {
        perror("pty");
        return 1;
    }
    struct winsize ws = {.ws_row = 24, .ws_col = 80};
    ioctl(m, TIOCSWINSZ, &ws);
    pid_t c = fork();
    if (c == 0) {
        setsid();
        int s = open(name, O_RDWR);
        ioctl(s, TIOCSCTTY, 0);
        dup2(s, 0);
        dup2(s, 1);
        dup2(s, 2);
        close(s);
        close(m);
        setenv("TERM", "xterm-256color", 1);
        // A writable home, the same on Linux and on Jako.
        mkdir("/tmp/ptyrun-home", 0700);
        setenv("HOME", "/tmp/ptyrun-home", 1);
        execv(argv[2], argv + 2);
        _exit(127);
    }
    drain(m, 500);
    for (const char *k = argv[1]; *k; k++) {
        char b = *k;
        if (b == '~') {
            drain(m, 300);
            continue;
        }
        if (b == '\\' && k[1]) {
            k++;
            if (*k == 'e')
                b = 0x1b;
            else if (*k == 'r')
                b = '\r';
            else if (*k == 'x' && k[1] && k[2]) {
                char hex[3] = {k[1], k[2], 0};
                b = (char)strtol(hex, NULL, 16);
                k += 2;
            } else
                b = *k;
        }
        write(m, &b, 1);
        drain(m, 5);
    }
    // Wait (10 s at most) for it to end, still reading the screen.
    int st = 0;
    for (int i = 0; i < 1000; i++) {
        drain(m, 10);
        if (waitpid(c, &st, WNOHANG) == c) {
            if (WIFEXITED(st))
                printf("exited %d\n", WEXITSTATUS(st));
            else
                printf("signaled %d\n", WTERMSIG(st));
            printf("drew on the screen: %d\n", screen_bytes > 0);
            if (screen_copy)
                fclose(screen_copy);
            print_file(leaves);
            return 0;
        }
    }
    printf("still running after 10 s; the screen ended with:\n");
    for (size_t i = 0; i < tail_len; i++) {
        unsigned char c = (unsigned char)tail[i];
        if (c >= 0x20 && c < 0x7f)
            putchar(c);
        else if (c == '\n')
            putchar('\n');
    }
    printf("\n");
    kill(c, SIGKILL);
    waitpid(c, &st, 0);
    return 1;
}
