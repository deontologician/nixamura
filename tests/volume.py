"""Test service: count boots in a file on a disk, and say how many."""
import os
from http.server import BaseHTTPRequestHandler, HTTPServer

PATH = "/data/boots"

try:
    with open(PATH) as f:
        boots = int(f.read())
except FileNotFoundError:
    boots = 0
boots += 1
with open(PATH + ".new", "w") as f:
    f.write(f"{boots}\n")
    f.flush()
    os.fsync(f.fileno())
os.rename(PATH + ".new", PATH)
fd = os.open("/data", os.O_RDONLY)
os.fsync(fd)
os.close(fd)


class Boots(BaseHTTPRequestHandler):
    def do_GET(self):
        owner = os.stat("/data")
        body = f"boots {boots} uid {os.getuid()} owner {owner.st_uid} mode {owner.st_mode & 0o7777:o}\n".encode()
        self.send_response(200)
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def log_message(self, fmt, *args):
        pass


if __name__ == "__main__":
    HTTPServer(("0.0.0.0", 80), Boots).serve_forever()
