#!/usr/bin/env python3
"""Pack the programs and the SDK for download, into image/cache/downloads/vVERSION. .github/workflows/downloads.yml runs this. What runs in the machine
is packed by kernel-and-bases/pack.py, and has versions of its own.

  build-downloads.py programs TARGET   the command line and subimago-server for a Rust target (needs `kernel-and-bases/pack.py fetch`)
  build-downloads.py sdk               the SDK for web apps, with its wasm modules (needs Rust's rust-src)
  build-downloads.py finish            the installer, the uninstaller and SHA256SUMS, when everything else is here
  build-downloads.py test              the same for this machine only and to be tried, not given to anyone, with the kernel and bases
                                       that `make linux layer` built, without their source and licenses. In image/cache/test-downloads

The same input gives the same archives, whoever builds them and when.
"""
import os, platform, re, shutil, subprocess, sys, tarfile

sys.path.insert(0, os.path.join(os.path.dirname(os.path.dirname(os.path.abspath(__file__))), "kernel-and-bases"))
import pack as parts
from manifest import MANIFEST
from packing import ROOT, file_hash, own_licenses, pack, read, run, rust_licenses, write_sums

OUT = parts.OUT
# What the installer offers: what `uname` says, and the Rust target.
TARGETS = {
    "linux-x86_64": "x86_64-unknown-linux-musl",
    "linux-aarch64": "aarch64-unknown-linux-musl",
    "macos-x86_64": "x86_64-apple-darwin",
    "macos-aarch64": "aarch64-apple-darwin",
}


# Where it was built is nobody's business, and would make the archives differ.
NO_PATHS = [f"--remap-path-prefix={ROOT}=/subimago", f"--remap-path-prefix={os.path.expanduser('~')}=/home"]

# What has a download of its own for each system: the program, and its folder in crates/. They share one version.
PROGRAMS = {"subimago": "cli", "subimago-server": "server"}
VERSIONS = {p: re.search(r'^version = "(.+)"$', read(ROOT, "crates", d, "Cargo.toml"), re.M)[1] for p, d in PROGRAMS.items()}
VERSION = VERSIONS["subimago"]
if set(VERSIONS.values()) != {VERSION}:
    sys.exit(f"the programs must have the same version: {VERSIONS}")
TAG = f"v{VERSION}"
SDK = f"subimago-sdk-{VERSION}.tar.gz"  # the same for every system


def programs(target, built="target/downloads", faster={}):
    system = {t: s for s, t in TARGETS.items()}.get(target) or sys.exit(f"no download is made for {target}")
    archive = os.path.join(OUT, parts.RELEASE, parts.archive_name("alpine"))
    if not os.path.exists(archive):
        sys.exit(f"{archive} is not here: run `kernel-and-bases/pack.py fetch` first")
    env = {**os.environ, **faster}
    flags = ["-C strip=symbols", *NO_PATHS]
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
        if target == "aarch64-apple-darwin":  # such a Mac does not start a program that is not signed
            run("codesign", "--verify", os.path.join(built, target, "release", program))
        pack(os.path.join(OUT, TAG), f"{program}-{VERSION}-{system}.tar.gz", {
            program: os.path.join(built, target, "release", program), **own_licenses(), **rust_licenses(package, target), **musl,
        })


def sdk(env={}):
    folder = os.path.join(ROOT, "sdk")
    modules = [os.path.join(folder, f"subimago{kind}.wasm") for kind in ("", "64", "-mt", "-mt64")]
    for m in modules:  # `make web` goes on without those it cannot build, and an old one must not pass for new
        if os.path.exists(m):
            os.remove(m)
    subprocess.run(["make", "web", "CARGO=cargo --locked"], check=True, cwd=ROOT, env={**os.environ, **env})
    missing = [os.path.basename(m) for m in modules if not os.path.exists(m)]
    if missing:
        sys.exit("not built: " + ", ".join(missing))
    pack(os.path.join(OUT, TAG), SDK, {
        **{n: os.path.join(folder, n) for n in os.listdir(folder) if n.endswith((".js", ".wasm"))},
        **own_licenses(), **rust_licenses("subimago-web", "wasm32-unknown-unknown"),
    })


def finish(systems=TARGETS):
    out = os.path.join(OUT, TAG)
    programs = [f"{p}-{VERSION}-{s}.tar.gz" for p in PROGRAMS for s in systems]
    names = [*programs, SDK]
    missing = [n for n in names if not os.path.exists(os.path.join(out, n))]
    if missing:
        sys.exit("missing: " + ", ".join(missing))
    sums = "\n".join(f"{file_hash(os.path.join(out, n))}  {n}" for n in programs)
    script = read(ROOT, "scripts/install.sh").replace("@VERSION@", VERSION).replace("@SUMS@", sums)
    with open(os.path.join(out, "install.sh"), "w") as f:
        f.write(script)
    shutil.copyfile(os.path.join(ROOT, "scripts/uninstall.sh"), os.path.join(out, "uninstall.sh"))
    print("\n".join(write_sums(out, [*names, "install.sh", "uninstall.sh"])))


def test():
    global OUT
    OUT = os.path.join(ROOT, "image/cache/test-downloads")
    shutil.rmtree(OUT, ignore_errors=True)
    manifest = ""
    out = os.path.join(OUT, parts.RELEASE)
    for name, about in MANIFEST.items():
        archive = parts.archive_name(name)
        pack(out, archive, {**parts.contents(name), **{f"licenses/{n}": f for n, f in own_licenses().items()}})
        write_sums(out, [archive], parts.sums_name(name))
        manifest += f'[{name}]\nversion = "{about["version"]}"\narchive = "{file_hash(os.path.join(out, archive))}"\n'
    # The command line is built with the checksums of these, as a released one is with those of the published ones.
    path = os.path.join(OUT, "manifest.toml")
    with open(path, "w") as f:
        f.write(manifest)
    system = {"Linux": "linux", "Darwin": "macos"}[platform.system()] + "-" + {"arm64": "aarch64"}.get(platform.machine(), platform.machine())
    programs(TARGETS[system], "target/test-downloads", {"SUBIMAGO_MANIFEST": path, "CARGO_PROFILE_RELEASE_LTO": "false", "CARGO_PROFILE_RELEASE_CODEGEN_UNITS": "16"})
    sdk()
    finish([system])


if __name__ == "__main__":
    match sys.argv[1:]:
        case ["programs", target]:
            programs(target)
        case ["sdk"]:
            sdk({"RUSTFLAGS": " ".join(NO_PATHS)})
        case ["finish"]:
            finish()
        case ["test"]:
            test()
        case _:
            sys.exit(__doc__)
