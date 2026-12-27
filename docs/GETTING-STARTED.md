# Getting started

From nothing to a Linux machine with a layer of your own. You need Linux or macOS, `curl`, and about 100 MB of disk. The words are explained in
[Concepts](CONCEPTS.md).

```mermaid
flowchart LR
  install["Install"] --> setup["subimago setup"] --> run["subimago run alpine"] --> build["subimago build"] --> own["Run your layer"] --> serve["Use it in a page"]
```

## 1. Install

> The first version is not out yet, so this does not work today. Until then,
> [build the command line from source](#from-source) and go on with step 3.

```sh
curl -fsSL https://github.com/ghhwer/subimago/releases/latest/download/install.sh | sh
```

This puts one file, `subimago`, in `~/.local/bin`. If that is not in your `PATH`, the installer says what to add. To see what it does
first, open the address in a browser: it is a short script. To undo it, delete the file.

## 2. Get the kernel and the bases

```sh
subimago setup
```

It downloads the Linux kernel and the two bases, `alpine` and `hello` (9 MB), checks them, and puts them in `~/.subimago`. The layers you
build go there as well. Another folder: `subimago config set kernels DIR --user`.

## 3. Run Linux

```sh
subimago run alpine
```

After a few seconds there is a shell. Look around, and leave with **Ctrl-A**, then **x**. Whatever you changed is gone: every run
starts from the same files.

It has no network unless you ask for one:

```sh
subimago run alpine --net
```

Then `apk add` and `wget` work in it.

## 4. Build a layer

Make a file called `hello.recipe`:

```
FROM alpine
COPY hello.py /usr/local/bin/hello
RUN apk add --no-cache python3
RUN chmod +x /usr/local/bin/hello
```

and next to it `hello.py`:

```python
#!/usr/bin/env python3
import platform
print(f"Hello from {platform.machine()}, Python {platform.python_version()}")
```

Build it and give it a name:

```sh
subimago build hello.recipe --name hello-python
```

This starts a machine, runs the commands in it and saves what they changed. It takes a minute or so: the command line emulates every
instruction. A second build only does what has changed.

## 5. Run your layer

```sh
subimago run hello-python
```

In the machine, type `hello`. It says `Hello from aarch64, Python 3...`: an ARM machine, whatever yours is.

```sh
subimago layer list             # what is on this computer
subimago layer show hello-python
subimago layer remove hello-python
```

All of this stays on your computer. What a recipe can do is in the
[README](../README.md#building-layers-from-a-recipe), and `subimago help` lists every command.

## 6. Use it in a page

A page runs machines with the [SDK](../README.md#the-sdk). There is no package of it yet: it is the folder `sdk/` of the repository, after
`make web`. In a folder with your `index.html` and a copy of `sdk/`:

```sh
subimago serve
```

This serves the folder at http://127.0.0.1:8000, to your computer only, with the kernel and your layers for the SDK. A machine in a page
starts without a network, which needs a relay: see [Services](SERVICES.md).

To see a finished page first, the one of this project: clone the repository and run `make serve`
([from source](../README.md#the-page-from-source)).

## From source

You need Debian or Ubuntu, Rust from `rustup`, a C compiler and Python 3.11 or newer:

```sh
git clone https://github.com/ghhwer/subimago && cd subimago
rustup target add aarch64-unknown-linux-musl
make linux layer          # the kernel and the bases: about 200 MB to download, 10 minutes or more
eval "$(make alias)"      # builds the command line, and calls it `subimago` in this shell
```

In the repository, the kernel and the layers are in `image/cache/linux` instead of `~/.subimago`. To use them from any folder:

```sh
subimago config set kernels image/cache/linux --user
```
