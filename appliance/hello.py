"""The application: a hello-world HTTP server on loopback, fronted by nginx."""
from http.server import BaseHTTPRequestHandler, HTTPServer

BODY = b"Hello, world!\n"


class Hello(BaseHTTPRequestHandler):
    def do_GET(self):
        self.send_response(200)
        self.send_header("Content-Type", "text/plain")
        self.send_header("Content-Length", str(len(BODY)))
        self.end_headers()
        self.wfile.write(BODY)

    def log_message(self, fmt, *args):
        pass


if __name__ == "__main__":
    HTTPServer(("127.0.0.1", 8000), Hello).serve_forever()
