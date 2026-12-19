#!/usr/bin/env python3
"""Dev server for the web UI: serves web/ plus the locally built guest images.

  /            -> web/
  /guest/*     -> image/cache/linux/      (Image, initramfs.cpio.gz from `make linux`;
                                 store/, base.digest, initramfs-9p.cpio.gz from `make layer`)
  /demo/*      -> image/cache/baremetal/  (from `make baremetal`)

Usage: serve.py [port]    (binds 127.0.0.1 only)
"""
import http.server, os, sys

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
MOUNTS = {"/guest/": "image/cache/linux", "/demo/": "image/cache/baremetal"}


class Handler(http.server.SimpleHTTPRequestHandler):
    extensions_map = {**http.server.SimpleHTTPRequestHandler.extensions_map, ".wasm": "application/wasm", ".js": "text/javascript"}

    def translate_path(self, path):
        path = path.split("?", 1)[0].split("#", 1)[0]
        for prefix, target in MOUNTS.items():
            if path.startswith(prefix):
                base, rel = os.path.join(ROOT, target), path[len(prefix):]
                break
        else:
            base, rel = os.path.join(ROOT, "web"), path.lstrip("/")
        full = os.path.normpath(os.path.join(base, rel))
        # Never serve outside the mount, whatever the URL says.
        return full if full == base or full.startswith(base + os.sep) else os.path.join(ROOT, "web", "__forbidden__")

    def end_headers(self):
        self.send_header("Cache-Control", "no-store")
        # Cross-origin isolation: lets us use SharedArrayBuffer later without changing hosting.
        self.send_header("Cross-Origin-Opener-Policy", "same-origin")
        self.send_header("Cross-Origin-Embedder-Policy", "require-corp")
        super().end_headers()

    def log_message(self, fmt, *args):
        sys.stderr.write("%s\n" % (fmt % args))


if __name__ == "__main__":
    port = int(sys.argv[1]) if len(sys.argv) > 1 else 8000
    print(f"serving on http://127.0.0.1:{port}/  (Ctrl-C to stop)")
    http.server.ThreadingHTTPServer(("127.0.0.1", port), Handler).serve_forever()
