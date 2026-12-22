/* A flag a signal handler sets: the program's own last store is what is
   expected when it is read, and the run must still see the handler's. */
#include <signal.h>
#include <stdio.h>
#include <string.h>
#include <unistd.h>

static volatile sig_atomic_t got;
static int count;

static void on(int sig) { got = sig; }

int main(int argc, char **argv)
{
    struct sigaction sa;
    memset(&sa, 0, sizeof sa);
    sa.sa_handler = on;
    sigaction(SIGUSR1, &sa, 0);
    got = 0;
    count = argc;
    if (argc > 2)
        kill(getpid(), SIGUSR1);
    if (got)
        printf("signal %d seen, count %d\n", (int)got, count);
    else
        printf("no signal, count %d\n", count);
    got = 0;
    return got ? 9 : argc;
}
