#!/usr/bin/env python3
"""Dev server for the web UI: serves web/ plus the locally built guest images.

  /            -> web/
  /guest/*     -> image/cache/linux/      (Image, initramfs.cpio.gz from `make linux`;
                                 store/, base.digest, initramfs-9p.cpio.gz from `make layer`)
  /demo/*      -> image/cache/baremetal/  (from `make baremetal`)

  /blob/<sha256>  GET/HEAD/PUT  the dev layer store (docs/STORAGE.md): a directory of blobs named by
                  digest. PUT recomputes the digest and refuses a mismatch; the server never
                  interprets blobs.
  /layers         GET           convenience listing of the manifests in the store (verified against
                  their names; corrupt ones are flagged, not hidden)
  /have           POST          JSON list of digests -> JSON list of those the store lacks

  /relay/*        the relay at $SUBIMAGO_RELAY_URL (set by scripts/serve.sh), so that the page needs one
                  port only. $SUBIMAGO_RELAY_TOKEN is added here and never reaches the browser.
                  404 without a relay

The store is image/cache/linux/store, or $SUBIMAGO_STORE.

Usage: serve.py [port]    (binds 127.0.0.1 only)
"""
import hashlib, http.client, http.server, json, os, re, sys, urllib.parse

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
MOUNTS = {"/guest/": "image/cache/linux", "/demo/": "image/cache/baremetal"}
STORE = os.environ.get("SUBIMAGO_STORE") or os.path.join(ROOT, "image/cache/linux/store")
MAX_BLOB = 64 << 20
HEX = re.compile(r"^[0-9a-f]{64}$")
MAGIC = b"subimago-layer 1\n"
_listing_cache = {}


