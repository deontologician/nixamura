"""Test service: count boots on a disk, and note on the disk when told to stop."""
import os
import signal
import sys
from http.server import BaseHTTPRequestHandler, HTTPServer

BOOTS = "/data/boots"
STOPPED = "/data/stopped"


def read(path):
    try:
        with open(path) as f:
            return f.read().strip()
    except FileNotFoundError:
        return "never"


boots = int(read(BOOTS).replace("never", "0")) + 1
stopped = read(STOPPED)
with open(BOOTS, "w") as f:
    f.write(f"{boots}\n")
    f.flush()
    os.fsync(f.fileno())


def stop(signum, frame):
    # Not synced: getting this to the disk is the image's job.
    with open(STOPPED, "w") as f:
        f.write(f"boot {boots} by signal {signum}\n")
    print("boots: asked to stop", flush=True)
    sys.exit(0)


signal.signal(signal.SIGINT, stop)


class Boots(BaseHTTPRequestHandler):
    def do_GET(self):
        body = f"boots {boots}, last stopped: {stopped}\n".encode()
        self.send_response(200)
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def log_message(self, fmt, *args):
        pass


if __name__ == "__main__":
    HTTPServer(("0.0.0.0", 80), Boots).serve_forever()
