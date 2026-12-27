# Concepts

The words Subimago uses, and how the things they name fit together. To try them, see [Getting started](GETTING-STARTED.md).

```mermaid
flowchart LR
  recipe["Recipe: hello.recipe"] -- "subimago build" --> layer["Layer"]
  base["Base: alpine"] --> stack
  layer --> stack["Stack: base and layers"]
  name["Name: hello"] -- "points to" --> layer
  stack -- "subimago run, or the SDK" --> machine["Running machine"]
  kernel["Kernel, with its initramfs"] --> machine
```

| Word | What it is |
|---|---|
| **Machine** | an emulated ARM64 computer that runs Linux: in a terminal, or in a browser tab. What runs in it is also called the guest |
| **Kernel** | the Linux kernel, and the small initramfs that starts it and mounts the stack. The two always go together |
| **Layer** | a set of files, and of changes to files, that never changes. Its digest, a SHA-256, is what identifies it |
| **Base** | the layer at the bottom. There are two: `alpine`, a small Linux distribution with a package manager, and `hello`, which only has a shell |
| **Stack** | a base and the layers on it, in order. This is the machine's disk |
| **Recipe** | a text file that says how to make a layer: what to start from, which files to copy, which commands to run |
| **Name** | what you call a layer on your computer, such as `python`. It can point to another layer tomorrow; a digest cannot |
| **Store** | the folder on your computer that has the layers and their names |

## What to know about layers

**A layer fits exactly what it was made on.** If you make `python` on `alpine`, it goes on that `alpine` and no other version of it. The
command line and the page know this, and put what is needed under a layer by themselves.

**So two layers made on `alpine` cannot be put on each other.** To have both, start the second from the first:

```mermaid
flowchart BT
  alpine["alpine (base)"]
  python["python: FROM alpine"] --> alpine
  tools["tools: FROM python"] --> python
  node["node: FROM alpine"] --> alpine
```

Here `tools` has Python too, and `node` stands on its own.

**What a machine changes is gone when it stops**, unless you save it as a new layer (`subimago run --commit`, or *Commit layer* in the
page). Layers themselves are never written to, so any number of machines can use the same one.

**A layer can need a value**, such as a key. Whoever runs the layer gives it, and it is never in the layer: see
[layers that need a key](../README.md#layers-that-need-a-key).

How layers are stored and served is in [STORAGE.md](STORAGE.md).
