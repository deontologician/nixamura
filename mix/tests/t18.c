/* setjmp and longjmp: a jump back with nothing unknown between is
   followed; one buffer saved, replaced and restored; one jump that
   depends on input. */
#include <setjmp.h>
#include <stdio.h>
#include <string.h>
#include <stdlib.h>

static jmp_buf top, saved;
static int depth;

static void fail(int code) { longjmp(top, code); }

static int check(const char *s) {
    if (strlen(s) > 3) fail(7);
    return (int)strlen(s);
}

static int inner(const char *s) {
    int r;
    memcpy(saved, top, sizeof top);
    r = setjmp(top);
    if (r == 0) {
        depth++;
        r = check(s) + 100;
    }
    memcpy(top, saved, sizeof top);
    return r;
}

int main(int argc, char **argv) {
    int r = setjmp(top);
    if (r) {
        printf("outer caught %d at depth %d\n", r, depth);
        return r;
    }
    printf("short: %d\n", inner("abc"));
    printf("long: %d\n", inner("abcdef"));
    if (argc > 1 && atoi(argv[1]) > 5) fail(atoi(argv[1]));
    fail(3);
    return 0;
}
