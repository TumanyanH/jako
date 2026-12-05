# SPDX-License-Identifier: GPL-2.0-only
# GNU make builds a small C project with gcc (cc1, as, collect2, ld), then
# runs it. The hashes compare the compiled code with the host's, bit for
# bit. Needs the toolchain image: `cargo xtask m9b-gcc`.
mkdir -p src
cat > src/util.h <<'END'
#ifndef UTIL_H
#define UTIL_H
unsigned long fib(unsigned n);
const char *greeting(void);
#endif
END
cat > src/util.c <<'END'
#include "util.h"
unsigned long fib(unsigned n) {
    unsigned long a = 0, b = 1;
    while (n--) {
        unsigned long t = a + b;
        a = b;
        b = t;
    }
    return a;
}
const char *greeting(void) { return "built on Jako"; }
END
cat > src/main.c <<'END'
#include <stdio.h>
#include <string.h>
#include "util.h"
int main(int argc, char **argv) {
    printf("%s: fib(50) = %lu\n", greeting(), fib(50));
    for (int i = 1; i < argc; i++)
        printf("arg %d: %s (%zu)\n", i, argv[i], strlen(argv[i]));
    return 7;
}
END
cat > Makefile <<'END'
CC = gcc
CFLAGS = -O2 -Wall -Isrc
OBJS = src/main.o src/util.o
app: $(OBJS)
	$(CC) -o $@ $(OBJS)
src/%.o: src/%.c src/util.h
	$(CC) $(CFLAGS) -c -o $@ $<
.PHONY: clean
clean:
	rm -f app $(OBJS)
END
make
./app one three
echo "app exit $?"
make
sha256sum src/main.o src/util.o app
