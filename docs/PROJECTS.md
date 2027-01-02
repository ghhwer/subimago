# Projects

A project is a folder with a `subimago.toml`, which `subimago init` makes. Commands work in it and in the folders below. Everything stays on your computer:
only `subimago push` sends anything, and that is [a release](RELEASES.md).

| | In git | |
|---|---|---|
| `subimago.toml` | yes | what the project is called, and what it is made of |
| `subimago.lock` | yes | exactly which kernel and bases it uses |
| your recipes, and the files they copy | yes | [how to make the layers](RECIPES.md) |
| `.subimago/` | no | the kernel, the layers, and what builds have saved. Delete it, and it is downloaded and built again |

## subimago.toml

```toml
[project]
name = "acme/python"
version = "0.1.0"

[layers]                            # what the project consists of
python = "recipes/python.recipe"
tools = "recipes/tools.recipe"      # begins with FROM python

[build]                             # the machine that builds, where a recipe does not say
memory = 1024
cores = 4

[release]                           # what `subimago push` sends
layer = "tools"
```

`subimago build` makes all `[layers]`, each after what it starts from. `subimago build tools` makes that one and what it starts from. A project can have
[more than one release](RELEASES.md#more-than-one).

Two more settings of `[project]` are rarely needed: `kernel` [chooses a version](#the-lock-file), and `state` is another folder than `.subimago`, relative to
the file. The file may use a small part of TOML: strings, whole numbers, and lists of strings on one line.

## Settings

`subimago config set build.cores 4` writes a setting into the project's file, or with `--user` into `~/.config/subimago/config.toml`, which can have a `[build]`
and a `remote` for all your projects. `subimago config show` says which settings there are and where each comes from.

What is more specific wins: an option such as `--cores`, then the recipe, then the project's file, then your own. `--state`, or the environment variable
`SUBIMAGO_STATE`, uses the kernel and the layers of another folder.

## The lock file

A project downloads the kernel and its bases when it first uses them, and writes their versions and checksums into `subimago.lock`. From then on they stay
the same, for everybody who has the project:

```sh
subimago sync              # get all that the lock file names, as after a clone
subimago sync --upgrade    # go to the versions that your Subimago was released with
```

To choose a version yourself, write `FROM alpine:3.25.1` in a recipe, or `kernel = "6.12.122-1"` in `[project]`. All of them are in one
[release on GitHub](https://github.com/ghhwer/subimago/releases/tag/kernel-and-bases).

Before a command uses what is locked, it checks that it is still that, and stops if somebody changed it: `subimago sync --force` puts the right one back. If you
[build a kernel or a base yourself](../kernel-and-bases/README.md), it is used where the lock file has no entry for it, or from a folder that you give
with `--state`.

## Downloads from somewhere else

To install from a mirror, or try a build that is not public, put the downloads into a folder or on a web server as they are on GitHub: a folder for
the programs, such as `v0.1.0`, and `kernel-and-bases`. One variable tells the installer and the command line:

```sh
export SUBIMAGO_DOWNLOADS="$HOME/downloads"     # or http://192.168.1.10:8000
sh "$SUBIMAGO_DOWNLOADS/v0.1.0/install.sh"
```

Use a place you trust. Every checksum is still checked, but those of the programs come from there too, and so does that of a kernel or base which
neither `subimago.lock` nor your version of Subimago knows.

To change from one build to another, run the old one's `uninstall.sh` first. It leaves your projects, your settings and a server's folder alone.
