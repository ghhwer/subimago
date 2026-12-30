#!/usr/bin/env python3
"""Pack the kernel or a base for download: what `make linux layer` built of it, with its licenses, and an archive with the source of all that is in it.

  pack.py NAME      into image/cache/downloads/kernel-and-bases, with a file with the checksums. .github/workflows/kernel-and-bases.yml runs this
  pack.py fetch     get the published archives that manifest.toml names into that folder, and check that they are those

The same input gives the same archives, whoever builds them and when.
"""
import io, os, re, shutil, sys, tarfile, tempfile, urllib.request

sys.path.insert(0, os.path.join(os.path.dirname(os.path.dirname(os.path.abspath(__file__))), "scripts"))
from manifest import MANIFEST
from packing import LICENSE_FILE, ROOT, file_hash, own_licenses, pack, read, run, rust_licenses, write_sums

LINUX = os.path.join(ROOT, "image/cache/linux")
OUT = os.path.join(ROOT, "image/cache/downloads")
SOURCES = os.path.join(ROOT, "image/cache/sources")
RELEASE = "kernel-and-bases"  # the one release on GitHub that has all of them, and a folder in OUT
PUBLISHED = f"https://github.com/ghhwer/subimago/releases/download/{RELEASE}"
APORTS = "https://github.com/alpinelinux/aports"
DISTFILES = "https://distfiles.alpinelinux.org/distfiles"
# Of the packages in Alpine's archive, those that each has. None: all.
BUSYBOX = {"busybox", "busybox-binsh", "musl"}
PACKAGES = {"kernel": BUSYBOX, "alpine": None, "hello": BUSYBOX}
# These have license files in their sources. Others only name their license.
WITH_TEXTS = {"busybox", "musl", "apk-tools", "openssl", "zlib", "pax-utils"}


def archive_name(name):
    return f"subimago-{name}-{MANIFEST[name]['version']}.tar.gz"


def sums_name(name):
    return archive_name(name).replace(".tar.gz", ".sha256")


def tree(top, prefix):
    """{prefix/relative path: path} for every file under `top`."""
    out = {}
    for d, _, names in os.walk(top):
        for n in names:
            path = os.path.join(d, n)
            out[f"{prefix}/{os.path.relpath(path, top)}"] = path
    return out


def alpine_packages(name):
    """The packages of Alpine in the kernel's initramfs or a base: [{P: name, V: version, L: license, o: source package, c: commit of its recipe}]."""
    out = []
    for block in read(LINUX, "rootfs/lib/apk/db/installed").split("\n\n"):
        fields = dict(l.split(":", 1) for l in block.splitlines() if l[1:2] == ":" and l[0] in "PVLoc")
        if fields:
            out.append(fields)
    return [p for p in out if PACKAGES[name] is None or p["P"] in PACKAGES[name]]


def alpine_sources(packages):
    """Fetch the recipe, patches and source files of each package, as it was built. Returns the folder.

    A package names the commit of its recipe, and the recipe the sha512 of every file it uses, so all of it is the
    exact source of what the pinned Alpine archive holds."""
    top = os.path.join(SOURCES, "alpine")
    shutil.rmtree(top, ignore_errors=True)
    os.makedirs(top)
    release = "v" + re.search(r"/v([0-9.]+)/", MANIFEST["alpine"]["source"])[1]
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


def base_files(base):
    """A base and all it refers to, as they are in a store."""
    store = os.path.join(LINUX, "store")
    name = os.path.join(store, "names", base + ".digest")
    digest = read(name).strip()
    out = {f"store/names/{base}.digest": name}
    for d in {digest, *re.findall(r"\b([0-9a-f]{64}):[0-9]+", read(store, digest))}:
        path = os.path.join(store, d)
        if file_hash(path) != d:
            sys.exit(f"{path} is damaged")
        out[f"store/{d}"] = path
    return out


def contents(name):
    if name == "kernel":
        return {n: os.path.join(LINUX, n) for n in ("Image", "initramfs-9p.cpio.gz")}
    return base_files(name)


def linux_source():
    path = os.path.join(LINUX, os.path.basename(MANIFEST["kernel"]["source"]))
    if file_hash(path) != MANIFEST["kernel"]["source_sha256"]:
        sys.exit(f"{path} is not the one the kernel is built from")
    return path


