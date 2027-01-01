# Services

What has to run for Subimago to work, who runs it, and what it gets to see.

**There is no Subimago account and no Subimago cloud.** Machines run where you start them: in your terminal, or in the browser of whoever opens
your page. No service runs them, and none of the ones below belongs to us but the downloads.

```mermaid
flowchart LR
  downloads["Downloads on GitHub"]
  subgraph dev["The developer's computer"]
    cli["subimago, in a project"]
  end
  server["subimago-server"]
  host["Whatever hosts the web app"]
  subgraph browser["Browser"]
    page["The web app, with the SDK and the machine"]
  end
  net(("Internet"))
  downloads -- "a kernel or a base, when it is first used" --> cli
  cli -- "releases: subimago push" --> server
  host --> page
  server -- "releases" --> page
  page <-. "network, if the app asks for it" .-> server
  server <-.-> net
```

`subimago` and `subimago-server` are separate programs, installed separately. One makes releases, the other keeps and serves them. They can be on one computer or far
apart, and only talk when you push.

| Service | Needed for | What it sees | Without it |
|---|---|---|---|
| **Downloads**, on GitHub | installing, and the first use of a version of the kernel or a base | that someone at your address downloads | [build from source](GETTING-STARTED.md#from-source). Nothing else ever asks them, a server included |
| **`subimago-server`** | web apps: the releases, and a network for the machines | which releases are loaded, never the values of [layers that need a key](../README.md#layers-that-need-a-key). With a network: where machines connect to, and all traffic that is not encrypted | a web app cannot start a machine, and there is nothing to push to. Everything else in a project works |
| **A host for the web app** | the app itself, as for any other app | what it sees of any app | no app |

## In the terminal, nothing

Once a project has its kernel and bases, `subimago build`, `run` and `layer` need no service. A machine with a network (`run --net`, or a build without `--no-net`) uses your computer's own
connection.

## In a web app

**To serve Subimago in a web application you need `subimago-server`, for both the network and the releases.** A browser cannot open network
connections of its own, so a machine in a page sends its traffic through the server. In the terminal the machine uses the
computer's network and needs no server.

The server has a folder of its own with the releases that were pushed to it. It never sees a project or a layer that was not released, serves no web app and runs
no machines: those run in the browsers of your users. `make serve`, in this repository, starts one together with the [demo app](../examples/demo).

- **Anybody who can reach the server can read every release on it.** Only who has the push token can add one.
- **The network is off until the app asks for it** (`network: true` in the SDK), and the server only gives it to pages on its own computer
  until you name your app: `--app https://app.example`. `--no-network` turns it off for all. Read [who may use
  it](RELAY.md#who-may-use-it) before others can reach your server.
- It speaks plain HTTP. For the internet, put a web server with HTTPS in front of it: a page on https cannot use it otherwise.
- The *app's* host has to send [two headers](../README.md#the-sdk) with the page, or no machine boots in it.

[Run a server](SERVER.md) says how to install and run one, [Make a release](RELEASES.md) how to push to it.

A machine can read the values you give it and, with a network, send them anywhere. Only give them to releases you trust.
