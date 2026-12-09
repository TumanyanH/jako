// SPDX-License-Identifier: GPL-2.0-only
// M9c: POSIX threads on Jako. Built with the host's gcc (-O2 -pthread) by
// `cargo xtask`, and run on the host for the reference output.
#include <pthread.h>
#include <stdatomic.h>
#include <stdio.h>
#include <string.h>
#include <unistd.h>

static long counter;
static pthread_mutex_t lock = PTHREAD_MUTEX_INITIALIZER;

static void *add(void *arg) {
    for (int i = 0; i < 100000; i++) {
        pthread_mutex_lock(&lock);
        counter++;
        pthread_mutex_unlock(&lock);
    }
    return arg;
}

static __thread long mine = 7;

static void *tls(void *arg) {
    mine = (long)arg;
    usleep(2000);
    return (void *)(mine * 10);
}

static pthread_mutex_t m = PTHREAD_MUTEX_INITIALIZER;
static pthread_cond_t cv = PTHREAD_COND_INITIALIZER;
static int turn;

static void *pong(void *arg) {
    for (int i = 0; i < 1000; i++) {
        pthread_mutex_lock(&m);
        while (turn != 1)
            pthread_cond_wait(&cv, &m);
        turn = 0;
        pthread_cond_signal(&cv);
        pthread_mutex_unlock(&m);
    }
    return arg;
}

static atomic_int detached_ran;

static void *detached(void *arg) {
    (void)arg;
    atomic_store(&detached_ran, 1);
    return NULL;
}

int main(void) {
    pthread_t t[4];
    for (long i = 0; i < 4; i++)
        pthread_create(&t[i], NULL, add, (void *)i);
    long sum = 0;
    for (int i = 0; i < 4; i++) {
        void *r;
        pthread_join(t[i], &r);
        sum += (long)r;
    }
    printf("mutex counter: %ld (joined ids sum %ld)\n", counter, sum);

    for (long i = 0; i < 4; i++)
        pthread_create(&t[i], NULL, tls, (void *)(i + 1));
    long got = 0;
    for (int i = 0; i < 4; i++) {
        void *r;
        pthread_join(t[i], &r);
        got += (long)r;
    }
    printf("thread-local: main still %ld, threads returned %ld\n", mine, got);

    pthread_t p;
    pthread_create(&p, NULL, pong, NULL);
    for (int i = 0; i < 1000; i++) {
        pthread_mutex_lock(&m);
        turn = 1;
        pthread_cond_signal(&cv);
        while (turn != 0)
            pthread_cond_wait(&cv, &m);
        pthread_mutex_unlock(&m);
    }
    pthread_join(p, NULL);
    printf("condition variable: 1000 round trips\n");

    pthread_attr_t a;
    pthread_attr_init(&a);
    pthread_attr_setdetachstate(&a, PTHREAD_CREATE_DETACHED);
    pthread_t d;
    pthread_create(&d, &a, detached, NULL);
    for (int i = 0; i < 1000 && !atomic_load(&detached_ran); i++)
        usleep(1000);
    printf("detached thread ran: %d\n", atomic_load(&detached_ran));
    return 0;
}
