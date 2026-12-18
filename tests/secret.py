"""Test service: answer with the token on the read-only disk, and whether it can be changed."""
from http.server import BaseHTTPRequestHandler, HTTPServer

with open("/secrets/token") as f:
    token = f.read().strip()
try:
    open("/secrets/token", "a").close()
    writable = "writable"
except OSError:
    writable = "read-only"


class Reader(BaseHTTPRequestHandler):
    def do_GET(self):
        body = f"token {token} {writable}\n".encode()
        self.send_response(200)
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def log_message(self, fmt, *args):
        pass


if __name__ == "__main__":
    HTTPServer(("0.0.0.0", 80), Reader).serve_forever()
