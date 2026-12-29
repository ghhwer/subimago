#!/usr/bin/env python3
"""Pack what is offered for download into image/cache/downloads. .github/workflows/downloads.yml runs this.

  build-downloads.py kernel            the kernel, its initramfs and the base layers, and an archive with the source of
                                       all that is in them (needs `make linux layer`)
  build-downloads.py programs TARGET   the command line and subimago-server for a Rust target. The command line knows the
                                       checksum of the `kernel` archive, which must be here already
  build-downloads.py finish            the installer, the uninstaller and SHA256SUMS, when everything else is here
  build-downloads.py test              the same for this machine only and to be tried, not given to anyone: the kernel without
                                       its source and licenses, and programs that are built faster. In image/cache/test-downloads

The same input gives the same archives, whoever builds them and when.
"""
import gzip, hashlib, io, json, os, platform, re, shutil, stat, subprocess, sys, tarfile, tempfile, urllib.request

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
LINUX = os.path.join(ROOT, "image/cache/linux")
OUT = os.path.join(ROOT, "image/cache/downloads")
SOURCES = os.path.join(ROOT, "image/cache/sources")
APORTS = "https://github.com/alpinelinux/aports"
DISTFILES = "https://distfiles.alpinelinux.org/distfiles"
LICENSE_FILE = re.compile(r"^(LICEN[CS]E|COPYING|COPYRIGHT|UNLICENSE)([._-].*)?$", re.I)
# What the installer offers: what `uname` says, and the Rust target.
TARGETS = {
    "linux-x86_64": "x86_64-unknown-linux-musl",
    "linux-aarch64": "aarch64-unknown-linux-musl",
    "macos-x86_64": "x86_64-apple-darwin",
    "macos-aarch64": "aarch64-apple-darwin",
}


def read(*path, mode="r"):
    with open(os.path.join(*path), mode) as f:
        return f.read()


def run(*args, **kw):
    return subprocess.run(args, check=True, stdout=subprocess.PIPE, **kw).stdout


def setting(script, name):
    return re.search(r"^%s=(\S+)$" % name, read(ROOT, "scripts", script), re.M)[1]


# What has a download of its own for each system: the program, and its folder in crates/. They share one version.
PROGRAMS = {"subimago": "cli", "subimago-server": "server"}
VERSIONS = {p: re.search(r'^version = "(.+)"$', read(ROOT, "crates", d, "Cargo.toml"), re.M)[1] for p, d in PROGRAMS.items()}
VERSION = VERSIONS["subimago"]
if set(VERSIONS.values()) != {VERSION}:
    sys.exit(f"the programs must have the same version: {VERSIONS}")
KERNEL = f"subimago-kernel-and-bases-{VERSION}.tar.gz"


def file_hash(path, kind="sha256"):
    with open(path, "rb") as f:
        return hashlib.file_digest(f, kind).hexdigest()


def pack(name, files):
    """Write OUT/name with `files`, {path in it: path here, or its bytes}, in a folder called like the archive."""
    os.makedirs(OUT, exist_ok=True)
    folder = re.sub(r"\.tar(\.gz)?$", "", name)
    path = os.path.join(OUT, name)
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


def tree(top, prefix):
    """{prefix/relative path: path} for every file under `top`."""
    out = {}
    for d, _, names in os.walk(top):
        for n in names:
            path = os.path.join(d, n)
            out[f"{prefix}/{os.path.relpath(path, top)}"] = path
    return out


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


def alpine_packages():
    """The packages in the base: [{P: name, V: version, L: license, o: source package, c: commit of its recipe}]."""
    out = []
    for block in read(LINUX, "rootfs/lib/apk/db/installed").split("\n\n"):
        fields = dict(l.split(":", 1) for l in block.splitlines() if l[1:2] == ":" and l[0] in "PVLoc")
        if fields:
            out.append(fields)
    return out


