/* fork, a program started in the child, wait: with --hold-sigchld
   --vfork the child is made by vfork where it only starts the program.
   What it changes in memory first (a variable, the heap) is not there
   for the parent; the second child writes before it starts its program,
   which a child in shared memory may not, and is made by fork after
   all. */
#include <stdlib.h>
#include <string.h>
#include <unistd.h>
#include <sys/wait.h>

extern char **environ;
static int counter;
static char *note;

static inline __attribute__((always_inline)) void once(int k, char *program) {
    char digit[2] = { (char)('0' + k), 0 };
    char *args[] = { "echo", "child", digit, 0 };
    char line[] = "0: status 0 counter 0 note none\n";
    int status = 0;
    /* (The call itself, as a shell's is once the C library's fork() is
       part of its caller: a child made by vfork may not return from the
       function that made it.) */
    long p;
    __asm__ volatile("syscall" : "=a"(p) : "a"(57L) : "rcx", "r11", "memory");
    if (p == 0) {
        counter += 100;
        note = malloc(16);
        if (note) strcpy(note, "child");
        if (k == 1) write(1, "before the program\n", 19);
        execve(program, args, environ);
        _exit(9);
    }
    waitpid((pid_t)p, &status, 0);
    counter++;
    line[0] = (char)('0' + k);
    line[10] = (char)('0' + WEXITSTATUS(status));
    line[20] = (char)('0' + counter);
    if (note) memcpy(line + 27, "some", 4);
    write(1, line, sizeof line - 1);
}

int main(int argc, char **argv) {
    once(0, argv[1]);
    once(1, argv[1]);
    once(2, argv[1]);
    return counter;
}
