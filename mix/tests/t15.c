/* A file whose content is given (--sealed-file): the reads, the parsing
   and what depends on it are done ahead; the program still opens the
   file and checks how much it read. */
#include <fcntl.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>

int main(int argc, char **argv)
{
    char line[128], name[64] = "?";
    int port = 0, lines = 0;
    FILE *f;
    if (argc < 2 || !(f = fopen(argv[1], "re"))) {
        puts("no configuration");
        return 2;
    }
    while (fgets(line, sizeof line, f)) {
        lines++;
        if (!strncmp(line, "port=", 5))
            port = atoi(line + 5);
        else if (!strncmp(line, "name=", 5)) {
            strncpy(name, line + 5, sizeof name - 1);
            name[strcspn(name, "\n")] = 0;
        }
    }
    fclose(f);
    /* And without the C library's buffering. */
    char head[4] = "";
    int fd = open(argv[1], O_RDONLY);
    long n = fd < 0 ? -1 : read(fd, head, 4);
    if (fd >= 0) {
        lseek(fd, 5, SEEK_SET);
        char two[3] = "";
        n += read(fd, two, 2);
        close(fd);
        printf("%s %s serves on %d (%d lines, %ld bytes, %.4s, %s)\n", name, port > 1024 ? "unprivileged" : "privileged", port, lines, n, head, two);
    }
    return port & 0xff;
}
