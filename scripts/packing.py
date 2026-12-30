"""What kernel-and-bases/pack.py and build-downloads.py share: writing archives that come out the same for whoever builds them, and license texts."""
import gzip, hashlib, io, json, os, re, stat, subprocess, sys, tarfile

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
LICENSE_FILE = re.compile(r"^(LICEN[CS]E|COPYING|COPYRIGHT|UNLICENSE)([._-].*)?$", re.I)


def read(*path, mode="r"):
    with open(os.path.join(*path), mode) as f:
        return f.read()


def run(*args, **kw):
    return subprocess.run(args, check=True, stdout=subprocess.PIPE, **kw).stdout


def file_hash(path, kind="sha256"):
    with open(path, "rb") as f:
        return hashlib.file_digest(f, kind).hexdigest()


def pack(out_dir, name, files):
    """Write out_dir/name with `files`, {path in it: path here, or its bytes}, in a folder called like the archive."""
    os.makedirs(out_dir, exist_ok=True)
    folder = re.sub(r"\.tar(\.gz)?$", "", name)
    path = os.path.join(out_dir, name)
    with open(path + ".tmp", "wb") as raw:
        out = gzip.GzipFile("", "wb", 9, raw, mtime=0) if name.endswith(".gz") else raw
        with tarfile.open(fileobj=out, mode="w", format=tarfile.PAX_FORMAT) as tar:
            for to, src in sorted(files.items()):
                info = tarfile.TarInfo(f"{folder}/{to}")
                if isinstance(src, bytes):
                    info.mode, info.size = 0o644, len(src)
                    tar.addfile(info, io.BytesIO(src))
                    continue
                st = os.lstat(src)
                info.mode = 0o755 if st.st_mode & 0o100 else 0o644
                if stat.S_ISLNK(st.st_mode):
                    info.type, info.linkname = tarfile.SYMTYPE, os.readlink(src)
                    tar.addfile(info)
                    continue
                info.size = st.st_size
                with open(src, "rb") as f:
                    tar.addfile(info, f)
        if out is not raw:
            out.close()
    os.replace(path + ".tmp", path)
    print(f"{file_hash(path)}  {name}  ({os.path.getsize(path) / 1e6:.1f} MB)")


def rust_licenses(package, target):
    """The license texts of the crates in a program, and of Rust's own library."""
    out = {}
    names = run("cargo", "tree", "--locked", "-p", package, "--target", target, "-e", "normal", "--prefix", "none", "-f", "{p}", cwd=ROOT, text=True)
    wanted = {tuple(l.split()[:2]) for l in names.splitlines() if l.strip()}
    meta = json.loads(run("cargo", "metadata", "--locked", "--format-version", "1", cwd=ROOT))
    for p in meta["packages"]:
        if p["source"] is None or (p["name"], "v" + p["version"]) not in wanted:
            continue
        here = os.path.dirname(p["manifest_path"])
        texts = [n for n in sorted(os.listdir(here)) if LICENSE_FILE.match(n)]
        if not texts:
            sys.exit(f"{p['name']} has no license file: say here where its text is")
        for n in texts:
            out[f"licenses/rust/{p['name']}-{p['version']}/{n}"] = os.path.join(here, n)
    doc = os.path.join(run("rustc", "--print", "sysroot", text=True).strip(), "share/doc/rust")
    out["licenses/rust/standard-library.html"] = os.path.join(doc, "COPYRIGHT-library.html")
    return out


def own_licenses():
    return {n: os.path.join(ROOT, n) for n in ("LICENSE-APACHE", "LICENSE-MIT")}


def write_sums(folder, names, to="SHA256SUMS"):
    """The checksums of these files, in one next to them. Returns its lines."""
    lines = [f"{file_hash(os.path.join(folder, n))}  {n}" for n in names]
    with open(os.path.join(folder, to), "w") as f:
        f.write("\n".join(lines) + "\n")
    return lines
