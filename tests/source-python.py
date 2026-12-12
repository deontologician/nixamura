# Runs under the stock CPython linked into the kernel image. Each import
# below that is a C extension module is a dlopen, answered from the table
# the image build made.
import hashlib
import json
import math
import socket
import sqlite3
import struct
import threading
import zlib

print("python: math", math.floor(math.sqrt(2) * 1000))
print("python: struct", struct.pack("<I", 0x6E786D).hex())
print("python: zlib", zlib.crc32(b"nixamura"))
print("python: sha256", hashlib.sha256(b"nixamura").hexdigest()[:16])
print("python: json", json.dumps({"a": [1, 2.5, None]}, sort_keys=True))

db = sqlite3.connect(":memory:")
db.execute("create table t (n integer)")
db.executemany("insert into t values (?)", [(n,) for n in range(10)])
print("python: sqlite", db.execute("select sum(n) from t").fetchone()[0])

results = []
def work(n):
    results.append(sum(range(n)))
threads = [threading.Thread(target=work, args=(1000 * (n + 1),)) for n in range(4)]
for t in threads:
    t.start()
for t in threads:
    t.join()
print("python: threads", sorted(results))

server = socket.socket()
server.bind(("127.0.0.1", 0))
server.listen(1)
client = socket.create_connection(server.getsockname())
peer, _ = server.accept()
client.sendall(b"hello")
print("python: socket", peer.recv(5).decode())
print("python: done", flush=True)
