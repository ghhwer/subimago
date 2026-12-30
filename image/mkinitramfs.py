#!/usr/bin/env python3
"""Pack a directory into a gzip'd newc cpio archive, as root:root, without root.

Adds the device nodes the kernel needs before devtmpfs is mounted (a plain
`cpio` can't create them as an ordinary user). Usage: mkinitramfs.py DIR OUT.cpio.gz
"""
import gzip, os, stat, sys

S_IFCHR = 0o020000
EXTRA_DIRS = ["dev", "proc", "sys", "tmp", "run", "mnt"]
EXTRA_NODES = [  # name, mode, major, minor
    ("dev/console", S_IFCHR | 0o600, 5, 1),
    ("dev/null", S_IFCHR | 0o666, 1, 3),
    ("dev/tty", S_IFCHR | 0o666, 5, 0),
    ("dev/ttyS0", S_IFCHR | 0o600, 4, 64),
]


def entry(out, ino, name, mode, data=b"", rdev=(0, 0), nlink=1):
    name_b = name.encode() + b"\0"
    hdr = "070701" + "".join(
        "%08x" % v
        for v in (ino, mode, 0, 0, nlink, 0, len(data), 0, 0, rdev[0], rdev[1], len(name_b), 0)
    )
    out.write(hdr.encode() + name_b)
    out.write(b"\0" * (-(110 + len(name_b)) % 4))
    out.write(data)
    out.write(b"\0" * (-len(data) % 4))


def main(src, dst):
    ino = [0]

    def nxt():
        ino[0] += 1
        return ino[0]

    with gzip.GzipFile(dst, "wb", compresslevel=9, mtime=0) as out:
        seen = set()
        for d in EXTRA_DIRS:  # parents first: the kernel does not reliably create them
            entry(out, nxt(), d, stat.S_IFDIR | 0o755)
            seen.add(d)
        for name, mode, ma, mi in EXTRA_NODES:
            entry(out, nxt(), name, mode, rdev=(ma, mi))
            seen.add(name)
        for root, dirs, files in os.walk(src):
            dirs.sort()
            for n in sorted(dirs + files):
                path = os.path.join(root, n)
                rel = os.path.relpath(path, src)
                if rel in seen or rel.startswith("dev/"):
                    continue  # our nodes win over anything unpacked
                st = os.lstat(path)
                if stat.S_ISLNK(st.st_mode):
                    entry(out, nxt(), rel, st.st_mode, os.readlink(path).encode())
                elif stat.S_ISDIR(st.st_mode):
                    entry(out, nxt(), rel, st.st_mode)
                elif stat.S_ISREG(st.st_mode):
                    with open(path, "rb") as f:
                        entry(out, nxt(), rel, st.st_mode, f.read())
        entry(out, 0, "TRAILER!!!", 0)


if __name__ == "__main__":
    if len(sys.argv) != 3:
        sys.exit(__doc__)
    main(sys.argv[1], sys.argv[2])
