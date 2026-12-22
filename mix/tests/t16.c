/* fork: the child's side and the parent's are evaluated apart, each with
   what it knows (the child sees 0, the parent a process id). */
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/wait.h>
#include <unistd.h>

static int jobs;
static struct job { int pid; struct job *next; } *list;

static int spawn(const char *word)
{
    int pid = fork();
    if (pid < 0)
        return -1;
    if (pid == 0) {
        /* The child changes what the parent must not see changed. */
        jobs = 100;
        return 0;
    }
    struct job *j = malloc(sizeof *j);
    j->pid = pid;
    j->next = list;
    list = j;
    jobs++;
    (void)word;
    return pid;
}

int main(int argc, char **argv)
{
    int total = 0;
    for (int k = 1; k < argc; k++) {
        int pid = spawn(argv[k]);
        if (pid == 0) {
            if (!strcmp(argv[k], "write")) {
                write(1, "child writes\n", 13);
                _exit(3);
            }
            _exit((int)strlen(argv[k]) + jobs);
        }
        int status = 0;
        waitpid(pid, &status, 0);
        total += WEXITSTATUS(status);
    }
    int n = 0;
    for (struct job *j = list; j; j = j->next)
        n++;
    printf("%d jobs, %d on the list, statuses sum to %d\n", jobs, n, total);
    return jobs;
}
