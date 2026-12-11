#!/usr/bin/env python3
"""Pack nixamura's initramfs.list into a cpio archive (newc format).

  mkcpio.py <initramfs.list> <out.cpio>

The kernel's own gen_init_cpio cannot represent file names with spaces, and
real closures contain them. The list is tab-separated:

  dir    <path> <mode> <uid> <gid>
  file   <path> <source> <mode> <uid> <gid>
  slink  <path> <target> <mode> <uid> <gid>
  nod    <path> <mode> <uid> <gid> <c|b> <major> <minor>

Output is deterministic: inode numbers count up and every mtime is zero.
"""
import stat
import sys

TYPES = {"dir": stat.S_IFDIR, "file": stat.S_IFREG, "slink": stat.S_IFLNK}


def pad(out, length):
    out.write(b"\0" * (-length % 4))


def record(out, ino, name, mode, uid, gid, size=0, rdev=(0, 0), nlink=1):
    encoded = name.encode() + b"\0"
    fields = [ino, mode, uid, gid, nlink, 0, size, 0, 0, rdev[0], rdev[1], len(encoded), 0]
    header = b"070701" + b"".join(b"%08X" % f for f in fields)
    out.write(header + encoded)
    pad(out, len(header) + len(encoded))


def main():
    listing, target = sys.argv[1:]
    ino = 0
    with open(listing) as lines, open(target, "wb") as out:
        for line in lines:
            line = line.rstrip("\n")
            if not line or line.startswith("#"):
                continue
            kind, path, *rest = line.split("\t")
            ino += 1
            name = path.lstrip("/")
            if kind == "dir":
                mode, uid, gid = rest
                record(out, ino, name, stat.S_IFDIR | int(mode, 8), int(uid), int(gid), nlink=2)
            elif kind == "slink":
                link, mode, uid, gid = rest
                data = link.encode()
                record(out, ino, name, stat.S_IFLNK | int(mode, 8), int(uid), int(gid), len(data))
                out.write(data)
                pad(out, len(data))
            elif kind == "file":
                source, mode, uid, gid = rest
                with open(source, "rb") as handle:
                    data = handle.read()
                record(out, ino, name, stat.S_IFREG | int(mode, 8), int(uid), int(gid), len(data))
                out.write(data)
                pad(out, len(data))
            elif kind == "nod":
                mode, uid, gid, dev, major, minor = rest
                fmt = stat.S_IFCHR if dev == "c" else stat.S_IFBLK
                record(out, ino, name, fmt | int(mode, 8), int(uid), int(gid),
                       rdev=(int(major), int(minor)))
            else:
                sys.exit(f"mkcpio: unknown entry kind {kind!r}")
        record(out, 0, "TRAILER!!!", 0, 0, 0)
        out.write(b"\0" * (-out.tell() % 512))


if __name__ == "__main__":
    main()
