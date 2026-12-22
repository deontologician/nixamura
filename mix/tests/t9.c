/* The C library's string functions on known and unknown strings. */
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <strings.h>

int main(int argc, char **argv)
{
    char buf[64];
    const char *a = argc > 1 ? argv[1] : "none";
    const char *path = getenv("PATH");
    strcpy(buf, "x=");
    strcat(buf, a);
    printf("%d %d %d %d\n", strcmp(a, "abc"), strncmp(a, "abd", 2), strcasecmp(a, "ABC"), memcmp(a, "abz", 3) < 0);
    printf("%s %s %zu %zu\n", strchr(buf, '=') + 1, strrchr(buf, 'c') ? "c" : "-", strspn(a, "ab"), strcspn(a, "c"));
    printf("%s %s\n", strstr(buf, "ab") ? "has" : "no", strpbrk(a, "zc") ? strpbrk(a, "zc") : "-");
    printf("%s\n", path ? path : "(no PATH)");
    return strcmp(buf, "x=abc") == 0 ? 0 : 5;
}