def alpine_sources(packages):
    """Fetch the recipe, patches and source files of each package, as it was built. Returns the folder.

    A package names the commit of its recipe, and the recipe the sha512 of every file it uses, so all of it is the
    exact source of what the pinned Alpine archive holds."""
    top = os.path.join(SOURCES, "alpine")
    shutil.rmtree(top, ignore_errors=True)
    os.makedirs(top)
    release = "v" + setting("build-rootfs.sh", "VER").rsplit(".", 1)[0]
    with tempfile.TemporaryDirectory() as git:
        run("git", "init", "-q", git)
        for name, commit in sorted({(p["o"], p["c"]) for p in packages}):
            run("git", "-C", git, "fetch", "-q", "--depth", "1", "--filter=tree:0", APORTS, commit)
            archive = run("git", "-C", git, "-c", f"remote.origin.url={APORTS}", "-c", "remote.origin.promisor=true", "archive", commit, f"main/{name}")
            with tarfile.open(fileobj=io.BytesIO(archive)) as tar:
                tar.extractall(top, filter="data")
    os.makedirs(os.path.join(SOURCES, "files"), exist_ok=True)
    for name in sorted({p["o"] for p in packages}):
        here = os.path.join(top, "main", name)
        recipe = read(here, "APKBUILD")
        sums = re.findall(r"^([0-9a-f]{128})  (\S+)$", recipe, re.M)
        if not sums and re.search(r'^source="[^"]*\w', recipe, re.M):
            sys.exit(f"{name}: its recipe has sources but no checksums")
        for want, file in sums:
            path = os.path.join(here, file)
            if not os.path.exists(path):  # not in the recipe's folder: a file from elsewhere
                kept = os.path.join(SOURCES, "files", want)
                if not os.path.exists(kept):
                    with urllib.request.urlopen(f"{DISTFILES}/{release}/{file}", timeout=60) as r, open(kept + ".tmp", "wb") as f:
                        shutil.copyfileobj(r, f)
                    if file_hash(kept + ".tmp", "sha512") != want:
                        sys.exit(f"{name}: {file} is not what its recipe says")
                    os.replace(kept + ".tmp", kept)
                shutil.copyfile(kept, path)
            if file_hash(path, "sha512") != want:
                sys.exit(f"{name}: {file} is not what its recipe says")
    return top


def license_texts(archive):
    """{name: bytes} of the license files at the top of a source archive."""
    out = {}
    with tarfile.open(archive) as tar:
        for m in tar:
            parts = m.name.removeprefix("./").split("/")
            if len(parts) == 2 and m.isfile() and LICENSE_FILE.match(parts[1]):
                out[parts[1]] = tar.extractfile(m).read()
    return out


def store_files():
    """The two bases and all they refer to, as they are in a store."""
    out, store = {}, os.path.join(LINUX, "store")
    for base in ("alpine", "hello"):
        digest = read(store, "names", base + ".digest").strip()
        out[f"store/names/{base}.digest"] = os.path.join(store, "names", base + ".digest")
        chunks = re.findall(r"\b([0-9a-f]{64}):[0-9]+", read(store, digest))
        for d in {digest, *chunks}:
            path = os.path.join(store, d)
            if file_hash(path) != d:
                sys.exit(f"{path} is damaged")
            out[f"store/{d}"] = path
    return out


def kernel():
    if run("git", "status", "--porcelain", cwd=ROOT).strip():
        print("note: there are changes that are not committed, and the sources are those of the last commit", file=sys.stderr)
    packages, version = alpine_packages(), setting("build-linux.sh", "KVER")
    alpine = alpine_sources(packages)
    linux = f"linux-{version}.tar.xz"
    if file_hash(os.path.join(LINUX, linux)) != setting("build-linux.sh", "KSHA256"):
        sys.exit(f"{linux} is not the one the kernel is built from")

    texts = {f"licenses/linux/{n}": b for n, b in license_texts(os.path.join(LINUX, linux)).items()}
    for n in ("preferred/GPL-2.0", "exceptions/Linux-syscall-note"):
        texts[f"licenses/linux/{os.path.basename(n)}"] = os.path.join(LINUX, "src/LICENSES", n)
    for name in sorted(os.listdir(os.path.join(alpine, "main"))):
        here = os.path.join(alpine, "main", name)
        for file in sorted(os.listdir(here)):
            if re.search(r"\.tar\.\w+$", file):
                texts.update({f"licenses/{name}/{n}": b for n, b in license_texts(os.path.join(here, file)).items()})
    for name in ("busybox", "musl", "apk-tools", "openssl", "zlib", "pax-utils", "linux"):
        if not any(t.startswith(f"licenses/{name}/") for t in texts):
            sys.exit(f"no license text found for {name}")

    commit = run("git", "rev-parse", "HEAD", cwd=ROOT, text=True).strip()
    table = "".join(f"{p['P']} {p['V']}: {p['L']}\n" for p in packages)
    source = KERNEL.replace(".tar.gz", "-source.tar")
    about = f"""Subimago {VERSION}: the Linux kernel and the base layers

Image                  Linux {version}, GPL-2.0-only
initramfs-9p.cpio.gz   busybox and musl of Alpine, and Subimago's agent (MIT or Apache-2.0)
store/                 the base layers alpine and hello, made of these packages of Alpine Linux:

{table}
Each keeps its own license. The texts that come with their sources are in licenses/, and that of MPL-2.0 is at
https://mozilla.org/MPL/2.0/. The complete source of all of it, with the configuration and
the scripts that build it, is in {source}, where this archive was downloaded from.
"""
    pack(KERNEL, {
        "README.txt": about.encode(),
        "Image": os.path.join(LINUX, "Image"),
        "initramfs-9p.cpio.gz": os.path.join(LINUX, "initramfs-9p.cpio.gz"),
        **store_files(), **own_licenses(), **texts,
        **rust_licenses("subimago-agent", "aarch64-unknown-linux-musl"),
    })
    pack(source, {
        "README.txt": f"""The source of {KERNEL}

linux/       Linux {version} as released, and config, the configuration it was built with
alpine/      for each package of Alpine Linux in the base layers: its recipe (APKBUILD), its patches and its source
subimago/    Subimago at {commit}, with the scripts that build all of it:
             scripts/build-rootfs.sh, scripts/build-linux.sh and scripts/build-layer.sh (`make linux layer`)

To build the kernel from this archive instead of downloading its source, put linux/{linux} in image/cache/linux
of Subimago's folder first. A package of Alpine is built with `abuild` in its folder, on Alpine Linux.
""".encode(),
        f"linux/{linux}": os.path.join(LINUX, linux),
        "linux/config": os.path.join(LINUX, "build/.config"),
        "subimago/subimago.tar": run("git", "archive", "--prefix=subimago/", "HEAD", cwd=ROOT),
        **tree(os.path.join(alpine, "main"), "alpine"),
    })


