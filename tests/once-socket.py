"""Test service: take the listening socket its socket unit passes in, answer
one request on it, then exit so the supervisor restarts us."""
import os
import socket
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
    # sd_listen_fds(3): the variables are for this process, and the first
    # descriptor is 3.
    assert os.environ["LISTEN_PID"] == str(os.getpid()), os.environ["LISTEN_PID"]
    assert os.environ["LISTEN_FDS"] == "1", os.environ["LISTEN_FDS"]
    server = HTTPServer(("", 0), Once, bind_and_activate=False)
    server.socket.close()
    server.socket = socket.socket(fileno=3)
    server.handle_request()
