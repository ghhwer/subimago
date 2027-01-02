# Recipes

A recipe says how to make a layer. `subimago build` boots a machine from what the recipe starts with, runs its commands in there, and saves what they changed as
one new layer.

```
# What to start from: a base or another layer, by its name or digest.
FROM alpine
# The machine that builds. Can be left out.
BUILD memory=1024 cores=4
# Files from the recipe's folder. Only before the first RUN.
COPY app.sh /usr/local/bin/
# The first command that fails ends the build. `\` continues a line.
RUN apk add --no-cache python3
# A file that needs a key, see below. Only at the end.
TEMPLATE app.conf /etc/app.conf
```

```sh
subimago build app.recipe --name app    # one recipe, and a name for its layer
subimago build                          # all layers of the project
```

A comment has a line of its own. The commands have a network, unless you build with `--no-net`. This repository has [recipes](../recipes) for Python, Node and a
file that needs a key.

## The machine that builds

`BUILD` sets `memory` (512 MiB if nothing does), `disk`, which is how much the commands may write (1024 MiB), `cores` (1), and `timeout`, the seconds each
command may take (1800). Options such as `--mem` win over it. It says nothing about the machine that later boots the layer.

More cores help commands that do several things at once, such as `make -j`. Installing a package gets no faster.

## What is done again

Only what has changed, and what follows it: a build goes on after the last command that is the same as before, with the same files copied and the same layers
underneath. Two things to know:

- It cannot tell that a download has a newer version. `--force` does everything again.
- What a command leaves in `/tmp` is not kept for the next build. Use such files in the same `RUN`, and clean up there.

## A layer on a layer

A layer only fits what it was made on. To have Python and your own tools, begin the recipe of the tools with `FROM python`. Two layers that were each made on
`alpine` [cannot be put on each other](CONCEPTS.md#what-to-know-about-layers).

## Files that need a key

Never copy a key into a layer: whoever gets the layer has the key. Write a placeholder instead, and whoever boots the layer gives the value:

```
key={{subimago:API_KEY}}
```

Put the file in with `TEMPLATE app.conf /etc/app.conf`. It is added after the commands have run, so building needs no key, and the commands do not see
the file. To try a program with its key, boot the finished layer:

```sh
API_KEY=... subimago run app --param API_KEY      # or --param API_KEY=@file
```

In a web app, [the SDK](SDK.md#values-that-a-release-asks-for) gets the value from your page.

The value is put in as it is, without quoting. It is only ever in the machine's memory, and saving a session as a layer (`--commit`) is refused if it would put
the value in there. The machine itself can read it and, with a network, send it anywhere: give keys only to layers you trust.
