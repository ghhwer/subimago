# Subimago storage

Layered, content-addressed guest filesystem.

## Status

Implemented (`crates/vfs`, `crates/machine/src/virtio.rs`):

- Manifest format, SHA-256 digests, `built_on`, reserved `sealed`; strict validation
  of every manifest at mount (sorted/canonical, path rules, caps, no device nodes,
  setuid/setgid stripped, digest-verified blobs and chunks).
- Stack mount (base + up to 8 layers) with whiteouts and opaque dirs, flattened into
  one inode tree; copy-up on first write; quotas (`ENOSPC`/`EFBIG`); read-only
  subtrees (`mark_readonly`, `EROFS`).
- `commit`: diff against what was mounted, chunk (64 KiB) and store, emit a layer;
  restore is the same stack plus the new digest. Verified end to end in a booted guest.
- 9P2000.L server and virtio-mmio v2 transport; dev store as a directory
  (`subimago layer build`, `run --state --base --layer --commit`).
- **Loading ahead.** On its own, lazy streaming costs a round trip for almost every file a program opens. So the
  page's worker also downloads the rest of the stack in the background, 2 MiB to a request (`POST
  /blobs/get`, hashed on arrival like any chunk). At 0.37 s a request, importing five Python modules took 10 s
  with it, and had not finished after 80 s without. *Load files: as needed* turns it off, for less memory and traffic.
- **Writable space** is a quota (`Quota`): 256 MiB, 1 GiB for a build. `--disk MiB` in the CLI, *writable disk*
  in the page. `df` in the guest shows it, and writing beyond it fails with "No space left on device".
- **Lazy streaming.** Only manifests are needed to boot. A read (or copy-up) that needs a
  chunk the store lacks parks the 9p request untouched, the machine stops with
  `Stop::Fetch`, the host fetches `Machine::fs_wanted()` (the chunks, plus 3 of readahead)
  into the store and calls `fs_resume()`, and the request re-runs from scratch. Safe
  because every operation reads before it mutates. A chunk the host gives up on
  (`fs_fail`) becomes `EIO`; a tampered blob never matches its digest, so it is rejected
  the same way. Booting to a shell and a few commands touched 25 of 189 chunks.
- **Stack validity** (`vfs::check`): a layer is usable only if its
  manifest is present, hashes to its digest, passes every manifest rule, merges onto the layers
  below it, **and every layer below it is usable**. The first bad layer blocks everything above
  it. The command line checks this before it pushes a release, and the server before it accepts one. `built_on` mismatches stay
  advisory in the emulator, and are refused in a release.
- **Releases** (`crates/store/src/release.rs`, which describes the format): a small text that pins the kernel, the initramfs and a stack by digest,
  with a name, a version, the user's folders and the secrets it needs. It is all that `subimago push`, `subimago-server` and the SDK have in common.
- **`subimago-server`** (`crates/server/src/releases.rs`, which lists the requests) keeps releases and, by digest, the files they refer to. A push asks what is
  lacking, sends that, and sends the release last: it is accepted only when every file is there, has the right digest and is on the
  disk. Anyone may read. A request costs a round trip whatever its size, and a layer is mostly small
  files, so the page asks for 2 MiB at a time, four at once (`sdk/transfer.js`).
- **Deleting layers** (`subimago layer remove`, `crates/store`): removes the manifest and the
  chunks no other layer refers to. Base layers (named `alpine` and
  `hello`, or such a name with a version) are refused, and so is a layer others were built on. If any remaining manifest is damaged, or a base is missing, chunks are kept.
  `make layer` adds to the store and never empties it.
- **Names**: a name is a file `names/NAME.digest` in the store and points to one
  layer; giving it to another moves it, and deleting the layer removes it. The digest is still what is verified and booted.
- **Unused data** (`subimago layer prune`): blobs no manifest refers to, left by a build that did not
  finish. Kept: anything written in the last ten minutes, since its manifest may still be on its way, and everything
  while a manifest is damaged or a base is missing.
- **Base layers**: Alpine, and a busybox-only "hello" base ([`kernel-and-bases/`](../kernel-and-bases)).
- **Releases kept in the browser** (`sdk/local.js`): `release.keep()` keeps a copy of all a release refers to in IndexedDB. The SDK and its worker look
  there before they ask the server, and check the digest either way, so a damaged copy only costs a download. An interrupted
  copy resumes where it was, and what two releases share is there once. Nothing is kept unless asked for, and it is no offline mode: which release a name stands
  for still comes from the server.

- **Template layers**: a public layer can hold files with placeholders that whoever mounts it fills in;
  the values never reach the store. See "Template layers".

Not yet (deliberately):

- Sealed layers/encryption, squash, hosted store, OCI import, persisting an
  uncommitted upper.
- Hard links are kept in a live session but a commit stores them as separate files
  (content dedupes through chunks).
- When the guest needs data that is not there yet, the whole machine pauses for the fetch (deterministic, but
  it cannot run other work meanwhile). Fetched chunks stay in memory.

The mount is `cache=loose,ignoreqv,sync` (`kernel-and-bases/kernel/init`; `make layer` applies a change to it). Our 9p
server gives every file version 0, which Linux takes for "do not cache", so without `ignoreqv` the guest keeps
no file data and reads and writes a page at a time: 100 MB written took 26,028 requests, now 624. `sync` sends
writes to the host at once, still in large pieces. Without it a commit can miss what was just written, and a full
disk goes unreported: `dd` succeeded and the data was gone.

Boot-path note: `cache=loose` works for executables (mmap) and is safe because only
the guest writes the filesystem; the host changes it only by committing a layer.

## Goals

- Immutable base layer; everything else is a stack of diffs on top.
- A client selects a stack by naming a few layer hashes (2-4 typical): "base +
  python + my logged-in tools".
- A session can commit its changes as a new layer and restore it later.
- Constraints on the filesystem are enforced by the emulator, never by the
  guest.

## Shape

```
guest ── plain 9p mount ──► VFS (in subimago.wasm)
                              ├─ upper   (writable, per instance, in memory)
                              ├─ layer N (ro)
                              ├─ …
                              └─ base    (ro)
                                   ▲ chunks, verified by digest
                         ┌─────────┴──────────┐
                         │ layer store (HTTP) │  untrusted blob service
                         └────────────────────┘
