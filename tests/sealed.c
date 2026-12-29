/*
 * A service that reads a file whose path is known when it is compiled.
 *
 * Each request gets one line per probe:
 *   config   the bytes of DATA_DIR/config.txt, read with one open, one read
 *            and one close in one function
 *   looped   the same file read in a loop of small reads
 *   missing  errno from opening DATA_DIR/missing.txt
 *   write    errno from opening the file for writing
 *   unlink   errno from removing it
 */
#include <arpa/inet.h>
#include <errno.h>
#include <fcntl.h>
#include <netinet/in.h>
#include <stdio.h>
#include <string.h>
#include <sys/socket.h>
#include <unistd.h>

#ifndef DATA_DIR
#error "compile with -DDATA_DIR=\"/nix/store/...\""
#endif

__attribute__((noinline)) static long load_config(char *buf, unsigned long size)
{
	long n;
	int fd = open(DATA_DIR "/config.txt", O_RDONLY | O_CLOEXEC);

	if (fd < 0)
		return -errno;
	n = read(fd, buf, size);
	close(fd);
	return n;
}

__attribute__((noinline)) static long load_looped(char *buf, unsigned long size)
{
	unsigned long have = 0;
	long n;
	int fd = open(DATA_DIR "/config.txt", O_RDONLY);

	if (fd < 0)
		return -errno;
	while (have < size && (n = read(fd, buf + have, size - have < 7 ? size - have : 7)) > 0)
		have += n;
	close(fd);
	return have;
}

__attribute__((noinline)) static int try_open(const char *path, int flags)
{
	int fd = open(path, flags);

	if (fd < 0)
		return errno;
	close(fd);
	return 0;
}

int main(void)
{
	struct sockaddr_in addr = { .sin_family = AF_INET, .sin_port = htons(80) };
	int one = 1, srv = socket(AF_INET, SOCK_STREAM, 0);

	setsockopt(srv, SOL_SOCKET, SO_REUSEADDR, &one, sizeof(one));
	if (bind(srv, (struct sockaddr *)&addr, sizeof(addr)) || listen(srv, 16)) {
		perror("sealed: listen");
		return 1;
	}
	for (;;) {
		static char in[2048], a[512], b[512], body[2048], out[4096];
		int c = accept(srv, NULL, NULL), len, total;
		long na, nb;

		if (c < 0)
			continue;
		if (read(c, in, sizeof(in)) < 0) {
			close(c);
			continue;
		}
		na = load_config(a, sizeof(a) - 1);
		nb = load_looped(b, sizeof(b) - 1);
		a[na > 0 ? na : 0] = 0;
		b[nb > 0 ? nb : 0] = 0;
		len = snprintf(body, sizeof(body),
			       "config %ld %s\nlooped %ld %s\nmissing %d\nwrite %d\nunlink %d\n",
			       na, a, nb, b,
			       try_open(DATA_DIR "/missing.txt", O_RDONLY),
			       try_open(DATA_DIR "/config.txt", O_WRONLY),
			       unlink(DATA_DIR "/config.txt") ? errno : 0);
		total = snprintf(out, sizeof(out),
				 "HTTP/1.0 200 OK\r\nContent-Type: text/plain\r\n"
				 "Content-Length: %d\r\n\r\n%s", len, body);
		if (write(c, out, total) < 0)
			perror("sealed: write");
		close(c);
	}
}
