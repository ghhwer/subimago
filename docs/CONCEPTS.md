# Concepts

The words Subimago uses, and how the things they name fit together. To try them, see [Getting started](GETTING-STARTED.md).

```mermaid
flowchart LR
  recipe["Recipe: hello.recipe"] -- "subimago build" --> layer["Layer"]
  base["Base: alpine"] --> stack
  layer --> stack["Stack: base and layers"]
  name["Name: hello"] -- "points to" --> layer
  stack -- "subimago run" --> machine["Running machine"]
  kernel["Kernel, with its initramfs"] --> machine
  stack -- "subimago push" --> release["Release: acme/greeter 0.1.0"]
  kernel --> release
  release -- "the SDK" --> machine
```

| Word | What it is |
|---|---|
| **Machine** | an emulated ARM64 computer that runs Linux: in a terminal, or in a browser tab. What runs in it is also called the guest |
| **Kernel** | the Linux kernel, and the small initramfs that starts it and mounts the stack. The two always go together |
| **Layer** | a set of files, and of changes to files, that never changes. Its digest, a SHA-256, is what identifies it |
| **Base** | the layer at the bottom. There are two: `alpine`, a small Linux distribution with a package manager, and `hello`, which only has a shell. `alpine:3.25.1` is the one of that version |
| **Stack** | a base and the layers on it, in order. This is the machine's disk |
| **Recipe** | a text file that says how to make a layer: what to start from, which files to copy, which commands to run |
| **Name** | what you call a layer in a project, such as `python`. It can point to another layer tomorrow; a digest cannot |
| **Project** | a folder with a `subimago.toml`. It has a kernel, a store and names of its own, in its `.subimago` |
| **Lock file** | `subimago.lock`, which says exactly which kernel and bases a project uses, so that everybody who has it gets the same. Each is added when it is first used |
| **Store** | the folder that has a project's layers and their names |
| **Release** | a kernel and a stack, under a name such as `acme/python` and a version. It is the only thing that leaves a project, and all that an app sees |
| **Version** | of a release. It never changes; `dev` can be replaced, and is only given to who asks for it |
| **Remote** | the server that a project pushes its releases to: a `subimago-server` |

## What to know about layers

**Layers are yours.** They are made, named and run in a project, on your computer. Whoever uses a release need not know that there are any.

**A layer fits exactly what it was made on.** If you make `python` on `alpine`, it goes on that `alpine` and no other version of it. So the
kernel and the bases have versions of their own: a new version of Subimago leaves them, and your layers, as they are. The
command line knows this, and puts what is needed under a layer by itself.

**So two layers made on `alpine` cannot be put on each other.** To have both, start the second from the first:

```mermaid
flowchart BT
  alpine["alpine (base)"]
  python["python: FROM alpine"] --> alpine
  tools["tools: FROM python"] --> python
  node["node: FROM alpine"] --> alpine
```

Here `tools` has Python too, and `node` stands on its own.

**What a machine changes is gone when it stops**, unless you save it as a new layer (`subimago run --commit`). Layers themselves are never written to, so any number of machines can use the same one.

**A layer can need a value**, such as a key. Whoever runs the layer gives it, and it is never in the layer: see
[layers that need a key](../README.md#layers-that-need-a-key).

How layers are stored is in [STORAGE.md](STORAGE.md), how to release them in [Make a release](RELEASES.md).
