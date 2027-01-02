# Storage

How a machine's disk is made of layers, and why. What layers mean to whoever uses them is in [Concepts](CONCEPTS.md).

## One tree from many layers

```mermaid
flowchart LR
  store["A store:<br>a folder, or a server"] -- "lists, data" --> layers["A base and<br>up to 8 layers,<br>never written to"]
  layers --> tree["One tree, with<br>what the guest<br>changed"]
  tree -- "9p over virtio" --> guest["The guest:<br>one ordinary disk"]
```

When a machine starts, its layers are merged into one tree in memory. The guest's changes go into that tree; the first write to a file copies it. So any number
of machines can use the same layers.

Linux could stack the layers itself, with overlayfs. Here it cannot get around the rules, and what it changed can be listed and saved from outside.

- **Limits** on what the guest writes are kept by the emulator: when they are reached, a program hears that no space is left on the device.
- **`/tmp`, `/run` and `/dev/shm` are not on this disk** but in the guest's memory, so scratch data never gets into a layer.
- The options of the mount, and the reasons for them, are in `kernel-and-bases/kernel/init`.

## A layer

A layer is a list of files, and their data in pieces. The list is text:

```
subimago-layer 1
built_on 6c1f…                          the stack it was made on, or -
sealed 0                                reserved
P API_KEY                               a value it needs, see below
D etc 755 0 0 0                         a folder: mode, owner, group and time
T etc/app.conf 600 0 0 0 26 77e1…:26    a template, otherwise like a file
L etc/link 777 0 0 0 motd               a link
F etc/motd 644 0 0 0 12 9a3b…:12        a file: its size, and the digest and length of each piece
W etc/old                               gone: hides what is below
O etc/ssl 755 0 0 0                     a folder that hides what is in it below
```

The SHA-256 of this text is the layer's digest. It can only be written in one way, so the same files are the same layer.

- **Nothing from a store is trusted.** Every list and every piece is compared with its digest. A list with a path that leads elsewhere, or with more than the
  limits allow, is refused. It cannot name a device, and setuid bits are dropped.
- **A layer belongs on what it was made on.** The emulator only takes note of `built_on`, since a layer may well work on another stack. A release is stricter:
  `subimago push` and the server refuse one whose layers do not fit.
- **Pieces are 64 KiB**, but the list has the length of each, so that can change. It matters little: most files are smaller. Installing and starting Python took
  321 waits and 16 MB with pieces of 16 KiB, and 248 waits and 18 MB with 1 MiB.
- Hard links become files of their own, whose data is there once.

## Loading

To boot, a machine only needs the lists. When the guest reads data that is not there yet, the machine stops, the host gets that piece and a few that follow, and
the same request runs again from its beginning. This is safe because every request reads all it needs before it changes anything. Data that cannot be had is an
I/O error in the guest.

Each such stop costs a round trip, and programs open many small files. So a page also loads the rest in the background, many pieces to a request, unless the
app says [otherwise](SDK.md#boot-a-release). While it waits for data, the whole machine stands still, not only the program that reads.

## Saving what changed

A commit compares the tree with what was mounted, stores the data that is new and then the list. The new layer belongs on the stack that the machine had.
`subimago build` does this after the last command of a recipe, and `subimago run --commit` when the machine ends.

## Templates

A [file that needs a key](RECIPES.md#files-that-need-a-key) is in the layer with its placeholders.

- **It is filled in when the disk is attached**, as its size depends on the value. A value that is missing, or that nobody asked for, is an error.
- **The result is in memory only.** The digest is that of the template, so the same layer works with any key.
- **A commit that would save a value is refused** before anything is written: when a file from a template was changed or moved, and when a changed file, link
  or name has a value of 8 bytes or more in it. This catches accidents. A guest that means to hide a value can encode it.

## Where layers are

- **A project's store** has a file for each list and each piece, named by its digest, and the names of the layers in `names/`. Removing a layer deletes the data
  that no other refers to. If a list is damaged, or a base is missing, no data is deleted, since nobody can tell whose it is.
- **Builds** save all changes so far after commands that took long, for the next build (`crates/cli/src/cache.rs`). Such a step is found by a hash of everything
  that led to it: the layers below, the commands, and the files copied. A build with `--param` saves nothing, as its result may depend on the value.
- **A server** has the files of its releases by digest, in [a folder of its own](SERVER.md#what-it-stores). A push asks which are lacking, sends those, and sends
  the release last (`crates/server/src/releases.rs` has the requests). It is accepted only when everything it refers to is there and right.
- **A browser** keeps a release if the app asks for that (`sdk/local.js`). Copies are checked like everything else, so a damaged one only costs a download.

Layers are not encrypted: whoever can read a store or a server can read all that is in it. `sealed` is reserved for layers that are, and refused until then.
