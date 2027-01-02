# Kernel and bases

What runs in the machine and is not made in a project: the kernel, and the bases that layers are made on. Each has a folder and a
version of its own, so a new version of Subimago needs no new kernel, and layers stay valid when their base did not change.

| | Built by | Is |
|---|---|---|
| [`kernel/`](kernel) | `build.sh`, `initramfs.sh` | Linux with the configuration `config`, and the initramfs that mounts the layers (`init`) and starts the agent (`crates/agent`) |
| [`alpine/`](alpine) | `rootfs.sh`, `build.sh` | Alpine Linux and what is in `files/` |
| [`hello/`](hello) | `build.sh` | only a shell |

[`manifest.toml`](manifest.toml) says which version of each there is, what it is built from, and the checksum of what was published. The scripts, the
workflows and the command line all read it.

```mermaid
flowchart LR
  manifest["manifest.toml"] -- "kernel-and-bases.yml, by hand" --> parts["GitHub release kernel-and-bases:<br>all versions of each"]
  manifest -- "versions and checksums" --> programs["tag v0.1.0"] -- "downloads.yml" --> cli["GitHub release Subimago 0.1.0"]
  parts -- "subimago run alpine" --> project["a project, and its subimago.lock"]
```

To build all of them for this computer, into `image/cache/linux`, run `make linux layer`. A folder's scripts can also be run on their own.

`make linux` also makes `initramfs.cpio.gz`, which has all of Alpine in memory and no layers. Only `make boot` and some tests use it: they boot without the
filesystem, so that a failure points at the processor.

## A new version

1. Change what you want to, give it a new `version` in `manifest.toml` and take out its `archive`. A change of our own files counts from the
   version that is there: `3.25.1`, then `3.25.1-2`. Merge that.
2. Build and publish it, and nothing else:

   ```sh
   gh workflow run kernel-and-bases.yml -f name=alpine
   ```

   This adds its files to the release [`kernel-and-bases`](https://github.com/ghhwer/subimago/releases/tag/kernel-and-bases), next to the older versions.
   There is no draft, but nobody gets it yet who does not ask for that version. To only try the build, run it on another branch with `--ref`.
3. Put its checksum in `manifest.toml` as `archive`. The workflow's summary has the line.

The next version of Subimago gives it to new projects. `downloads.yml` stops if what the manifest names is not published, or is not the one with that checksum.
Projects that exist stay on what their `subimago.lock` says, until `subimago sync --upgrade`.

Never replace or delete a file of that release: projects have its checksum in their lock file.

The workflow only adds to the release, and stops if there is none. It exists here; a fork makes its own, once:

```sh
gh release create kernel-and-bases --repo OWNER/subimago --target main --latest=false --title "Kernel and bases" \
  --notes "The kernel and the bases of Subimago, in all their versions. The source of each is in the file that ends in -source.tar."
```

**What belongs together:** `hello` and the kernel's initramfs take busybox and musl from `alpine`, so they change with it. The initramfs also has the
agent: if an old and a new one cannot talk (`VERSION` in `crates/agent/src/proto.rs`), the kernel needs a new version before Subimago is released.
