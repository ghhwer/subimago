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

> The first version is not out yet. Until then, build it in this repository: `cargo build --release -p subimago-server` makes
> `target/release/subimago-server`.

This one file is all that the server downloads. Kernels and layers arrive with the releases.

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

Who may do what:

| | Who |
|---|---|
| Read releases | everybody who can reach the server |
| Push releases | whoever has the push token, and never a web page |
| Use the network | pages on the server's own computer, or the apps you name with `--app`. Read [who may use it](RELAY.md#who-may-use-it) first |

## What it stores

In `~/.local/share/subimago-server`, or what `--data` or `SUBIMAGO_SERVER_DATA` says:

```
server.toml                       the format of this folder, and a hash of the push token
blobs/                            kernels, layers and their data, each once however many releases use it
releases/acme/python/0.1.0        a small text file that says what the release is made of
incoming/                         files on their way
```

There is no database: a copy of the folder is a backup. Back up `releases` before `blobs`, so that the copy has all that its releases need.

**Releases cannot be removed yet**, so the folder only grows, also with each `push --dev`. If a file on the disk is damaged, apps notice and refuse it; pushing the
same version again repairs it.
