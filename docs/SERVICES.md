# Services

What has to run for Subimago to work, who runs it, and what it gets to see.

**There is no Subimago account and no Subimago cloud.** Machines run where you start them: in your terminal, or in the browser of whoever opens
your page. No service runs them, and none of the ones below belongs to us but the downloads.

```mermaid
flowchart LR
  downloads["Downloads on GitHub"]
  subgraph dev["Your computer"]
    cli["subimago"]
    store[("Kernel and layers, in a folder")]
    server["Local server"]
    relay["Relay"]
    cli <--> store
    store --> server
  end
  subgraph browser["Browser"]
    page["Page, with the SDK and the machine"]
  end
  net(("Internet"))
  downloads -- "subimago setup" --> cli
  server --> page
  page <-. "only for a network" .-> relay
  relay <--> net
```

| Service | Needed for | What it sees | Without it |
|---|---|---|---|
| **Downloads**, on GitHub | installing, and `subimago setup` | that someone at your address downloads | [build from source](GETTING-STARTED.md#from-source). Nothing else ever asks them |
| **Local server** | loading the kernel and layers in a browser | which layers the page loads or saves. Never the values of [layers that need a key](../README.md#layers-that-need-a-key) | a page cannot start a machine, unless the browser has a copy. The command line works |
| **Relay**, `crates/relay` | internet access from a machine in a browser | where the machine connects to, and all traffic that is not encrypted | the machine has no network, and the rest works |

## In the terminal, nothing

`subimago build`, `run` and `layer` need no service. A machine with a network (`run --net`, or a build without `--no-net`) uses your computer's own
connection.

## In a browser

`make serve`, in this repository, runs the local server and a relay together. The server is for developing: it listens on your computer only, and has no
accounts.

A browser cannot open network connections of any kind, so a machine in a page sends its traffic through the relay. A relay is a way onto the
network for whoever can use it. By default it refuses private addresses. Read [RELAY.md](RELAY.md) before you run one for others.

A machine can read the values you give it and, with a network, send them anywhere. Only give them to layers you trust.