def pack_one(name):
    if run("git", "status", "--porcelain", cwd=ROOT).strip():
        print("note: there are changes that are not committed, and the sources are those of the last commit", file=sys.stderr)
    out, archive = os.path.join(OUT, RELEASE), archive_name(name)
    source = archive.replace(".tar.gz", "-source.tar")
    packages = alpine_packages(name)
    alpine = alpine_sources(packages)
    texts, linux = {}, {}
    for package in sorted(os.listdir(os.path.join(alpine, "main"))):
        here = os.path.join(alpine, "main", package)
        for file in sorted(os.listdir(here)):
            if re.search(r"\.tar\.\w+$", file):
                texts.update({f"licenses/{package}/{n}": b for n, b in license_texts(os.path.join(here, file)).items()})
    wanted = {p["o"] for p in packages} & WITH_TEXTS
    if name == "kernel":
        path = linux_source()
        wanted.add("linux")
        texts.update({f"licenses/linux/{n}": b for n, b in license_texts(path).items()})
        for n in ("preferred/GPL-2.0", "exceptions/Linux-syscall-note"):
            texts[f"licenses/linux/{os.path.basename(n)}"] = os.path.join(LINUX, "src/LICENSES", n)
        texts.update(rust_licenses("subimago-agent", "aarch64-unknown-linux-musl"))
        linux = {f"linux/{os.path.basename(path)}": path, "linux/config": os.path.join(LINUX, "build/.config")}
    for package in wanted:
        if not any(t.startswith(f"licenses/{package}/") for t in texts):
            sys.exit(f"no license text found for {package}")

    commit = run("git", "rev-parse", "HEAD", cwd=ROOT, text=True).strip()
    table = "".join(f"{p['P']} {p['V']}: {p['L']}\n" for p in packages)
    kernel = "Image is Linux, GPL-2.0-only. The initramfs has Subimago's agent too, MIT or Apache-2.0.\n" if linux else ""
    pack(out, archive, {
        "README.txt": f"""{name} {MANIFEST[name]['version']}, for Subimago
{MANIFEST[name]['about']}

{kernel}Of Alpine Linux, these packages are in it:

{table}
Each keeps its own license. The texts that come with their sources are in licenses/, and that of MPL-2.0 is at
https://mozilla.org/MPL/2.0/. The complete source of all of it, with the configuration and
the scripts that build it, is in {source}, where this archive was downloaded from.
""".encode(),
        **contents(name), **own_licenses(), **texts,
    })
    pack(out, source, {
        "README.txt": f"""The source of {archive}

{"linux/       Linux as released, and config, the configuration it was built with" + chr(10) if linux else ""}alpine/      for each package of Alpine Linux in it: its recipe (APKBUILD), its patches and its source
subimago/    Subimago at {commit}, with the scripts that build all of it, in kernel-and-bases/

To build with what is here instead of downloading it, put the files of linux/ in image/cache/linux of Subimago's folder first.
A package of Alpine is built with `abuild` in its folder, on Alpine Linux.
""".encode(),
        "subimago/subimago.tar": run("git", "archive", "--prefix=subimago/", "HEAD", cwd=ROOT),
        **linux, **tree(os.path.join(alpine, "main"), "alpine"),
    })
    write_sums(out, [archive, source], sums_name(name))


def fetch():
    """No Subimago is released with a kernel or a base that nobody can download."""
    for name, about in MANIFEST.items():
        archive = archive_name(name)
        want, path = about.get("archive"), os.path.join(OUT, RELEASE, archive)
        if not want:
            sys.exit(f"{name} has no `archive` in kernel-and-bases/manifest.toml: publish it first, see kernel-and-bases/README.md")
        if not os.path.exists(path):
            os.makedirs(os.path.dirname(path), exist_ok=True)
            url = f"{PUBLISHED}/{archive}"
            try:
                with urllib.request.urlopen(url, timeout=60) as r, open(path + ".tmp", "wb") as f:
                    shutil.copyfileobj(r, f)
            except OSError as e:
                sys.exit(f"{url}: {e}. Is it published?")
            os.replace(path + ".tmp", path)
        if file_hash(path) != want:
            sys.exit(f"{path} is {file_hash(path)}, and kernel-and-bases/manifest.toml says {want}")
        print(f"{want}  {archive}")


if __name__ == "__main__":
    match sys.argv[1:]:
        case ["fetch"]:
            fetch()
        case [name] if name in MANIFEST:
            pack_one(name)
        case _:
            sys.exit(__doc__)
