use std::path::PathBuf;
use std::time::Duration;
use subimago_server::{releases, router, Apps, Config, Policy, Relay, Releases};

const USAGE: &str = "subimago-server keeps the releases that `subimago push` sends to it, and gives them to web apps, with a network for their
machines. It is a program of its own, for whoever runs a server: it makes no layers, knows no projects and serves no web app.

usage:
  subimago-server init                make the server's folder, and print the token for pushing, once
  subimago-server serve [OPTIONS]     run the server
  subimago-server list                the releases here
  subimago-server token               make another push token; the one before stops working at once
  subimago-server --version

  --data DIR          the server's folder, for each of these; default ~/.local/share/subimago-server (also: SUBIMAGO_SERVER_DATA)

serve:
  --listen ADDR       default 127.0.0.1:8787 (0.0.0.0:PORT: other computers can reach it). It speaks HTTP: on the internet, put a
                      proxy with HTTPS before it

The network. A machine gets one only if its web app asks for it.
  --app ORIGIN        a web app that may use it, such as https://app.example; can be given more than once. Default: those on
                      this computer. '*': any
  --network-token T   whoever uses it must send this (also: SUBIMAGO_NETWORK_TOKEN). Not the token for pushing
  --no-network        there is none
  --allow-private     machines may reach this computer and its local network (for developing only)
  --allow-ports LIST  only these ports, such as 80,443
  --allow-udp BOOL    UDP, and ping (runs this computer's `ping`); default true
  --idle-secs N       forget a machine that was silent for this long (default 120)";

fn env(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|v| !v.is_empty())
}

fn default_data() -> PathBuf {
    let set = |name| std::env::var_os(name).map(PathBuf::from).filter(|p| p.is_absolute());
    let share = set("XDG_DATA_HOME").or_else(|| Some(set("HOME")?.join(".local/share")));
    share.unwrap_or_else(|| die("there is no home directory: give --data DIR")).join("subimago-server")
}

fn main() {
    let mut args: Vec<String> = std::env::args().skip(1).collect();
    let command = if args.is_empty() { String::new() } else { args.remove(0) };
    match command.as_str() {
        "--version" | "-V" | "version" => return println!("subimago-server {}", env!("CARGO_PKG_VERSION")),
        "-h" | "--help" | "help" => return println!("{USAGE}"),
        "init" | "serve" | "list" | "token" => {}
        "" => die(USAGE),
        c => die(&format!("there is no command {c:?}\n\n{USAGE}")),
    }
    let mut data = env("SUBIMAGO_SERVER_DATA").map(PathBuf::from);
    if let Some(i) = args.iter().position(|a| a == "--data") {
        args.remove(i);
        data = Some(if i < args.len() { args.remove(i).into() } else { die("--data needs a value") });
    }
    let data = data.unwrap_or_else(default_data);
    if command != "serve" && !args.is_empty() {
        die(&format!("unknown option {}\n\n{USAGE}", args[0]));
    }
    // The token alone goes to stdout, for a script to keep.
    let show = |token: String| {
        eprintln!("The token for pushing, shown only now. Who has it can push to this server:");
        println!("{token}");
        eprintln!("In a project, `subimago push` takes it from the environment: SUBIMAGO_PUSH_TOKEN");
    };
    if command == "init" {
        let token = releases::init(&data).unwrap_or_else(|e| die(&e));
        eprintln!("The server's folder is {}. `subimago-server serve` runs it.", data.display());
        return show(token);
    }
    let releases = Releases::open(data).unwrap_or_else(|e| die(&e));
    match command.as_str() {
        "token" => show(releases.new_token().unwrap_or_else(|e| die(&e))),
        "list" => list(&releases).unwrap_or_else(|e| die(&e)),
        _ => serve(releases, args),
    }
}

fn size(bytes: u64) -> String {
    if bytes < 1_000_000 { format!("{} kB", bytes.div_ceil(1000)) } else { format!("{} MB", bytes.div_ceil(1_000_000)) }
}

fn list(r: &Releases) -> Result<(), String> {
    let names = r.names()?;
    for (name, (versions, dev)) in &names {
        for v in dev.then(|| "dev".to_string()).iter().chain(versions) {
            println!("{:<48}  {}", format!("{name}@{v}"), r.size(name, v).map_or_else(|e| format!("damaged: {e}"), size));
        }
    }
    let note = if names.is_empty() { "no releases yet: `subimago push` in a project sends one" } else { "what releases share is there once" };
    eprintln!("{} on this computer ({note})", size(r.used()?));
    Ok(())
}

#[tokio::main]
async fn serve(releases: Releases, args: Vec<String>) {
    let mut listen = "127.0.0.1:8787".to_string();
    let mut cfg = Config { token: env("SUBIMAGO_NETWORK_TOKEN"), ..Config::default() };
    let (mut policy, mut apps, mut network) = (Policy::default(), Apps::default(), true);
    let mut args = args.into_iter();
    while let Some(a) = args.next() {
        let mut val = || args.next().filter(|v| !v.is_empty()).unwrap_or_else(|| die(&format!("{a} needs a value")));
        match a.as_str() {
            "--listen" => listen = val(),
            "--app" => apps.allow(&val()).unwrap_or_else(|e| die(&e)),
            "--network-token" => cfg.token = Some(val()),
            "--no-network" => network = false,
            "--allow-private" => policy.allow_private = true,
            "--allow-udp" => cfg.allow_udp = val().parse().unwrap_or_else(|_| die("--allow-udp takes true or false")),
            "--allow-ports" => {
                let ports: Result<Vec<u16>, _> = val().split(',').map(|p| p.trim().parse()).collect();
                policy.allowed_ports = Some(ports.unwrap_or_else(|_| die("bad --allow-ports")));
            }
            "--idle-secs" => cfg.idle_timeout = Duration::from_secs(val().parse().unwrap_or_else(|_| die("bad --idle-secs"))),
            _ => die(&format!("unknown option {a}\n\n{USAGE}")),
        }
    }
    let listener = tokio::net::TcpListener::bind(&listen).await.unwrap_or_else(|e| die(&format!("{listen}: {e}")));
    let addr = listener.local_addr().unwrap_or_else(|e| die(&e.to_string()));
    releases.tidy(); // only now: another server may use the folder at this address
    if network && !addr.ip().is_loopback() && cfg.token.is_none() {
        eprintln!("subimago-server: other computers can reach {addr}, and there is no --network-token: any program there can use the network of this computer, whatever --app says");
    }
    let network = network.then(|| {
        cfg.policy = policy;
        let relay = Relay::new(cfg);
        relay.spawn_reaper();
        (relay, apps)
    });
    println!("subimago-server on http://{addr}/ ({})", if network.is_some() { "releases and network" } else { "releases, no network" });
    axum::serve(listener, router(releases, network)).await.unwrap_or_else(|e| die(&e.to_string()));
}

fn die(why: &str) -> ! {
    eprintln!("subimago-server: {why}");
    std::process::exit(2)
}