def list_layers():
    """Manifests in the store. Verified against their names so a damaged file shows up as corrupt."""
    out = []
    try:
        names = os.listdir(STORE)
    except FileNotFoundError:
        return out
    for name in sorted(names):
        path = os.path.join(STORE, name)
        if not HEX.match(name):
            continue
        st = os.stat(path)
        if st.st_size > MAX_BLOB:
            continue
        key = (name, st.st_mtime_ns, st.st_size)
        if key not in _listing_cache:
            with open(path, "rb") as f:
                data = f.read()
            if not data.startswith(MAGIC):
                _listing_cache[key] = None
            else:
                text = data.decode("utf-8", "replace").split("\n")
                built_on = text[1].split(" ", 1)[1] if len(text) > 1 and text[1].startswith("built_on ") else "-"
                _listing_cache[key] = {
                    "digest": name, "bytes": st.st_size, "mtime": int(st.st_mtime),
                    "builtOn": None if built_on == "-" else built_on,
                    "entries": max(0, len(text) - 4),
                    "corrupt": hashlib.sha256(data).hexdigest() != name,
                }
        if _listing_cache[key]:
            out.append(_listing_cache[key])
    return out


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

    def _json(self, code, obj):
        body = json.dumps(obj).encode()
        self.send_response(code)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def _blob_path(self):
        d = self.path.split("?", 1)[0][len("/blob/"):]
        return (d, os.path.join(STORE, d)) if HEX.match(d) else (None, None)

    def _serve_blob(self, head):
        d, path = self._blob_path()
        if not d or not os.path.isfile(path):
            return self.send_error(404, "no such blob")
        size = os.path.getsize(path)
        self.send_response(200)
        self.send_header("Content-Type", "application/octet-stream")
        self.send_header("Content-Length", str(size))
        self.send_header("ETag", '"%s"' % d)  # content addressed: never changes
        self.end_headers()
        if not head:
            with open(path, "rb") as f:
                self.wfile.write(f.read())

    def do_GET(self):
        p = self.path.split("?", 1)[0]
        if p.startswith("/blob/"):
            return self._serve_blob(False)
        if p.startswith("/relay/"):
            return self._relay()
        if p == "/layers":
            return self._json(200, list_layers())
        super().do_GET()

    def do_HEAD(self):
        if self.path.startswith("/blob/"):
            return self._serve_blob(True)
        super().do_HEAD()

    def _relay(self):
        """Forward one relay request. Only for our own page, by a local name: this is a way onto the
        network, so neither another site nor a name rebound to 127.0.0.1 may use it."""
        upstream = os.environ.get("SUBIMAGO_RELAY_URL")
        port = self.server.server_address[1]
        if not upstream or self.headers.get("Host") not in ("127.0.0.1:%d" % port, "localhost:%d" % port):
            return self.send_error(404)
        if not self._same_origin():
            return
        n = int(self.headers.get("Content-Length") or 0)
        if n < 0 or n > 4 << 20:
            return self.send_error(413)
        headers = {"Content-Type": "application/octet-stream"}
        if os.environ.get("SUBIMAGO_RELAY_TOKEN"):
            headers["Authorization"] = "Bearer " + os.environ["SUBIMAGO_RELAY_TOKEN"]
        u = urllib.parse.urlsplit(upstream)
        conn = http.client.HTTPConnection(u.hostname, u.port, timeout=45)  # a long poll lasts up to 30 s
        try:
            conn.request(self.command, self.path[len("/relay"):], self.rfile.read(n), headers)
            r = conn.getresponse()
            body = r.read()
        except OSError:
            return self.send_error(502, "the relay is not answering")
        finally:
            conn.close()
        self.send_response(r.status)
        for name in ("Content-Type", "X-Seq"):
            if r.getheader(name):
                self.send_header(name, r.getheader(name))
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def do_DELETE(self):
        if not self.path.startswith("/relay/"):
            return self.send_error(404)
        self._relay()

    def _same_origin(self):
        """Writes only from our own page: another site must not be able to fill the store via the browser."""
        o = self.headers.get("Origin")
        if o and o != "http://" + (self.headers.get("Host") or ""):
            self.send_error(403, "cross-origin write refused")
            return False
        return True

    def do_PUT(self):
        if not self._same_origin():
            return
        d, path = self._blob_path()
        if not self.path.startswith("/blob/") or not d:
            return self.send_error(400, "PUT /blob/<sha256 hex>")
        n = int(self.headers.get("Content-Length") or -1)
        if n < 0 or n > MAX_BLOB:
            return self.send_error(413 if n > MAX_BLOB else 411, "need a Content-Length up to %d bytes" % MAX_BLOB)
        data = self.rfile.read(n)
        if len(data) != n or hashlib.sha256(data).hexdigest() != d:
            return self.send_error(400, "digest mismatch")
        existed = os.path.exists(path)
        if not existed:
            os.makedirs(STORE, exist_ok=True)
            tmp = os.path.join(STORE, ".tmp-%s-%d" % (d, os.getpid()))
            with open(tmp, "wb") as f:
                f.write(data)
            os.replace(tmp, path)  # atomic: readers never see a partial blob
        self._json(200 if existed else 201, {"digest": d, "bytes": n})

    def do_POST(self):
        if self.path.startswith("/relay/"):
            return self._relay()
        if not self._same_origin():
            return
        if self.path != "/have":
            return self.send_error(404)
        n = int(self.headers.get("Content-Length") or 0)
        try:
            want = json.loads(self.rfile.read(min(n, 4 << 20)) or b"[]")
            assert isinstance(want, list) and all(isinstance(x, str) and HEX.match(x) for x in want)
        except Exception:
            return self.send_error(400, "body must be a JSON list of sha256 hex digests")
        self._json(200, [d for d in want if not os.path.isfile(os.path.join(STORE, d))])

    def end_headers(self):
        self.send_header("Cache-Control", "no-store")
        # Cross-origin isolation: lets us use SharedArrayBuffer later without changing hosting.
        self.send_header("Cross-Origin-Opener-Policy", "same-origin")
        self.send_header("Cross-Origin-Embedder-Policy", "require-corp")
        super().end_headers()

    def log_message(self, fmt, *args):
        if getattr(self, "path", "").startswith("/relay/"):
            return  # a networked guest makes several requests a second
        sys.stderr.write("%s\n" % (fmt % args))


if __name__ == "__main__":
    port = int(sys.argv[1]) if len(sys.argv) > 1 else 8000
    print(f"serving on http://127.0.0.1:{port}/  (Ctrl-C to stop)")
    http.server.ThreadingHTTPServer(("127.0.0.1", port), Handler).serve_forever()
