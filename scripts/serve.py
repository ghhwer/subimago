#!/usr/bin/env python3
"""Dev server for the web UI: serves web/ plus the locally built guest images.

  /            -> web/
  /guest/*     -> image/cache/linux/      (Image from `make linux`;
                                 store/, *.digest, initramfs-9p.cpio.gz from `make layer`)

  /blob/<sha256>  GET/HEAD/PUT  the dev layer store (docs/STORAGE.md): a directory of blobs named by
                  digest. PUT recomputes the digest and refuses a mismatch; the server never
                  interprets blobs.
  /catalog        GET           what can be booted: kernels, base layers, and the initramfs that mounts
                  them. The page offers exactly these and builds none of the list itself
  /layers         GET           convenience listing of the manifests in the store (verified against
                  their names; corrupt ones are flagged, not hidden). `chain` is the stack a
                  layer was committed on, base first, when it can be worked out from built_on
  /layers/<sha256>  DELETE      remove one layer: its manifest and the chunks no other layer uses. Base
                  layers are protected, and so is a layer others were built on.
  /have           POST          JSON list of digests -> JSON list of those the store lacks

  /relay/*        the relay at $SUBIMAGO_RELAY_URL (set by scripts/serve.sh), so that the page needs one
                  port only. $SUBIMAGO_RELAY_TOKEN is added here and never reaches the browser.
                  404 without a relay

The store is image/cache/linux/store, or $SUBIMAGO_STORE. The protected bases are the digests in
image/cache/linux/{base,demo}.digest, or in the files listed in $SUBIMAGO_BASE (":"-separated).
Images are read from image/cache/linux, or $SUBIMAGO_IMAGES.

Usage: serve.py [port]    (binds 127.0.0.1 only)
"""
import hashlib, http.client, http.server, json, os, re, sys, threading, urllib.parse

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
IMAGES = os.environ.get("SUBIMAGO_IMAGES") or os.path.join(ROOT, "image/cache/linux")
MOUNTS = {"/guest/": IMAGES}
STORE = os.environ.get("SUBIMAGO_STORE") or os.path.join(ROOT, "image/cache/linux/store")
MAX_BLOB = 64 << 20
HEX = re.compile(r"^[0-9a-f]{64}$")
MAGIC = b"subimago-layer 1\n"
BASE_FILES = (os.environ["SUBIMAGO_BASE"].split(os.pathsep) if os.environ.get("SUBIMAGO_BASE")
              else [os.path.join(IMAGES, n) for n in ("base.digest", "demo.digest")])
CHUNK_REF = re.compile(rb"([0-9a-f]{64}):[0-9]+")
_listing_cache = {}
_store_lock = threading.Lock()  # a delete must not interleave with another delete or a write


KERNEL = re.compile(r"^Image(-[A-Za-z0-9._+-]+)?$")
BOOT_INITRAMFS = "initramfs-9p.cpio.gz"  # mounts the layers; the only one the page boots
BASE_NAMES = {"base.digest": ("alpine", "Alpine: full userland"), "demo.digest": ("hello", "Hello: busybox only")}


def bases():
    """The base layers on offer. Read every time: `make layer` rewrites them."""
    out = []
    for path in BASE_FILES:
        try:
            with open(path) as f:
                d = f.read().strip()
        except OSError:
            continue
        if HEX.match(d):
            stem = os.path.basename(path).split(".")[0]
            ident, name = BASE_NAMES.get(os.path.basename(path), (stem, stem))
            out.append({"id": ident, "name": name, "digest": d})
    return out


def base_digests():
    """The protected layers."""
    return {b["digest"] for b in bases()}


def catalog():
    """Kernels are found by name: Image or Image-x. The initramfs is not a choice, it only mounts
    the layers. (initramfs.cpio.gz, a userland of its own, is for tests and `make boot`.)"""
    try:
        names = sorted(os.listdir(IMAGES))
    except FileNotFoundError:
        names = []

    def image(n):
        return {"id": n, "name": n, "url": "guest/" + n, "bytes": os.path.getsize(os.path.join(IMAGES, n))}

    return {
        "kernels": [image(n) for n in names if KERNEL.match(n)],
        "initramfs": image(BOOT_INITRAMFS) if BOOT_INITRAMFS in names else None,
        "bases": bases(),
    }


def read_manifests():
    """{digest: bytes} for every file in the store that says it is a manifest, intact or not."""
    out = {}
    for name in os.listdir(STORE):
        if HEX.match(name):
            with open(os.path.join(STORE, name), "rb") as f:
                if f.read(len(MAGIC)) == MAGIC:
                    out[name] = MAGIC + f.read()
    return out


