"""Test service: answer one request, then exit so the supervisor restarts us."""
import os
from http.server import BaseHTTPRequestHandler, HTTPServer


class Once(BaseHTTPRequestHandler):
    def do_GET(self):
        body = f"pid {os.getpid()}\n".encode()
        self.send_response(200)
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def log_message(self, fmt, *args):
        pass


if __name__ == "__main__":
    HTTPServer(("0.0.0.0", 80), Once).handle_request()
