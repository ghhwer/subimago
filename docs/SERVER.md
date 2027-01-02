# Run a server

This page is for whoever runs the server that web apps get their machines from. Making releases is another job, with another program: see
[Make a release](RELEASES.md).

`subimago-server` does two things: it keeps the releases that are pushed to it and gives them to apps, and it gives the machines in those apps a
network. It makes no layers, knows no projects, runs no machines and does not serve your app.

## Install it

On Linux or macOS. It needs neither root nor the command line `subimago`:

```sh
curl -fsSL https://github.com/ghhwer/subimago/releases/latest/download/install.sh | sh -s -- --server
```

This one file is all that the server downloads. Kernels and layers arrive with the releases. To build it from source instead, run
`cargo build --release -p subimago-server` in this repository.

## Start it

```sh
subimago-server init       # makes its folder, and prints the token for pushing
subimago-server serve      # http://127.0.0.1:8787, until Ctrl-C
subimago-server list       # which releases it has, and their size
```

**Keep the token:** it is shown once, and whoever has it can push. `subimago-server token` makes another and ends the old one at once. Developers put it in
the environment variable `SUBIMAGO_PUSH_TOKEN`.

On your own computer that is all. `subimago push` in a project then goes to `http://127.0.0.1:8787`, just as it would to a server far away.

## On the internet

It speaks HTTP and listens on its own computer only. Put a web server with HTTPS in front, and name the apps that may use the network:

```sh
subimago-server serve --app https://app.example
```

With [Caddy](https://caddyserver.com), the web server's whole configuration is:

```
subimago.example {
  reverse_proxy 127.0.0.1:8787
}
```

To start it with the system, for example as `/etc/systemd/system/subimago-server.service`, after `useradd --system subimago` and copying the program to
`/usr/local/bin`:

```ini
[Unit]
Description=Subimago server
After=network-online.target
Wants=network-online.target

[Service]
User=subimago
StateDirectory=subimago-server
Environment=SUBIMAGO_SERVER_DATA=/var/lib/subimago-server
ExecStart=/usr/local/bin/subimago-server serve --app https://app.example
Restart=on-failure

[Install]
WantedBy=multi-user.target
```

Make the folder first, as that user: `sudo install -d -o subimago /var/lib/subimago-server`, then
`sudo -u subimago subimago-server init --data /var/lib/subimago-server`.

## Who may do what

| | Who |
|---|---|
| Read releases | everybody who can reach the server |
| Push releases | whoever has the push token, and never a web page |
| Use the network | pages on the server's own computer, or the apps you name |

### Who may use the network

Whoever can use it reaches the internet through your server, with its address. So reading releases does not give the right to it, and neither does the push
token:

| Option of `serve` | Lets in | Protects against |
|---|---|---|
| none | web pages on this computer (`localhost`), and programs that can reach the server | any other site that is open in your browser |
| `--app https://app.example`, one or more | pages of that app | other sites that use your server for their machines |
| `--network-token T` | whoever sends this token | everything without it, also programs that are not browsers |
| `--no-network` | nobody | |

`--app` goes by the `Origin` that browsers send, which a program can make up. A token in a public web app can be read by its visitors. So for an app that
everybody can open, neither keeps out someone who means to use your server: limit what machines can reach with `--allow-ports 80,443` and a firewall, and how
much with whatever is in front of the server.

Machines reach the public internet only. `--allow-private` lets them reach the server's own network too: it is for developing, never for a server that others
can reach. `--allow-udp false` turns off UDP and ping.

## What it stores

In `~/.local/share/subimago-server`, or what `--data` or `SUBIMAGO_SERVER_DATA` says:

```
server.toml                       the format of this folder, and a hash of the push token
blobs/                            kernels, layers and their data, each once however many releases use it
releases/acme/python/0.1.0        a small text file that says what the release is made of
removed/acme/python/0.0.9         a release that was removed, so that its version is not used again
incoming/                         files on their way
```

There is no database: a copy of the folder is a backup. Back up `releases` before `blobs`, so that the copy has all that its releases need.

On Linux, a push ends with writing everything to the disk that waits for it on the same filesystem, also what other programs wrote. If they write a lot,
pushes wait for that: give the folder a filesystem of its own.

If a file on the disk is damaged, apps notice and refuse it; pushing the
same version again repairs it.

## Make room

```sh
subimago-server remove acme/python@0.1.0    # asks first; --yes does not
subimago-server prune --dry-run             # what the next one would delete
subimago-server prune
```

`remove` withdraws a release at once: apps cannot get it any more, but a browser that kept a copy still has that. **Its version cannot be pushed
again**, not even with the same contents. If it was the newest, apps get the one before it. `@dev` can be removed too, and pushed again.

`prune` deletes the files that no release uses: those of removed releases, of a `@dev` that was replaced, and of pushes that did not finish. It leaves what
came or was still in use less than a day ago, because a push may be under way or an app still loading. If a release is damaged it
deletes nothing, and says which one.

Both are only for who has the server's folder: the push token does not allow them. Run them as the user that the server runs as, for example `sudo -u subimago
subimago-server prune --data /var/lib/subimago-server`. The server can go on running. **It does not prune by itself**: if you use `push --dev` a lot, run
`prune` once a day, for example with cron.
