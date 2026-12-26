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
  (`subimago layer build`, `run --store --base --layer --commit`).
- **Loading ahead.** On its own, lazy streaming costs a round trip for almost every file a program opens. So the
  page's worker also downloads the rest of the stack in the background, 2 MiB to a request (`POST
  /blobs/get`, hashed on arrival like any chunk). At 0.37 s a request, importing five Python modules took 10 s
  with it, and had not finished after 80 s without. *Load layers: as needed* turns it off, for less memory and traffic.
- **Writable space** is a quota (`Quota`): 256 MiB, 1 GiB for a build. `--disk MiB` in the CLI, *writable disk*
  in the page. `df` in the guest shows it, and writing beyond it fails with "No space left on device".
- **Lazy streaming.** Only manifests are needed to boot. A read (or copy-up) that needs a
  chunk the store lacks parks the 9p request untouched, the machine stops with
  `Stop::Fetch`, the host fetches `Machine::fs_wanted()` (the chunks, plus 3 of readahead)
  into the store and calls `fs_resume()`, and the request re-runs from scratch. Safe
  because every operation reads before it mutates. A chunk the host gives up on
  (`fs_fail`) becomes `EIO`; a tampered blob never matches its digest, so it is rejected
  the same way. Booting to a shell and a few commands touched 25 of 189 chunks.
- **Stack validity** (`vfs::check`, also exposed to the page): a layer is usable only if its
  manifest is present, hashes to its digest, passes every manifest rule, merges onto the layers
  below it, **and every layer below it is usable**. The first bad layer blocks everything above
  it; nothing is listed or browsable on top of one. The page adds the data check: chunks absent
  from the store make a layer `incomplete`, chunks that fail their hash make it `corrupt`
  (`Verify all data` downloads and hashes everything). The page refuses to boot a stack that is
  not entirely valid. `built_on` mismatches stay advisory (a warning chip).
- **Dev store server** (`scripts/serve.py`): `GET/HEAD/PUT /blob/<digest>` (PUT recomputes the
  hash and refuses a mismatch, writes atomically, same-origin only), plus `/layers` (manifest
  listing, flagging damaged ones), `POST /have` (which digests are missing) and `POST /blobs` (many blobs
  in one request). A request costs a round trip whatever its size, and a layer is mostly small files, so
  the page uploads in 2 MiB batches, four at a time (`sdk/transfer.js`). Commit uploads chunks first and the manifest last, reads the layer back verified, and only then adds it to the
  stack (remembered in localStorage). A failed upload is shown with a retry, never dropped.
- **Deleting layers** (`DELETE /layers/<digest>` on the dev server): removes the manifest and the
  chunks no other layer refers to. Base layers (`base.digest`,
  `demo.digest`) are refused. If any remaining manifest is damaged, or a base is missing, chunks are kept. The page also refuses to delete a layer that is in
  its stack or used by its running guest; the server does not know about other tabs. `make layer`
  adds to the store and never empties it.
- **Names** (`names` in `/layers`, `PUT`/`DELETE /names/<name>`): a name is a file `NAME.digest` next to the images and points to one
  layer; giving it to another moves it, and deleting the layer removes it. The digest is still what is verified and booted.
- **From the command line**, `subimago layer remove` and `layer prune` follow the same rules on a directory
  (`crates/cli/src/store.rs`). They do not know what the server was asked about, so do not prune during an upload.
- **Unused data** (`GET`/`DELETE /unused`): blobs no manifest refers to, left by an upload that did not
  finish. The catalog counts them and offers to remove them. Kept: anything written or asked about
  through `/have` in the last ten minutes, since its manifest may still be on its way, and everything
  while a manifest is damaged or a base is missing.
- **Base layers**: Alpine, and a busybox-only "hello" base. The page picks one before boot and keeps
  a separate stack for each.
- **In the page**, two separate experiences. The *Machine* view (`<subimago-stack>`) shows the store as
  a tree by dependency; picking a state takes everything under it, and layers with no `built_on` are
  added on top. While a machine runs it shows that stack read-only (a pane that starts collapsed), and a
  side panel lists what a commit would capture (`<subimago-changes>`, from `Vfs::changes`). The *Catalog*
  view (`<subimago-catalog>`) only manages what the server holds: browse or delete layers, look through
  a layer's stack (pick the layer to look at; *merged* shows the
  files as they are up to it, off shows only what it changed), and see the kernels and bases.
- **Dependencies**: the dev server works out from `built_on` which stack each layer was committed on.
  The page only composes a layer onto exactly that stack (a layer with no `built_on` fits anywhere) and
  will not boot a mismatch; the server will not delete a layer others were built on.
- **Cached layers** (`sdk/local.js`): *cache* in the catalog keeps a copy of a layer, and of what it was built on,
  in the browser's IndexedDB. The page and its worker look there before they ask the store, and check the digest
  either way, so a damaged copy only costs a download. *Verify all data* always asks the store. An interrupted
  copy resumes where it was. Nothing is cached unless asked for, and it is no offline mode: the listing, the
  kernel and the initramfs still come from the server.
- **Health**: one indicator for the catalog, the layer store and the relay.

- **Template layers**: a public layer can hold files with placeholders that whoever mounts it fills in;
  the values never reach the store. See "Template layers".
- **Making layers in the page**: the *New layer* view (`<subimago-builder>`) builds one from files, commands
  or both, on top of any saved state, see "Making layers in the page".

Not yet (deliberately):

- Sealed layers/encryption, squash, hosted store, OCI import, persisting an
  uncommitted upper.
- Hard links are kept in a live session but a commit stores them as separate files
  (content dedupes through chunks).
- When the guest needs data that is not there yet, the whole machine pauses for the fetch (deterministic, but
  it cannot run other work meanwhile). Fetched chunks stay in memory.

The mount is `cache=loose,ignoreqv,sync` (`scripts/build-layer.sh`; `make layer` applies a change to it). Our 9p
server gives every file version 0, which Linux takes for "do not cache", so without `ignoreqv` the guest keeps
no file data and reads and writes a page at a time: 100 MB written took 26,028 requests, now 624. `sync` sends
writes to the host at once, still in large pieces. Without it a commit can miss what was just written, and a full
disk goes unreported: `dd` succeeded and the data was gone.

Boot-path note: `cache=loose` works for executables (mmap) and is safe because only
the guest writes the filesystem; the host changes it only by committing a layer.

## Goals

- Immutable base image; everything else is a stack of diffs on top.
- A client selects a state by naming a few layer hashes (2-4 typical): "base +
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
a mismatch warns, it does not fail the mount (the page is stricter, see below), because a layer built on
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
  stack asks for any. A typed value stays in the page's memory unless it is saved. A saved one (*Save* next to
  the field, or the *Secrets* view) is kept in this browser's IndexedDB and fills in by name for every stack that
  asks for it; a typed value goes before it. None of them is in localStorage or in any request.
  - They are not encrypted: whoever can use the browser profile, or run a script on the page's origin, can read them.
  - Any layer can ask for any name. The boot bar names what a stack is about to get, and the log of the
    *New layer* view does the same.
  A refused commit leaves
  the machine running, so the file in the way can be removed. In the CLI a commit happens as the machine
  goes away, so a refused one loses the session.

- **In a recipe**, `TEMPLATE src /dest` lines come last. The files are checked before the machine boots and go
  into the manifest at the commit (`Vfs::commit_with`), over whatever the commands left at those paths, so
  building needs no value. Missing folders on the way are added.

## Making layers in the page

The *New layer* view makes a layer from files, commands, or both. Without commands no machine runs: files (typed or uploaded), folders, links and
deletions, on top of a base or a saved state. `buildLayer` in `sdk/layers.js` writes the manifest:

- `built_on` is the chosen stack, so the layer shows up under it.
- Folders missing on the way to a file are added; which ones exist is read from the stack's manifests, so
  the mode of an existing folder (`/root` is 700) is not touched.
- Everything belongs to root, with time 0, so the same files give the same digest.
- Paths under `/tmp`, `/run`, `/dev`, `/proc` and `/sys` are refused: the guest mounts over them.
- A file with a `{{subimago:NAME}}` placeholder becomes a template unless told otherwise.

With commands (one per line, `RUN` optional), a Worker boots a separate machine, runs them in it
and commits, as `subimago build` does (`sdk/recipe.js`, `crates/cli/src/build.rs`):

- The files are mounted as a *draft* (`Vfs::mount_draft`): in place for the commands, but still counted as
  changes, so the commit is one layer on the chosen stack. If a command fails, nothing is saved.
- Templates of the new layer are added to its manifest afterwards. Commands do not see them, and building
  needs no value for them. Templates in the stack underneath do need theirs.
- The network is the page's relay, if there is one. Every command runs each time: only the command line saves steps.

The Rust validator checks the result before anything is uploaded.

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
  digests. Anything that wants names or presets (a user, a catalog, a build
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
