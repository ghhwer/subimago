use std::time::Duration;
use subimago_relay::{router, Config, Policy, Relay};

const USAGE: &str = "subimago-relay [--listen ADDR] [--token T] [--allow-private] [--allow-ports 80,443] [--allow-udp true|false] [--idle-secs N]

  --listen ADDR       default 127.0.0.1:8787 (use 0.0.0.0:PORT to serve other machines)
  --token T           require 'Authorization: Bearer T' (also: SUBIMAGO_RELAY_TOKEN)
  --allow-private     allow loopback / RFC1918 / link-local targets (dev only!)
  --allow-ports LIST  restrict destination ports
  --allow-udp BOOL    UDP, and ping (runs this machine's `ping`); default true
  --idle-secs N       drop sessions idle this long (default 120)";

#[tokio::main]
async fn main() {
    let mut listen = "127.0.0.1:8787".to_string();
    let mut cfg = Config { token: std::env::var("SUBIMAGO_RELAY_TOKEN").ok(), ..Config::default() };
    let mut policy = Policy::default();
    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        let mut val = |name: &str| args.next().unwrap_or_else(|| die(&format!("{name} needs a value")));
        match a.as_str() {
            "--listen" => listen = val("--listen"),
            "--token" => cfg.token = Some(val("--token")),
            "--allow-private" => policy.allow_private = true,
            "--allow-udp" => cfg.allow_udp = val("--allow-udp").parse().unwrap_or_else(|_| die("--allow-udp takes true or false")),
            "--allow-ports" => {
                let ports: Result<Vec<u16>, _> = val("--allow-ports").split(',').map(|p| p.trim().parse()).collect();
                policy.allowed_ports = Some(ports.unwrap_or_else(|_| die("bad --allow-ports")));
            }
            "--idle-secs" => {
                let n: u64 = val("--idle-secs").parse().unwrap_or_else(|_| die("bad --idle-secs"));
                cfg.idle_timeout = Duration::from_secs(n);
            }
            "-h" | "--help" => return println!("{USAGE}"),
            other => die(&format!("unknown argument {other}\n{USAGE}")),
        }
    }
    cfg.policy = policy;
    if cfg.policy.allow_private {
        eprintln!("warning: --allow-private lets guests reach this machine's loopback and LAN");
    }
    if cfg.token.is_none() && !listen.starts_with("127.") && !listen.starts_with("localhost") {
        eprintln!("warning: listening on {listen} with no --token: anyone who can reach it can use it as a proxy");
    }

    let relay = Relay::new(cfg);
    relay.spawn_reaper();
    let listener = tokio::net::TcpListener::bind(&listen).await.unwrap_or_else(|e| die(&format!("bind {listen}: {e}")));
    eprintln!("subimago-relay listening on http://{listen}");
    axum::serve(listener, router(relay)).await.unwrap();
}

fn die(msg: &str) -> ! {
    eprintln!("{msg}");
    std::process::exit(2)
}
