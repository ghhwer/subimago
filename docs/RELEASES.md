# Make a release

This page is for the developer of a project. Whoever runs the server reads [Run a server](SERVER.md); that can be you too, but it is another program,
installed by itself.

**Layers stay in the project. What others get is a release:** one of your layers, everything it was made on and the kernel, under a name and a version. Apps
only ever see whole releases.

```mermaid
flowchart LR
  subgraph project["Your project: subimago"]
    recipe["Recipe"] -- "build" --> layer["Layers"]
    layer -- "run" --> terminal["Your terminal"]
  end
  layer -- "subimago push" --> server["subimago-server: acme/python 0.1.0"]
  server -- "the SDK" --> app["Machines in web apps"]
```

## Say what it is

In `subimago.toml`:

```toml
[project]
name = "acme/python"           # whose it is, and what it is called
version = "0.1.0"
kernel = "0.1.0"               # written by `subimago init`

[layers]
python = "recipes/python.recipe"

[release]
layer = "python"               # with everything it was made on
data = ["/home"]               # folders whose files belong to the user; can be left out
```

`data` cannot change later under the same name: it is a promise to those who have files there. Keeping those files
between visits is not built yet.

### More than one

`[release]` has the project's name. A project can have any number of others, with or without that one, each in a section with its name in quotes:

```toml
[layers]
python = "recipes/python.recipe"
tools = "recipes/tools.recipe"      # begins with FROM python

[releases."acme/python"]
layer = "python"
data = ["/home"]

[releases."acme/tools"]
layer = "tools"
version = "1.2.0"                   # without it, the project's
```

They share layers, and the server keeps those once.

## Push it

Whoever runs the server gives you its address and its token.

```sh
subimago remote set https://subimago.example   # once; it goes into subimago.toml
export SUBIMAGO_PUSH_TOKEN=...                 # never into a file of the project
subimago build
subimago run python                            # try it first
subimago push
```

This pushes all releases of the project. `subimago push acme/tools` pushes only that one. A release whose version is on the server already, with the same
content, is left as it is. With other content the server refuses it, so give releases that change at different times a `version` each. If one is
refused, the others are still pushed, and the command fails and says which.

`push` sends only what the server does not have yet. Until all of it has arrived and was checked, nobody sees anything, so if it is
interrupted, run it again.

**A version never changes.** For the next release raise `version`: the server refuses one that is not higher than the newest. A release that should not have
been can be [removed](SERVER.md#make-room) by whoever runs the server; its version is not used again.

## Try unfinished work in an app

```sh
subimago push --dev
```

This is `acme/python@dev`. The next `push --dev` replaces it, and no app gets it without asking for it by that name.

## Use it in an app

```js
const release = await new Remote('https://subimago.example').release('acme/python'); // the newest version
const machine = await Machine.boot({ release });
```

`acme/python@0.1.0` stays at that version. See [the SDK](../README.md#the-sdk).

## What is in it is public

Whoever can reach the server can read every release on it. Keep keys out of layers: use [a placeholder](../README.md#layers-that-need-a-key), which whoever boots the
release fills in.