```

The union lives in our Rust VFS, not in guest overlayfs. The guest sees one
ordinary filesystem, so nothing in it can bypass the policy, and the upper
layer is a host-visible data structure we can diff and commit.

## Layer model

```
Layer    { manifest digest, built_on: Option<stack_id>, sealed: bool, entries }
Entry    = Dir | File{size, mode, chunks:[(digest, len)]} | Symlink
         | Whiteout | OpaqueDir          (OCI `.wh.` semantics)
Stack    = base + [h1..hn] (ro) + upper (rw)
stack_id = H(base, h1, …, hn)            order is part of the identity
```

- Lookup walks top to bottom. A whiteout hides everything below it; an opaque
  dir hides lower contents of that dir.
- Read-only layers are flattened into a single path index at mount time;
  only the upper layer is mutable. Cache the index by `stack_id`.
- Writing to a lower file copies it up into the upper layer.
- File content is chunked and fetched lazily, so the page only downloads what
  the guest touches. Chunks are shared across layers and instances.
- Chunk boundaries are the writer's choice: the manifest lists explicit
  `(digest, len)` pairs, so readers never assume a strategy. v1 writes
  fixed-size chunks (small files are a single chunk); content-defined chunking
  can be added later per layer without a format change.
- Layer count is capped (4-8) so lookup cost stays bounded.

## Composition

Layers are mixins, not a strict chain: a client picks them independently.
`built_on` records the stack a layer was committed against. To the emulator it is advisory:
a mismatch warns, it does not fail the mount (a release is stricter, see above), because a layer built on
`base+python` may be harmless on `base+node`, or not (package db drift). A
layer may opt into strict mode and require its exact `built_on`.

## Commit

1. The upper layer holds creates, modifications and whiteouts since mount.
2. Serialize it: chunk, hash chunks, build the manifest, hash the manifest.
3. Upload only chunks the store does not already have, then the manifest.
4. The new manifest digest is the new layer. The client appends it to its
   list, or re-commits to replace the previous top layer (squash).

Restore is the same stack with the new digest included.

## Layer store

A server-side, content-addressed blob service. Deliberately dumb, same trust
posture as the relay (docs/RELAY.md): untrusted infrastructure.

- `GET /blob/<digest>`, `PUT /blob/<digest>` (server recomputes and rejects a
  mismatch), `HEAD` for "do you have it" before upload.
- No semantics in the server: it never parses manifests. (The dev server reads chunk references in
  one case, to delete a layer.)
- The WASM verifies every chunk and manifest against its digest. A hostile
  store can withhold data but cannot change it.
- Dev store: a directory on disk behind the same API.

## Constraints

Enforced in the VFS, returned to the guest as errno:

- **Immutable base.** The base is never written. Writes copy up; chosen
  subtrees can be marked never-writable (`EROFS`).
- **Client layers are untrusted input.** Validate at mount: reject malformed
  entries and digest mismatches; strip or reject device nodes and, by policy,
  setuid/setgid; cap total size, entry count, path depth and name length.
  Symlinks and `..` are guest-side data and never resolve to host paths.
- **Upper-layer limits.** Byte and inode quota (`ENOSPC`), max file size.

## Public and sealed layers

Layers can contain credentials ("keys logged in"). A digest is not access
control, so layers come in two kinds:

- **Public**: plain, deduplicated, shareable (base, python, node).
- **Sealed**: private to a client. Encrypted client-side; the store holds only
  ciphertext.

Deferred: encryption. v1 ships public layers only, but the manifest reserves
`sealed` and an `encryption` field so adding it later is not a format change.
Until it lands, do not commit credentials into a layer on a shared store; use a template layer.

## Template layers

A program in a layer may need a key. The layer then carries the file with a placeholder, and the client
supplies the value at mount, with no server involved:

```
subimago-layer 1
built_on -
sealed 0
P API_KEY                                    a parameter: mounting needs a value for it
T etc/app.conf 600 0 0 0 26 <digest>:26      a file whose text has {{subimago:API_KEY}} in it
```

- **Format.** `P` lines come before the entries, sorted. A `T` entry is an `F` entry whose chunks are the
  unfilled text (at most 1 MiB). The header stays `subimago-layer 1`: a layer without templates keeps its
  digest, the store server keeps finding manifests and chunk references, and a reader that does not know
  `P` and `T` refuses the layer.
- **Filling in** is one plain substitution: no conditions, no escaping (a value that goes into JSON or a
  shell script must already fit there), and a value that looks like a placeholder is left alone. It
  happens at mount, because the file's size depends on it, so the chunks of templates must be in the store
  by then, even a lazy one. A missing value, a value nobody asked for, and a placeholder the layer does
  not declare all fail the mount.
- **The filled-in file exists in memory only.** `stack_id` covers the template, so the same stack, and
  layers built on it, work with any key.
- **Commit** is refused (`EPERM`, with the list of files) before anything is written if a file that came
  from a template was changed, moved, linked or replaced, or if a changed file, symlink or name contains a
  value of 8 bytes or more as it is. Deleting the file is fine. This catches accidents, not intent: a guest
  can encode a value, and then nothing recognises it.
- **The guest can read the values**, and so can every program in the stack. Give keys only to layers you
  trust, and limit the network (`--net-allow-ports`) if the guest has one.

- **In the page** the values are called *secrets*. Fields for them appear above the boot button when the chosen
  release asks for any. A typed value stays in the page's memory unless it is saved. A saved one (*Save* next to
  the field, or the *Secrets* view, which also lists and deletes them) is kept in this browser's IndexedDB; a typed
  value goes before it. None of them is in localStorage or in any request.
  - A value belongs to one release of one server: the server's address and the release's name, not its version, so
    an upgrade keeps it. Another release that asks for the same name, or the same release name on another server,
    does not get it, typed or saved. Whoever can push to that name on that server can publish a version that reads it.
  - Values saved by an earlier version of the page are by name only. No release gets one until the user presses
    *Use the one saved by name* next to its field, which saves it for that release.
  - In the SDK: `savedSecrets(release)` is what a release may be given, `savedSecrets()` lists all of them,
    and `saveSecret(name, value, release)` and `deleteSecret(name, release)` take the release they are for.
  - They are not encrypted: whoever can use the browser profile, or run a script on the page's origin, can read them.
- A commit happens as the machine goes away, so a refused one loses the session.

- **In a recipe**, `TEMPLATE src /dest` lines come last. The files are checked before the machine boots and go
  into the manifest at the commit (`Vfs::commit_with`), over whatever the commands left at those paths, so
  building needs no value. Missing folders on the way are added.

## What builds save

`subimago build` keeps what the next build can use in `.build` inside the store (`crates/cli/src/cache.rs`):

- **Keys.** The stack a recipe starts from and whether there is a network give the first key; every step adds itself, and for `COPY` and
  `TEMPLATE` a hash of the files (names, contents, modes, links). Comments and the machine's memory, disk and cores are not part of it.
- **`layer-KEY`** names the layer a whole recipe gave. If the store still has it, nothing runs.
- **`step-KEY`** names a manifest with all changes up to a command (`Vfs::save_draft`), saved after commands that took 3 seconds
  or more, together. The next build mounts it as a draft and goes on, so the result is still one layer. A step is not a layer: neither the
  server nor `layer list` shows it. Processes and the contents of `/tmp` and `/run` are not in it.
- **Data** is hard-linked between `.build` and the store where the filesystem allows. A build writes to `.build` only, and a finished layer
  is put in the store with its manifest last, so a failed build leaves nothing there.
- A finished build drops the steps its recipe no longer leads to. `subimago layer prune --builds` drops all of them.
- With `--param` nothing is saved or reused: a result may depend on the values, and not even a hash of those is written down.

## Scope

v1 (done):
1. Manifest and chunk format (digests, `built_on`, reserved `sealed`).
2. In-memory stack (base + N ro layers + upper) behind virtio-9p.
3. Commit to a layer, against the dev directory store.
4. Mount-time validation of client layers.

Deferred: sealed layers and encryption, squash tooling, hosted store, OCI
import, persistence of an uncommitted upper across reloads.

## Decisions

- **Restore is a hash list.** The service takes an ordered list of layer
  digests. Anything that wants names or presets (a user, a list of layers, a build
  system) translates them to a list on its side; the core knows only digests.
- **Boot path: tiny initramfs, then `switch_root`.** The initramfs (busybox
  plus `/init`, not layered) mounts the 9p share, mounts tmpfs on `/tmp`,
  `/run` and `/dev/shm`, then switches root. The tmpfs mounts never cross 9p,
  so scratch data stays out of committed layers. The kernel needs `9P_FS`,
  `NET_9P`, `NET_9P_VIRTIO`. Check the 9p `cache=` mode early: executables
  need mmap to work on the mount.

## Open questions

- Fixed chunk size: **64 KiB, kept after measuring** on `apk add python3` (1,353 files, 41 MB). Most files
  are smaller than a chunk, so the size changes little. "Rounds" are the waits for data from boot through
  `python3 -c 'import json,ssl,asyncio,http.client,sqlite3'`:

  | chunk | new blobs | uploaded | rounds | downloaded |
  |---|---|---|---|---|
  | 16 KiB | 3,311 | 40.7 MB | 321 | 16.0 MB |
  | 64 KiB | 1,683 | 41.0 MB | 280 | 17.1 MB |
  | 256 KiB | 1,393 | 41.1 MB | 259 | 18.4 MB |
  | 1 MiB | 1,351 | 41.1 MB | 248 | 18.4 MB |

  Not measured: dedup across versions of a layer, which favours small chunks.
- Which paths besides the tmpfs mounts should be excluded from commit
  (e.g. `/var/cache`)? **To benchmark:** diff the upper layer after typical
  sessions (apk add, pip install, login flows) and see what is noise.
