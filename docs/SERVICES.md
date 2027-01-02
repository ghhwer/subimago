# Services

What has to run for Subimago to work, who runs it, and what it gets to see.

**There is no Subimago account and no Subimago cloud.** Machines run where you start them: in your terminal, or in the browser of whoever opens
your page. No service runs them, and none of the ones below belongs to us but the downloads.

```mermaid
flowchart TB
  downloads["Downloads, on GitHub"] -- "a kernel or a base, when it is first used" --> cli["subimago, in a project<br>on the developer's computer"]
  cli -- "releases: subimago push" --> server["subimago-server"]
  host["Whatever hosts the web app"] --> page["The web app, with the SDK<br>and the machine, in a browser"]
  server <-- "releases, and a network if the app asks for it" --> page
  server <-.-> net(("Internet"))
```

| Service | Needed for | What it sees | Without it |
|---|---|---|---|
| **Downloads**, on GitHub | installing, and the first use of a version of the kernel or a base | that someone at your address downloads | [build from source](GETTING-STARTED.md#from-source). Nothing else ever asks them, a server included |
| **`subimago-server`** | web apps: the releases, and a network for the machines | which releases are loaded, never the [values they ask for](SDK.md#values-that-a-release-asks-for). With a network: where machines connect to, and all traffic that is not encrypted | a web app cannot start a machine, and there is nothing to push to. Everything else in a project works |
| **A host for the web app** | the app itself, as for any other app | what it sees of any app | no app |

**In the terminal you need none of them** once a project has its kernel and bases. A machine with a network uses your computer's own connection.

**For a web app you need a [`subimago-server`](SERVER.md)**, since a browser cannot open network connections for a machine. It is a program of its own, on your
computer or far away, and has only what was pushed to it: it never sees a project, and runs no machines.
