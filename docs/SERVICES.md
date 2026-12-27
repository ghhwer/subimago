# Services

What has to run for Subimago to work, who runs it, and what it gets to see.

**There is no Subimago account and no Subimago cloud.** Machines run where you start them: in your terminal, or in the browser of whoever opens
your page. No service runs them, and none of the ones below belongs to us but the downloads.

```mermaid
flowchart LR
  subgraph us["Subimago project"]
    downloads["Downloads on GitHub"]
  end
  subgraph dev["Your computer"]
    cli["subimago"]
    store[("Kernel and layers, in a folder")]
    serve["subimago serve"]
    relay["Relay"]
    cli <--> store
    store --> serve
  end
  subgraph browser["Browser"]
    page["Your page, with the SDK and the machine"]
  end
  net(("Internet"))
  downloads -- "subimago setup" --> cli
  serve --> page
  page <-. "only for a network" .-> relay
  relay <--> net
```

| Service | Needed for | What it sees | Without it |
|---|---|---|---|
| **Downloads**, on GitHub | installing, and `subimago setup` | that someone at your address downloads | [build from source](GETTING-STARTED.md#from-source). Nothing else ever asks them |
| **Local server**, `subimago serve` | loading the kernel and layers in a browser | which layers the page loads or saves. Never the values of [layers that need a key](../README.md#layers-that-need-a-key) | pages cannot start a machine, unless the browser has a copy. The command line works |
| **Relay**, `crates/relay` | internet access from a machine in a browser | where the machine connects to, and all traffic that is not encrypted | the machine has no network, and the rest works |

## In the terminal, nothing

`subimago build`, `run` and `layer` need no service. A machine with a network (`run --net`, or a build without `--no-net`) uses your computer's own
connection.

## Your computer and a server

Your computer makes layers. A server hands out ones that are finished, and does not need the command line.

| | Your computer | A server for your users |
|---|---|---|
| Has | recipes, `subimago`, a store that changes | your page, the SDK, the kernel, and layers that do not change |
| Runs | `subimago serve` while you try things | any web server, and a relay if the machines need a network |
| Can write to the store | you, and your own page | nobody |
| Runs machines | yes, in the terminal | no: the browsers of your users do |

`subimago serve` is for the first column: it listens on your computer only, and has no accounts. It refuses writes that come from other sites.
Do not put it on the internet.

For the second, the SDK reads these with `GET`, and they can be plain files:

| Address | File |
|---|---|
| the ones you give as `kernel` and `initramfs` | `Image` and `initramfs-9p.cpio.gz` |
| `blob/DIGEST` | `store/DIGEST`: the layers and their data |

A page that relies on nothing else says which layers it wants by digest, with `server.readStack([base, layer])`. The other calls of `LayerServer`
(`bootable`, `layers`, `inspect`, `upload` and those that delete) ask `subimago serve`. There is no command yet that gathers these files for you.

For a machine with several cores that run at once, the web server has to send two headers, as `subimago serve` does: see [SMP.md](SMP.md).

## The relay

A browser cannot open network connections of any kind, so a machine in a page sends its traffic through a relay. `make serve` runs one in this
repository, and `make relay` runs one on its own. It is not in the downloads yet. With a relay running:

```sh
subimago serve --relay http://127.0.0.1:8787
```

A relay is a way onto the network for whoever can use it. By default it refuses private addresses, and `subimago serve` lets only its own
page through. Read [RELAY.md](RELAY.md) before you run one for others.

A machine can read the values you give it and, with a network, send them anywhere. Only give them to layers you trust.
