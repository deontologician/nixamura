/*
 * A service whose system call arguments are fixed several calls above the
 * system call, in C++ so that an exception can pass through the functions
 * in between.
 *
 *   handler -> emit_five (n = 5) -> emit_at (offset = 4242) -> emit -> pwrite
 *   handler -> emit_at (n = 3)                              -> emit -> pwrite
 *
 * Each request gets one line per probe:
 *   five     result of the first chain
 *   three    result of the second
 *   thrown   text of an exception thrown beneath emit and caught in the handler
 *   unwound  how many destructors in emit_at ran because of that exception
 *   back     what the file holds at the offset afterwards
 */
#include <arpa/inet.h>
#include <cerrno>
#include <cstdio>
#include <cstring>
#include <exception>
#include <netinet/in.h>
#include <stdexcept>
#include <sys/mman.h>
#include <sys/socket.h>
#include <unistd.h>

#define KEEP __attribute__((noinline, noclone))

static int unwound;

struct Guard {
	~Guard()
	{
		if (std::uncaught_exceptions())
			unwound++;
	}
};

KEEP long emit(int fd, const void *p, size_t n, off_t off, void (*hook)())
{
	long r = pwrite(fd, p, n, off);

	hook();
	return r < 0 ? -errno : r;
}

KEEP long emit_at(int fd, const void *p, size_t n, void (*hook)())
{
	Guard guard;

	return emit(fd, p, n, 4242, hook);
}

KEEP long emit_five(int fd, const void *p, void (*hook)())
{
	return emit_at(fd, p, 5, hook);
}

static void quiet() {}

static void loud()
{
	throw std::runtime_error("from beneath a copy");
}

int main()
{
	struct sockaddr_in addr = {};
	int one = 1, srv = socket(AF_INET, SOCK_STREAM, 0);
	int fd = memfd_create("deep", 0);

	addr.sin_family = AF_INET;
	addr.sin_port = htons(80);
	setsockopt(srv, SOL_SOCKET, SO_REUSEADDR, &one, sizeof(one));
	if (fd < 0 || bind(srv, (struct sockaddr *)&addr, sizeof(addr)) || listen(srv, 16)) {
		perror("deep: listen");
		return 1;
	}
	for (;;) {
		static char in[2048], body[1024], out[2048];
		char back[8] = {}, what[64] = "nothing";
		int c = accept(srv, NULL, NULL), len, total, before = unwound;
		long five, three;

		if (c < 0)
			continue;
		if (read(c, in, sizeof(in)) < 0) {
			close(c);
			continue;
		}
		five = emit_five(fd, "hello", quiet);
		three = emit_at(fd, "abc", 3, quiet);
		try {
			emit_five(fd, "HELLO", loud);
		} catch (const std::exception &e) {
			snprintf(what, sizeof(what), "%s", e.what());
		}
		if (pread(fd, back, 5, 4242) < 0)
			snprintf(back, sizeof(back), "E%d", errno);
		len = snprintf(body, sizeof(body), "five %ld\nthree %ld\nthrown %s\nunwound %d\nback %s\n",
			       five, three, what, unwound - before, back);
		total = snprintf(out, sizeof(out),
				 "HTTP/1.0 200 OK\r\nContent-Type: text/plain\r\n"
				 "Content-Length: %d\r\n\r\n%s", len, body);
		if (write(c, out, total) < 0)
			perror("deep: write");
		close(c);
	}
}
