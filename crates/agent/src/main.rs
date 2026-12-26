//! The guest's side of the host's commands, terminals and file operations (the protocol: proto.rs).
//!
//! The initramfs starts it before the root's own init, so it does not depend on what the layers bring. It has a
//! thread for each stream. Only the host can open one: guest programs cannot reach it.

#[cfg(target_os = "linux")]
mod files;
#[cfg(target_os = "linux")]
mod run;
#[cfg(target_os = "linux")]
mod server;
#[cfg(all(test, target_os = "linux"))]
mod tests;

#[cfg(target_os = "linux")]
fn main() {
    if let Err(e) = server::listen() {
        eprintln!("subimago-agent: {e}");
        std::process::exit(1);
    }
}

#[cfg(not(target_os = "linux"))]
fn main() {
    eprintln!("subimago-agent runs in the guest, on Linux");
}
