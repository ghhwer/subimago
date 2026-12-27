# Services

What has to run for Subimago to work, who runs it, and what it gets to see.

**There is no Subimago account and no Subimago cloud.** Machines run where you start them: in your terminal, or in the browser of whoever opens
your page. No service runs them, and none of the ones below belongs to us but the downloads.

```mermaid
flowchart LR
  downloads["Downloads on GitHub"]
  subgraph dev["The developer's computer"]
    cli["subimago"]
  end
  store[("Kernel and layers, in a folder")]
  server["subimago-server"]
  host["Whatever hosts the web app"]
  subgraph browser["Browser"]
    page["The web app, with the SDK and the machine"]
  end
  net(("Internet"))
  downloads -- "subimago init, sync" --> cli
  cli <--> store
  store --> server
  host --> page
  server -- "kernel and layers" --> page
  page <-. "network, if the app asks for it" .-> server
  server <-.-> net
```

| Service | Needed for | What it sees | Without it |
|---|---|---|---|
| **Downloads**, on GitHub | installing, and the first `subimago init` or `sync` with a version | that someone at your address downloads | [build from source](GETTING-STARTED.md#from-source). Nothing else ever asks them |
| **`subimago-server`** | web apps: the kernel, the layers, and a network for the machines | which layers are loaded, never the values of [layers that need a key](../README.md#layers-that-need-a-key). With a network: where machines connect to, and all traffic that is not encrypted | a web app cannot start a machine, unless its files come from [elsewhere](#without-subimago-server). The command line works |
| **A host for the web app** | the app itself, as for any other app | what it sees of any app | no app |

## In the terminal, nothing

`subimago build`, `run` and `layer` need no service. A machine with a network (`run --net`, or a build without `--no-net`) uses your computer's own
connection.

## In a web app

**To serve Subimago in a web application you need `subimago-server`, for both the network and the layers.** A browser cannot open network
connections of its own, so a machine in a page sends its traffic through the server. In the terminal the machine uses the
computer's network and needs no server.

The server reads a folder that `subimago` writes, a project's `.subimago`. It changes nothing in it, serves no web app and runs no machines: those run in the
browsers of your users. The [installer](GETTING-STARTED.md#6-see-it-in-a-web-app) brings it if you ask for it, and it serves the
project it is started in. `make serve`, in this repository, starts one together with the [demo app](../examples/demo).

- **Anybody who can reach the server can read every layer in its folder.** Give it a folder of its own if some are not for everybody.
- **The network is off until the app asks for it** (`network: true` in the SDK), and the server only gives it to pages on its own computer
  until you name your app: `--app https://app.example`. `--no-network` turns it off for all. Read [who may use
  it](RELAY.md#who-may-use-it) before others can reach your server.
- It speaks plain HTTP. For the internet, put a web server with HTTPS in front of it: a page on https cannot use it otherwise.
- To run several cores at once, the *app's* host has to send [two headers](SMP.md).

### Without `subimago-server`

If your machines need no network, the kernel and the layers are only files, and any web host that allows other sites to read them will do:
give `Machine.boot()` their addresses, and `readStack()` the digests of the layers instead of asking the server which there are. Each layer's
files have to be under `blob/`, named by their digests.

A machine can read the values you give it and, with a network, send them anywhere. Only give them to layers you trust.
