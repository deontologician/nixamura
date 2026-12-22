/* The locale as the C library sets it up from an empty environment. */
#include <locale.h>
#include <stdio.h>
#include <stdlib.h>
#include <wchar.h>

int main(int argc, char **argv)
{
    char *was = setlocale(LC_ALL, "");
    mbstate_t st = { 0 };
    size_t n = mbrlen(argc > 1 ? argv[1] : "x", 4, &st);
    if (MB_CUR_MAX > 1)
        printf("multibyte %d, first is %zu long, locale %s\n", (int)MB_CUR_MAX, n, was ? was : "(none)");
    else
        printf("single byte, locale %s\n", was ? was : "(none)");
    return (int)MB_CUR_MAX;
}
