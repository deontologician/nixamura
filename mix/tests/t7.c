/* A jump back: the second return of setjmp goes on as written. */
#include <setjmp.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

static jmp_buf top;
static int tries;

static void work(const char *s, int n)
{
    if (n > 2) {
        tries++;
        longjmp(top, n);
    }
    printf("%s %d\n", s, n);
}

int main(int argc, char **argv)
{
    volatile int i = 0;
    int r = setjmp(top);
    if (r) {
        printf("back with %d after %d, i=%d\n", r, tries, i);
        if (tries > 1) return 7;
    }
    for (; i < argc; i++) {
        int n = (int)strlen(argv[i]);
        i++;
        work(argv[i - 1], n + tries * 0);
        i--;
    }
    return 3;
}
