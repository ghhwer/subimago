//! What `subimago help` says.

use subimago_term::help::{Command, Help, Row};
use subimago_term::report::Report;

const STATE: Row = ("--state DIR", "the folder with the kernel and the layers; default .subimago\nin the project");
const PARAM: Row = ("--param NAME[=@FILE]", "a value the layer needs, from the environment variable NAME\nor from a file");
const LAYER: &str = "A LAYER is a name, a digest, or the first four or more characters of one. alpine and\nhello are bases, which are downloaded; alpine:3.25.1 is the one of that version.";

pub const HELP: Help = Help {
    report: Report("subimago"),
    about: "build and run Linux layers in a project's folder",
    groups: &[("Start", &["init", "sync"]), ("Work", &["build", "run", "layer"]), ("Share", &["push"]), ("Settings", &["remote", "config"])],
    commands: &[
        Command {
            name: "init",
            summary: "start a project",
            usage: &[("subimago init [DIR]", "start a project here, or in DIR")],
            about: "The first thing to do, as the other commands work in a project.",
            options: &[("Options", &[("--name NAME", "the project's name, such as acme/python; default: the\ndirectory's"), ("--state DIR", "where the kernel and the layers go, if not in .subimago")])],
            examples: &["subimago init my-app --name acme/python"],
        },
        Command {
            name: "sync",
            summary: "get the project's kernel and bases",
            usage: &[("subimago sync", "get what the project uses, as after a clone")],
            about: "The other commands get what they need too, and subimago.lock says which that was.",
            options: &[("Options", &[
                ("--upgrade", "go to the kernel and the bases that this version of Subimago\nwas released with, unless the project names a version"),
                ("--from DIR|ADDRESS", "where downloads are, if not at GitHub. The environment\nvariable SUBIMAGO_DOWNLOADS says it for all commands"),
                ("--force", "replace a kernel and bases that you built, or repair them"),
            ])],
            examples: &["subimago sync --upgrade"],
        },
        Command {
            name: "build",
            summary: "make layers from recipes",
            usage: &[("subimago build RECIPE", "make a layer, and print its digest"), ("subimago build [NAME...]", "make the project's layers, or some and\nwhat they start from")],
            about: "A guest with a network runs the recipe's commands, unless --no-net is given.",
            options: &[
                ("Options", &[("--name NAME", "name the new layer (with a RECIPE)"), ("--force", "do everything again; otherwise only what has changed, and\nwhat follows it"), PARAM, ("--no-net", "no network in the guest"), STATE]),
                ("The machine that builds (these win over the recipe's BUILD line)", &[("--mem MiB", "memory"), ("--disk MiB", "how much the guest can write"), ("--cores N", "cores"), ("--timeout SECONDS", "for each command")]),
            ],
            examples: &["subimago build hello.recipe --name greeting", "subimago build --force"],
        },
        Command {
            name: "run",
            summary: "boot a layer",
            usage: &[("subimago run LAYER", "boot it on this terminal; Ctrl-A x quits"), ("subimago run --bare BIN", "run a program without an operating system")],
            about: LAYER,
            options: &[
                ("Machine", &[("--mem MiB, --disk MiB", "memory, and how much the guest can write (256 each)"), ("--cores N", "cores that take turns"), ("--processes", "cores run at the same time, as processes (Linux)"), ("--quantum INSTR", "how long a core's turn is")]),
                ("Network (without it the guest has none)", &[("--net", "a network card"), ("--net-allow-private", "the guest may reach this computer and its local network"), ("--net-allow-ports LIST", "only these ports, such as 80,443"), ("--net-allow-udp BOOL", "UDP and ping")]),
                ("Data", &[PARAM, ("--commit", "save what changed as a new layer"), STATE]),
                ("For scripts", &[("--until TEXT", "exit once the guest has printed TEXT"), ("--fast-forward", "skip idle time"), ("--stats", "print instructions and time")]),
                ("Parts, instead of a LAYER", &[("--kernel FILE", "the kernel"), ("--initrd FILE", "its initramfs"), ("--append CMDLINE", "its command line"), ("--base DIGEST", "the lowest layer"), ("--layer DIGEST", "a layer on it; any number of them")]),
            ],
            examples: &["subimago run alpine", "subimago run alpine --net --commit"],
        },
        Command {
            name: "layer",
            summary: "list, show, name and remove layers",
            usage: &[
                ("subimago layer list", "what is here"),
                ("subimago layer show LAYER [--verify]", "one layer; --verify reads all its data"),
                ("subimago layer name LAYER NAME", "give it a name to call it by"),
                ("subimago layer unname NAME", "forget a name; the layer stays"),
                ("subimago layer remove LAYER...", "delete layers, with the data nothing\nelse uses"),
                ("subimago layer prune [--dry-run]", "delete what unfinished builds left\n(not while one is under way)"),
                ("subimago layer prune --builds", "delete the steps that builds saved"),
                ("subimago layer build DIR", "make a layer from a directory;\n--exclude PATH, --template PATH"),
            ],
            about: "The project's layers, on this computer: no server is asked or told. What others get is\na release, which `subimago push` makes of one.\n\nA LAYER is a name, a digest, or the first four or more characters of one. alpine and\nhello are bases, which are downloaded; alpine:3.25.1 is the one of that version.",
            options: &[("Options", &[STATE])],
            examples: &["subimago layer show alpine --verify"],
        },
        Command {
            name: "push",
            summary: "send releases to a server",
            usage: &[("subimago push [NAME...]", "make the project's releases, or some, and\nsend them to the remote")],
            about: "A release is a layer, what it was made on and the kernel, under the names and versions\nin subimago.toml. Apps run releases, never layers. The token that the server gave is\ntaken from the environment variable SUBIMAGO_PUSH_TOKEN.",
            options: &[("Options", &[("--dev", "as NAME@dev, which the next push --dev replaces: to try\nunfinished work in an app"), ("--remote ADDRESS", "another server, this time"), STATE])],
            examples: &["subimago push --dev"],
        },
        Command {
            name: "remote",
            summary: "set the server to push to",
            usage: &[("subimago remote set ADDRESS", "a subimago-server, for this project")],
            about: "Only that server is told anything, and only by push.",
            options: &[("Options", &[("--user", "for all projects")])],
            examples: &["subimago remote set https://releases.example"],
        },
        Command {
            name: "config",
            summary: "show or change settings",
            usage: &[("subimago config show", "the settings, and where each is set"), ("subimago config set KEY VALUE", "in the project's subimago.toml")],
            about: "`subimago help project` shows what that file holds.",
            options: &[("Options", &[("--user", "for all projects")])],
            examples: &["subimago config set build.cores 2"],
        },
    ],
    topics: &[("project", "subimago.toml", PROJECT)],
    footer: "Everything works on this computer, and no server has to run. Only this reaches out:\ngetting a kernel or a base, push, and a guest with a network.",
};

const PROJECT: &str = r#"A project is described in subimago.toml:

  [project]
  name = "acme/python"
  version = "0.1.0"
  [layers]
  python = "recipes/python.recipe"
  tools = "recipes/tools.recipe"            which may say FROM python
  [release]
  layer = "tools"                           what push releases, with all it was made on
  data = ["/home"]                          what belongs to who uses it, now and in later versions
  [releases."acme/python"]                  another release, with a name of its own; any number of them
  layer = "python"
  version = "1.2.0"                         if it is not the project's"#;
