# Subimago

An ephemeral Linux that boots inside WebAssembly, does real work, and is gone.

Subimago gives your web app a Linux machine. It runs in the browser of whoever opens your page, boots in seconds, and runs ordinary programs that know
nothing of browsers: Python, Node, whatever Alpine Linux has a package for. The same machine runs in your terminal, where you build what is on it.

![A web page with a terminal in which Alpine Linux installs a package and runs Python, next to live figures of the machine's processor](docs/demo.png)

**There is no Subimago account and no Subimago cloud.** Machines run on the computer of whoever uses them, and your releases are on a server of your own.

## Try it

On Linux or macOS:

```sh
curl -fsSL https://github.com/ghhwer/subimago/releases/latest/download/install.sh | sh
subimago init my-app && cd my-app
subimago run alpine          # a Linux shell; leave it with Ctrl-A, then x
```

Or [build it from source](docs/GETTING-STARTED.md#from-source).

## Put it in your web app

Say in a recipe what is on the machine:

```
FROM alpine
RUN apk add --no-cache python3
```

`subimago build` makes a layer of it, `subimago push` sends that to your server as a release, and your page boots it:

```js
import { Machine, Remote } from '/sdk/index.js';

const release = await new Remote('https://subimago.example').release('acme/python');
const machine = await Machine.boot({ release });

await machine.writeFile('/root/hello.py', 'import platform; print("Hello from", platform.machine())');
const { stdout } = await machine.exec('python3 hello.py');   // Hello from aarch64
```

```mermaid
flowchart LR
  recipe["A recipe"] -- "subimago build" --> layer["A layer"]
  layer -- "subimago run" --> terminal["Linux in your terminal"]
  layer -- "subimago push" --> release["A release on your server"]
  release -- "the SDK" --> page["Linux in your web page"]
```

[Getting started](docs/GETTING-STARTED.md) goes through all of it.

## What you get

- **A real Linux.** An unpatched kernel and Alpine's own packages, on an emulated ARM64 computer. Nothing is made for the browser.
- **A sandbox.** What runs in the machine cannot touch the computer it runs on, and has no network unless you give it one.
- **Commands, terminals and files** from JavaScript: get a program's output, connect xterm.js, write a file and read another.
- **Layers**, as you know them from containers. A build does only what has changed, and a push sends only what the server does not have.
- **Speed.** In the browser, what a machine runs often is compiled to WebAssembly, and its cores, up to 16, run at the same time.

## What to expect

- **It is slower than the computer it runs on**: every instruction is emulated. [Measurements](docs/DESIGN.md#speed)
- **What a machine changes is gone when it stops**, unless you copy it out. It is not a place to keep your data, and no desktop or gaming platform either.
- **It can call out, and nobody can call in.** With a network, a machine opens connections through your server. It cannot accept any.
- **Your page has to send [two headers](docs/SDK.md#add-it-to-your-site)**, or no machine boots in it.

## Documentation

| Page | Answers |
|---|---|
| [Getting started](docs/GETTING-STARTED.md) | how do I get from nothing to a layer of my own that runs? |
| [Concepts](docs/CONCEPTS.md) | what are a kernel, a layer, a base, a recipe and a release? |
| [Projects](docs/PROJECTS.md) | what goes into `subimago.toml`, and what into git? |
| [Recipes](docs/RECIPES.md) | what can a recipe do, and what if a program needs a key? |
| [Releases](docs/RELEASES.md) | how do my layers get into a web app? |
| [The SDK](docs/SDK.md) | how do I boot and use a machine in my page? |
| [Run a server](docs/SERVER.md) | how do I install and run what web apps get their machines from? |
| [Services](docs/SERVICES.md) | what must I run, what does it see, and what if it is down? |

How it works inside: [Design](docs/DESIGN.md), [Storage](docs/STORAGE.md), [Several cores](docs/SMP.md), [the relay's protocol](docs/RELAY.md) and
[the kernel and the bases](kernel-and-bases/README.md). To change something, start with [Working on Subimago](AGENTS.md).

## The name

Mayflies are the only insects that grow wings **twice**. The first winged stage, the *subimago*, can fly, but moults once more before it is an adult. Both
stages are short-lived. That is the shape of this project: a machine that gets all the way to being useful, and then evaporates.

## License

Licensed under either of [Apache License 2.0](LICENSE-APACHE) or [MIT license](LICENSE-MIT), at your option.

Unless you explicitly state otherwise, any contribution intentionally submitted for inclusion in this project by you, as defined in the Apache-2.0 license,
shall be dual licensed as above, without any additional terms or conditions.

The kernel and the bases contain software of others under licenses of their own, such as Linux and BusyBox (GPL-2.0). Their downloads have the license texts in
them and the complete source next to them.
