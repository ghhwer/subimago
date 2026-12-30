# Images

What runs in the machine and is not made in a project: the kernel, and the bases that layers are made on. Each has a folder, a version and a
download of its own, so a new version of Subimago needs no new kernel, and layers stay valid when their base did not change.

| | Built by | Is |
|---|---|---|
| [`kernel/`](kernel) | `build.sh`, `initramfs.sh` | Linux with the configuration `config`, and the initramfs that mounts the layers (`init`) and starts the agent (`crates/agent`) |
| [`alpine/`](alpine) | `rootfs.sh`, `build.sh` | Alpine Linux and what is in `files/` |
| [`hello/`](hello) | `build.sh` | only a shell |

[`manifest.toml`](manifest.toml) says which version of each there is, what it is built from, and the checksum of what was published. The scripts, the
workflows and the command line all read it.

```mermaid
flowchart LR
  manifest["manifest.toml"] --> tag["tag alpine-3.25.1"] -- "images.yml" --> image["GitHub: alpine 3.25.1"]
  manifest -- "versions and checksums" --> programs["tag v0.1.0"] -- "downloads.yml" --> cli["GitHub: Subimago 0.1.0"]
  image -- "subimago run alpine" --> project["a project, and its subimago.lock"]
```

To build all of them for this computer, into `cache/linux`, run `make linux layer`. A folder's scripts can also be run on their own.

## A new version

1. Change what you want to, give the image a new `version` in `manifest.toml` and take out its `archive`. A change of our own files counts from the
   version that is there: `3.25.1`, then `3.25.1-2`. Merge that.
2. Push the tag, which is the image and its version:

   ```sh
   git tag alpine-3.25.1-2 && git push origin alpine-3.25.1-2
   ```

   `images.yml` builds that image and nothing else, and makes a draft on GitHub.
3. Publish the draft. It must not become the latest release, because `install.sh` is found there:

   ```sh
   gh release edit alpine-3.25.1-2 --draft=false --latest=false
   ```

4. Put its checksum in `manifest.toml` as `archive`. The workflow's summary has the line.

The next version of Subimago gives it to new projects. `downloads.yml` stops if an image in the manifest is not published, or is not the one with that checksum.
Projects that exist stay on what their `subimago.lock` says, until `subimago sync --upgrade`.

**What belongs together:** `hello` and the kernel's initramfs take busybox and musl from `alpine`, so they change with it. The initramfs also has the
agent: if an old and a new one cannot talk (`VERSION` in `crates/agent/src/proto.rs`), the kernel needs a new version before Subimago is released.
