/* A program found on PATH and started: with the files that exist given,
   the search is done when the program is specialized. */
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>
#include <errno.h>

int main(int argc, char **argv)
{
    char *args[4] = { "hello", argc > 1 ? argv[1] : "none", "last", 0 };
    setenv("GREETING", "hi", 1);
    execvp("hello", args);
    printf("not started: %s\n", strerror(errno));
    return 3;
}
