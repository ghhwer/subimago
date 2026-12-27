use std::path::PathBuf;
use std::time::Duration;
use subimago_server::{router, Apps, Config, Packages, Policy, Relay};

const USAGE: &str = "subimago-server [OPTIONS]

What a web app needs from a server to run machines: the kernel, the layers, and a network for the machines.
It serves no web app, and changes nothing in the store.

  --listen ADDR       default 127.0.0.1:8787 (0.0.0.0:PORT: other computers can reach it)
  --kernels DIR       the folder with the kernel; default ~/.subimago, where `subimago setup` puts it (also: SUBIMAGO_KERNELS)
  --store DIR         the folder with the layers; default `store` in that folder (also: SUBIMAGO_STORE)

The network. A machine gets one only if its web app asks for it.
  --app ORIGIN        a web app that may use it, such as https://app.example; can be given more than once. Default: those on
                      this computer. '*': any
  --token T           whoever uses it must send this (also: SUBIMAGO_SERVER_TOKEN)
  --no-network        there is none
  --allow-private     machines may reach this computer and its local network (for developing only)
  --allow-ports LIST  only these ports, such as 80,443
  --allow-udp BOOL    UDP, and ping (runs this computer's `ping`); default true
  --idle-secs N       forget a machine that was silent for this long (default 120)";

#[tokio::main]
async fn main() {
    let env = |name: &str| std::env::var(name).ok().filter(|v| !v.is_empty());
    let mut listen = "127.0.0.1:8787".to_string();
    let (mut kernels, mut store) = (env("SUBIMAGO_KERNELS").map(PathBuf::from), env("SUBIMAGO_STORE").map(PathBuf::from));
    let mut cfg = Config { token: env("SUBIMAGO_SERVER_TOKEN"), ..Config::default() };
    let (mut policy, mut apps, mut network) = (Policy::default(), Apps::default(), true);
    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        let mut val = || args.next().filter(|v| !v.is_empty()).unwrap_or_else(|| die(&format!("{a} needs a value")));
        match a.as_str() {
            "--listen" => listen = val(),
            "--kernels" => kernels = Some(val().into()),
            "--store" => store = Some(val().into()),
            "--app" => apps.allow(&val()).unwrap_or_else(|e| die(&e)),
            "--token" => cfg.token = Some(val()),
            "--no-network" => network = false,
            "--allow-private" => policy.allow_private = true,
            "--allow-udp" => cfg.allow_udp = val().parse().unwrap_or_else(|_| die("--allow-udp takes true or false")),
            "--allow-ports" => {
                let ports: Result<Vec<u16>, _> = val().split(',').map(|p| p.trim().parse()).collect();
                policy.allowed_ports = Some(ports.unwrap_or_else(|_| die("bad --allow-ports")));
            }
            "--idle-secs" => cfg.idle_timeout = Duration::from_secs(val().parse().unwrap_or_else(|_| die("bad --idle-secs"))),
            "--version" => return println!("subimago-server {}", env!("CARGO_PKG_VERSION")),
            "-h" | "--help" => return println!("{USAGE}"),
            _ => die(&format!("unknown option {a}\n\n{USAGE}")),
        }
    }
    let kernels = kernels.or_else(|| Some(PathBuf::from(env("HOME")?).join(".subimago"))).unwrap_or_else(|| die("there is no HOME: give --kernels DIR"));
    let packages = Packages::new(kernels.clone(), store.unwrap_or_else(|| kernels.join("store")));
    for file in packages.lacking() {
        eprintln!("subimago-server: {} is not there, so machines cannot start (`subimago setup` gets the kernel and the bases)", file.display());
    }
    let listener = tokio::net::TcpListener::bind(&listen).await.unwrap_or_else(|e| die(&format!("{listen}: {e}")));
    let addr = listener.local_addr().unwrap_or_else(|e| die(&e.to_string()));
    if network && !addr.ip().is_loopback() && cfg.token.is_none() {
        eprintln!("subimago-server: other computers can reach {addr}, and there is no --token: any program there can use the network of this computer, whatever --app says");
    }
    let network = network.then(|| {
        cfg.policy = policy;
        let relay = Relay::new(cfg);
        relay.spawn_reaper();
        (relay, apps)
    });
    println!("subimago-server on http://{addr}/ ({})", if network.is_some() { "layers and network" } else { "layers, no network" });
    axum::serve(listener, router(packages, network)).await.unwrap_or_else(|e| die(&e.to_string()));
}

fn die(why: &str) -> ! {
    eprintln!("subimago-server: {why}");
    std::process::exit(2)
}