def delete_layer(digest):
    """Returns (status, reply). Removes the manifest, then the chunks only it referred to."""
    bases = base_digests()
    if digest in bases:
        return 403, {"error": "base layers are protected"}
    try:
        manifests = read_manifests()
    except FileNotFoundError:
        manifests = {}
    target = manifests.pop(digest, None)
    if target is None:
        return 404, {"error": "no such layer"}
    dependents = sum(1 for l in list_layers() if digest in (l["chain"] or []))
    if dependents:
        return 409, {"error": "%d layer(s) were built on it: delete those first" % dependents}
    used = {m.decode() for data in manifests.values() for m in CHUNK_REF.findall(data)}
    if digest in used:
        return 409, {"error": "another layer uses this blob as file data"}
    os.remove(os.path.join(STORE, digest))
    # Only sweep when every remaining reference can be trusted: a damaged manifest may have lost some.
    sweep = all(hashlib.sha256(data).hexdigest() == d for d, data in manifests.items()) and bases <= set(manifests)
    count = freed = 0
    if sweep:
        # A manifest may name anything as a chunk, so never remove a base or another layer this way.
        for d in {m.decode() for m in CHUNK_REF.findall(target)} - used - set(manifests) - bases:
            path = os.path.join(STORE, d)
            if os.path.isfile(path):
                freed += os.path.getsize(path)
                os.remove(path)
                count += 1
    return 200, {"digest": digest, "chunks": count, "bytes": freed, "swept": sweep}


def stack_id(stack):
    """What `built_on` records: must match `stack_id` in crates/vfs/src/layer.rs."""
    return hashlib.sha256(("subimago-stack 1\n" + "".join(d + "\n" for d in stack)).encode()).hexdigest()


def add_chains(layers):
    """Give each layer the stack it was built on. built_on is only a hash, so grow stacks up from the
    layers that were built on nothing and see which hashes turn up."""
    built = {}
    for l in layers:
        l["chain"] = None
        if l["builtOn"] and not l["corrupt"]:
            built.setdefault(l["builtOn"], []).append(l)
    stacks = [[l["digest"]] for l in layers if not l["builtOn"] and not l["corrupt"]]
    while stacks:
        stack = stacks.pop()
        for child in built.pop(stack_id(stack), []):
            child["chain"] = stack
            if len(stack) <= 8:  # a base and at most 8 layers can be mounted
                stacks.append(stack + [child["digest"]])
    return layers


def list_layers():
    """Manifests in the store. Verified against their names so a damaged file shows up as corrupt."""
    out = []
    try:
        names = os.listdir(STORE)
    except FileNotFoundError:
        return out
    bases = base_digests()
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
                    "entries": max(0, len(text) - 4 - sum(l.startswith("P ") for l in text)),
                    "params": [l[2:] for l in text if l.startswith("P ")],  # values its templates need
                    "corrupt": hashlib.sha256(data).hexdigest() != name,
                }
        if _listing_cache[key]:
            out.append({**_listing_cache[key], "base": name in bases})
    return add_chains(out)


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
        if p == "/catalog":
            return self._json(200, catalog())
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
        if not upstream or not self._local_host():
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
        if self.path.startswith("/relay/"):
            return self._relay()
        d = self.path[len("/layers/"):]
        if not self.path.startswith("/layers/") or not HEX.match(d):
            return self.send_error(404)
        if not self._local_host():  # destructive: not for a name rebound to 127.0.0.1
            return self.send_error(404)
        if not self._same_origin():
            return
        with _store_lock:
            self._json(*delete_layer(d))

    def _local_host(self):
        port = self.server.server_address[1]
        return self.headers.get("Host") in ("127.0.0.1:%d" % port, "localhost:%d" % port)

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
        with _store_lock:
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
        path = getattr(self, "path", "")
        if path.startswith("/relay/") or path == "/catalog" or getattr(self, "command", "") == "HEAD":
            return  # a networked guest makes several requests a second, and the page keeps checking health
        sys.stderr.write("%s\n" % (fmt % args))


if __name__ == "__main__":
    port = int(sys.argv[1]) if len(sys.argv) > 1 else 8000
    print(f"serving on http://127.0.0.1:{port}/  (Ctrl-C to stop)")
    http.server.ThreadingHTTPServer(("127.0.0.1", port), Handler).serve_forever()