def programs(target, built="target/downloads", faster={}):
    system = {t: s for s, t in TARGETS.items()}.get(target) or sys.exit(f"no download is made for {target}")
    archive = os.path.join(OUT, KERNEL)
    if not os.path.exists(archive):
        sys.exit(f"{archive} is not here: run `build-downloads.py kernel` first")
    env = {**os.environ, **faster, "SUBIMAGO_KERNEL_SHA256": file_hash(archive)}
    flags = ["-C strip=symbols", f"--remap-path-prefix={ROOT}=/subimago", f"--remap-path-prefix={os.path.expanduser('~')}=/home"]
    if "linux-musl" in target:  # Rust brings all it takes, and the program runs on any Linux
        flags += ["-C linker=rust-lld", "-C link-self-contained=yes", "-C target-feature=+crt-static"]
    env["RUSTFLAGS"] = " ".join(flags)
    built = os.path.join(ROOT, built)
    musl = {}
    if "linux-musl" in target:
        with tarfile.open(archive) as tar:  # the same C library is in the programs
            for m in tar:
                if "/licenses/musl/" in m.name:
                    musl["licenses/musl/" + os.path.basename(m.name)] = tar.extractfile(m).read()
    for program, folder in PROGRAMS.items():
        package = f"subimago-{folder}"
        subprocess.run(["cargo", "build", "--locked", "--release", "-p", package, "--target", target, "--target-dir", built], check=True, cwd=ROOT, env=env)
        if "apple" in target:  # a Mac with an ARM processor does not start a program that is not signed
            run("codesign", "--verify", os.path.join(built, target, "release", program))
        pack(f"{program}-{VERSION}-{system}.tar.gz", {
            program: os.path.join(built, target, "release", program), **own_licenses(), **rust_licenses(package, target), **musl,
        })


def finish(systems=TARGETS, source=[KERNEL.replace(".tar.gz", "-source.tar")]):
    names = [KERNEL, *source, *(f"{p}-{VERSION}-{s}.tar.gz" for p in PROGRAMS for s in systems)]
    missing = [n for n in names if not os.path.exists(os.path.join(OUT, n))]
    if missing:
        sys.exit("missing: " + ", ".join(missing))
    sums = [f"{file_hash(os.path.join(OUT, n))}  {n}" for n in names]
    script = read(ROOT, "scripts/install.sh").replace("@VERSION@", VERSION).replace("@SUMS@", "\n".join(sums))
    with open(os.path.join(OUT, "install.sh"), "w") as f:
        f.write(script)
    shutil.copyfile(os.path.join(ROOT, "scripts/uninstall.sh"), os.path.join(OUT, "uninstall.sh"))
    sums += [f"{file_hash(os.path.join(OUT, n))}  {n}" for n in ("install.sh", "uninstall.sh")]
    with open(os.path.join(OUT, "SHA256SUMS"), "w") as f:
        f.write("\n".join(sums) + "\n")
    print("\n".join(sums))


def test():
    global OUT
    OUT = os.path.join(ROOT, "image/cache/test-downloads")
    shutil.rmtree(OUT, ignore_errors=True)
    system = {"Linux": "linux", "Darwin": "macos"}[platform.system()] + "-" + {"arm64": "aarch64"}.get(platform.machine(), platform.machine())
    pack(KERNEL, {**{n: os.path.join(LINUX, n) for n in ("Image", "initramfs-9p.cpio.gz")}, **store_files(), **{f"licenses/{n}": f for n, f in own_licenses().items()}})
    programs(TARGETS[system], "target/test-downloads", {"CARGO_PROFILE_RELEASE_LTO": "false", "CARGO_PROFILE_RELEASE_CODEGEN_UNITS": "16"})
    finish([system], [])


if __name__ == "__main__":
    match sys.argv[1:]:
        case ["kernel"]:
            kernel()
        case ["programs", target]:
            programs(target)
        case ["finish"]:
            finish()
        case ["test"]:
            test()
        case _:
            sys.exit(__doc__)
