/* Arms that report and stop, and ids from the outside. */
#define _GNU_SOURCE
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>

static void die(const char *what, const char *arg)
{
    fprintf(stderr, "t8: %s: %s\n", what, arg);
    exit(2);
}

int main(int argc, char **argv)
{
    uid_t r, e, s;
    if (argc < 2) die("missing", "argument");
    if (getresuid(&r, &e, &s) != 0) die("getresuid", "failed");
    char *copy = malloc(strlen(argv[1]) + 1);
    if (!copy) die("out of memory", argv[1]);
    strcpy(copy, argv[1]);
    if (r != e) die("setuid", copy);
    if (getuid() == 12345) die("odd user", copy);
    printf("%s %s\n", copy, r == getuid() ? "same" : "other");
    return r == 0 ? 0 : 4;
}
