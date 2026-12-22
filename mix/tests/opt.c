#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>

int main(int argc, char **argv) {
  int verbose = 0, count = 1, c;
  const char *greeting = "hello";
  while ((c = getopt(argc, argv, "vn:g:")) != -1) {
    switch (c) {
    case 'v': verbose++; break;
    case 'n': count = atoi(optarg); break;
    case 'g': greeting = optarg; break;
    default: fprintf(stderr, "usage: opt [-v] [-n count] [-g greeting] name...\n"); return 2;
    }
  }
  for (int i = optind; i < argc; i++)
    for (int k = 0; k < count; k++)
      printf("%s, %s%s\n", greeting, argv[i], verbose ? "!" : "");
  return argc - optind == 0;
}
