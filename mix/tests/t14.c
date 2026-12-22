/* What a signal was inherited as: with --signals-default the query's
   answer is expected to be the default, and checked. */
#include <signal.h>
#include <stdio.h>

static void on(int sig) { (void)sig; }

int main(int argc, char **argv)
{
    struct sigaction old, set = { 0 };
    int ignored = 0, i;
    for (i = 1; i < 32; i++) {
        if (sigaction(i, 0, &old) == 0 && old.sa_handler == SIG_IGN)
            ignored++;
    }
    if (ignored)
        printf("%d signals inherited as ignored\n", ignored);
    else
        printf("all signals at their defaults (%d arguments)\n", argc);
    /* As a shell reads it: set the default, look at what was there, put it back. */
    set.sa_handler = on;
    sigaction(SIGUSR2, &set, &old);
    printf("before: %s\n", old.sa_handler == SIG_DFL ? "default" : old.sa_handler == SIG_IGN ? "ignored" : "handler");
    set.sa_handler = SIG_DFL;
    sigaction(SIGUSR2, &set, &old);
    printf("then: %s\n", old.sa_handler == on ? "ours" : "not ours");
    return ignored;
}
