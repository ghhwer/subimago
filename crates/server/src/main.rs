mod help;

use std::io::{stdin, IsTerminal};
use std::path::PathBuf;
use std::time::Duration;
use subimago_server::{releases, router, Apps, Config, Policy, Relay, Releases};
use subimago_term::format::{count, size, table};
use subimago_term::report::{result, Report};
use subimago_term::style::{commands, fancy, paint, Stream, Style};

const SAY: Report = help::HELP.report;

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
    if args.is_empty() {
        eprint!("{}", help::HELP.overview(Stream::Err));
        std::process::exit(2)
    }
    let command = args.remove(0);
    match command.as_str() {
        "--version" | "-V" | "version" => return println!("subimago-server {}", env!("CARGO_PKG_VERSION")),
        "-h" | "--help" | "help" => return help::HELP.print(args.first().map(String::as_str)),
        c if help::HELP.find(c).is_none() => die(&help::HELP.unknown(c)),
        _ => {}
    }
    if args.iter().any(|a| a == "--help" || a == "-h") {
        return help::HELP.print(Some(&command));
    }
    let mut data = env("SUBIMAGO_SERVER_DATA").map(PathBuf::from);
    if let Some(i) = args.iter().position(|a| a == "--data") {
        args.remove(i);
        data = Some(if i < args.len() { args.remove(i).into() } else { die("--data needs a value") });
    }
    let data = data.unwrap_or_else(default_data);
    let flag = match command.as_str() {
        "remove" => "--yes",
        "prune" => "--dry-run",
        _ => "",
    };
    let before = args.len();
    args.retain(|a| flag.is_empty() || a != flag);
    let flag = args.len() < before;
    let which = if command == "remove" && !args.is_empty() { args.remove(0) } else { String::new() };
    if command != "serve" && !args.is_empty() || which.starts_with('-') {
        die(&format!("unknown option {}: see `subimago-server help {command}`", args.first().unwrap_or(&which)));
    }
    // The token alone goes to stdout, for a script to keep.
    let show = |token: String| {
        eprintln!("The token for pushing, shown only now. Who has it can push to this server:");
        println!("{token}");
        eprintln!("In a project, `subimago push` takes it from the environment: SUBIMAGO_PUSH_TOKEN");
    };
    if command == "init" {
        let token = releases::init(&data).unwrap_or_else(|e| die(&e));
        eprintln!("{}", commands(Stream::Err, &format!("The server's folder is {}. `subimago-server serve` runs it.", data.display())));
        return show(token);
    }
    let releases = Releases::open(data).unwrap_or_else(|e| die(&e));
    match command.as_str() {
        "token" => show(releases.new_token().unwrap_or_else(|e| die(&e))),
        "list" => list(&releases).unwrap_or_else(|e| die(&e)),
        "remove" => remove(&releases, &which, flag).unwrap_or_else(|e| die(&e)),
        "prune" => {
            let p = releases.prune(!flag).unwrap_or_else(|e| die(&e));
            let kept = if p.recent > 0 { format!("; {} kept, because they came or were in use less than a day ago", p.recent) } else { String::new() };
            result(&format!("{}{} unused files, {}{kept}", if flag { "" } else { "removed " }, p.files, size(p.bytes)));
        }
        _ => serve(releases, args),
    }
}

fn list(r: &Releases) -> Result<(), String> {
    let names = r.names()?;
    let mut rows = vec![["RELEASE", "SIZE"].map(String::from)];
    for (name, (versions, dev)) in &names {
        for v in dev.then(|| "dev".to_string()).iter().chain(versions) {
            rows.push([format!("{name}@{v}"), r.size(name, v).map_or_else(|e| format!("damaged: {e}"), size)]);
        }
    }
    // The header is for a person: a script gets the releases alone.
    let header = usize::from(!fancy(Stream::Out) || rows.len() == 1);
    for line in table(Stream::Out, &rows, [Style::Cyan, Style::Plain]).iter().skip(header) {
        println!("{line}");
    }
    let note = if names.is_empty() { "no releases yet: `subimago push` in a project sends one" } else { "what releases share is there once" };
    let many = if fancy(Stream::Err) && rows.len() > 1 { format!("{} of {}, ", count(rows.len() - 1, "release"), count(names.len(), "name")) } else { String::new() };
    eprintln!("{}", paint(Stream::Err, Style::Dim, &format!("{many}{} on this computer ({note})", size(r.used()?))));
    Ok(())
}

fn remove(r: &Releases, which: &str, yes: bool) -> Result<(), String> {
    let (name, version) = which.split_once('@').ok_or("say which version to remove, such as acme/python@0.1.0")?;
    r.removable(name, version)?;
    if !yes {
        if !stdin().is_terminal() {
            return Err("nobody is here to ask: --yes removes it without".into());
        }
        let again = if version == "dev" { "" } else { ", and this version cannot be pushed again" };
        eprintln!("{} Apps cannot get it any more{again}. [y/N]", paint(Stream::Err, Style::Yellow, &format!("Remove {which}?")));
        let mut answer = String::new();
        stdin().read_line(&mut answer).map_err(|e| e.to_string())?;
        if !matches!(answer.trim(), "y" | "Y" | "yes") {
            return Err("nothing was removed".into());
        }
    }
    r.remove(name, version)?;
    result(&format!("removed {which}. `subimago-server prune` frees what only it used, from tomorrow on"));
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
            _ => die(&format!("unknown option {a}: see `subimago-server help serve`")),
        }
    }
    let listener = tokio::net::TcpListener::bind(&listen).await.unwrap_or_else(|e| die(&format!("{listen}: {e}")));
    let addr = listener.local_addr().unwrap_or_else(|e| die(&e.to_string()));
    releases.tidy(); // only now: another server may use the folder at this address
    if network && !addr.ip().is_loopback() && cfg.token.is_none() {
        SAY.warn(&format!("other computers can reach {addr}, and there is no --network-token: any program there can use the network of this computer, whatever --app says"));
    }
    let network = network.then(|| {
        cfg.policy = policy;
        let relay = Relay::new(cfg);
        relay.spawn_reaper();
        (relay, apps)
    });
    // A script reads the address from this line.
    println!("subimago-server on {} ({})", paint(Stream::Out, Style::Cyan, &format!("http://{addr}/")), if network.is_some() { "releases and network" } else { "releases, no network" });
    axum::serve(listener, router(releases, network)).await.unwrap_or_else(|e| die(&e.to_string()));
}

fn die(why: &str) -> ! {
    SAY.die(why)
}
