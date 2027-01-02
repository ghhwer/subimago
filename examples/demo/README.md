# The demo app

A web page that boots releases: terminals, what the machine changes on its disk, and live figures of its processor, memory and network. It uses
[the SDK](../../docs/SDK.md) and nothing else of this repository, so it also shows how to build a page of your own.

To run it you need [what building from source needs](../../docs/GETTING-STARTED.md#from-source), and this:

```sh
rustup component add rust-src     # the wasm modules build Rust's standard library themselves
make serve                        # http://127.0.0.1:8000, until Ctrl-C
```

The first time this builds whatever is missing, also the kernel: it downloads about 200 MB and takes 10 minutes or more. Then it starts the page and a
[`subimago-server`](../../docs/SERVER.md) for it, and pushes a release with Alpine to that. It also prints how to push a project of your own.

Select a release, and press **Boot Linux**. You see the console while Linux starts, and then a terminal. **+** opens more; closing one ends what runs in it.
**Console** goes back to the first screen, which has a shell of its own: leaving that one powers the machine off.
The machine has a network unless you turn it off under **Boot options**.

`PORT` and `SERVER_PORT` change the two ports, and `SERVER_ARGS` has options for the server. To let machines reach your own computer and its network, run
`make serve SERVER_ARGS=--allow-private` and open the page with `?netprivate`.

| In the address | |
|---|---|
| `?netprivate` | the machine may use private addresses, if the server allows it too |
| `?wasm64` | use the 64-bit build also below 2 GiB of memory |
| `?nojit` | compile nothing, only interpret: much slower, for finding faults |

[xterm.js](vendor/xterm) in `vendor/` has an MIT license of its own.
