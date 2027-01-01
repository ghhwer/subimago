//! What `subimago-server help` says.

use subimago_term::help::{Command, Help, Row};
use subimago_term::report::Report;

const DATA: Row = ("--data DIR", "the server's folder; default ~/.local/share/subimago-server\n(also: SUBIMAGO_SERVER_DATA)");

pub const HELP: Help = Help {
    report: Report("subimago-server"),
    about: "keeps releases, and gives them to web apps",
    groups: &[("Run", &["init", "serve"]), ("Releases", &["list", "remove", "prune"]), ("Access", &["token"])],
    commands: &[
        Command {
            name: "init",
            summary: "make the server's folder",
            usage: &[("subimago-server init", "make the folder, and print the token for pushing, once")],
            about: "",
            options: &[("Options", &[DATA])],
            examples: &["subimago-server init"],
        },
        Command {
            name: "serve",
            summary: "run the server",
            usage: &[("subimago-server serve", "give releases to web apps, and a network to their machines")],
            about: "",
            options: &[
                ("Options", &[("--listen ADDR", "default 127.0.0.1:8787 (0.0.0.0:PORT: other computers can\nreach it). It speaks HTTP: on the internet, put a proxy with\nHTTPS before it"), DATA]),
                ("The network (a machine gets one only if its web app asks for it)", &[
                    ("--app ORIGIN", "a web app that may use it, such as https://app.example; can\nbe given more than once. Default: those on this computer.\n'*': any"),
                    ("--network-token T", "whoever uses it must send this (also:\nSUBIMAGO_NETWORK_TOKEN). Not the token for pushing"),
                    ("--no-network", "there is none"),
                    ("--allow-private", "machines may reach this computer and its local network\n(for developing only)"),
                    ("--allow-ports LIST", "only these ports, such as 80,443"),
                    ("--allow-udp BOOL", "UDP, and ping (runs this computer's `ping`); default true"),
                    ("--idle-secs N", "forget a machine that was silent for this long (default 120)"),
                ]),
            ],
            examples: &["subimago-server serve --app https://app.example --network-token secret"],
        },
        Command { name: "list", summary: "the releases here", usage: &[("subimago-server list", "each release and its size")], about: "", options: &[("Options", &[DATA])], examples: &[] },
        Command {
            name: "remove",
            summary: "withdraw a release",
            usage: &[("subimago-server remove NAME@VERSION", "apps cannot get it any more")],
            about: "Its version is not used again.",
            options: &[("Options", &[("--yes", "do not ask"), DATA])],
            examples: &["subimago-server remove acme/python@0.1.0"],
        },
        Command {
            name: "prune",
            summary: "delete files no release uses",
            usage: &[("subimago-server prune", "delete those that none has used for a day")],
            about: "",
            options: &[("Options", &[("--dry-run", "say what would go, and delete nothing"), DATA])],
            examples: &[],
        },
        Command {
            name: "token",
            summary: "make another push token",
            usage: &[("subimago-server token", "the one before stops working at once")],
            about: "",
            options: &[("Options", &[DATA])],
            examples: &[],
        },
    ],
    topics: &[],
    footer: "It is a program of its own, for whoever runs a server: it makes no layers, knows no\nprojects and serves no web app.",
};
