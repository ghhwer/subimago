# Getting started

From nothing to a Linux machine with a layer of your own. You need Linux or macOS, `curl`, and about 100 MB of disk. The words are explained in
[Concepts](CONCEPTS.md).

```mermaid
flowchart LR
  install["Install"] --> init["subimago init"] --> run["subimago run alpine"] --> build["subimago build"] --> own["Run your layer"] --> push["subimago push"]
```

## 1. Install

```sh
curl -fsSL https://github.com/ghhwer/subimago/releases/latest/download/install.sh | sh
```

This puts one file, `subimago`, in `~/.local/bin`. If that is not in your `PATH`, the installer says what to add. To see what it does
first, open the address in a browser: it is a short script. To undo it, delete the file, or run
`uninstall.sh` from the same address, which also removes the server and the downloads that were kept.

## 2. Start a project

```sh
subimago init my-app
cd my-app
```

A project is a folder with a file `subimago.toml`, which says what the project is called and what it is made of. Everything else Subimago
needs for it goes into the folder `.subimago` next to that file, which is still empty. So two projects never get in each other's way.

## 3. Run Linux

```sh
subimago run alpine
```

The first time, this downloads the Linux kernel and the base `alpine` (9 MB) and checks them. After a few seconds there is a shell. Look around, and leave with **Ctrl-A**, then **x**. Whatever you changed is gone: every run
starts from the same files.

It has no network unless you ask for one:

```sh
subimago run alpine --net
```

Then `apk add` and `wget` work in it.

There is a new file now, `subimago.lock`. It says exactly which kernel and which base the project uses, and gets a line for another base when you
first use one. Put it in git, with `subimago.toml`. `.subimago` has a `.gitignore` of its own that keeps it out. Whoever clones the project
gets the same kernel and bases, and makes the layers with `subimago build`. So you can delete `.subimago` too.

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
subimago layer list             # what the project has
subimago layer show hello-python
subimago layer remove hello-python
```

`layer list` shows this project's layers. All of this stays on your computer. What a recipe can do is in the
[README](../README.md#building-layers-from-a-recipe), and `subimago help` lists every command.

## 6. Release it to a web app

So far everything stayed on your computer. A web app gets its machines from a server, which is **another program**, `subimago-server`. It can run anywhere;
here it runs in a second terminal:

```sh
curl -fsSL https://github.com/ghhwer/subimago/releases/latest/download/install.sh | sh -s -- --server
subimago-server init       # prints a token: copy it
subimago-server serve
```

Back in the project, say in `subimago.toml` what you release. Give it a name with a slash, and add the layer:

```toml
[project]
name = "acme/greeter"        # was: my-app

[layers]
hello-python = "hello.recipe"

[release]
layer = "hello-python"
```

(Leave the other lines as they are.) Then send it:

```sh
subimago remote set http://127.0.0.1:8787
export SUBIMAGO_PUSH_TOKEN=...     # the token from above
subimago build                     # you removed the layer in step 5
subimago push
```

An app with the [SDK](../README.md#the-sdk) now boots `acme/greeter`, and knows nothing of layers or recipes. More about both sides:
[Make a release](RELEASES.md) and [Run a server](SERVER.md).

The SDK is `subimago-sdk-0.1.0.tar.gz`, [among the downloads](https://github.com/ghhwer/subimago/releases/latest). To see the demo app with your browser, clone the repository and run `make serve`
([from source](../README.md#the-page-from-source)).

## From source

You need Debian or Ubuntu, Rust from `rustup`, a C compiler and Python 3.11 or newer:

```sh
git clone https://github.com/ghhwer/subimago && cd subimago
rustup target add aarch64-unknown-linux-musl
make linux layer          # the kernel and the bases: about 200 MB to download, 10 minutes or more
eval "$(make alias)"      # builds the command line, and calls it `subimago` in this shell
```

In the repository, the kernel and the layers are in `image/cache/linux` instead of `.subimago`. To use them from any folder:

```sh
export SUBIMAGO_STATE="$PWD/image/cache/linux"
```
