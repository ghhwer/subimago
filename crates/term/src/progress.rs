//! A line that says how a wait goes and for how long, so that it does not look like a hang. On a terminal only, and gone when the wait is
//! over. Whoever waits writes nothing else to standard error meanwhile.

use crate::format::{rate, size};
use crate::style::{fancy, paint, Stream, Style};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::time::{Duration, Instant};

const FRAMES: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
const BAR: u64 = 20;
const TICK: Duration = Duration::from_millis(100);

/// What is being waited for, and how much of it is there, if that is known.
pub struct Status {
    pub what: String,
    /// Bytes done, and of how many.
    pub bytes: Option<(u64, Option<u64>)>,
}

impl Status {
    pub fn of(what: impl Into<String>) -> Self {
        Self { what: what.into(), bytes: None }
    }
}

/// Do `work`, and show `status` until it is done.
pub fn wait<T>(status: impl Fn() -> Status + Sync, work: impl FnOnce() -> T) -> T {
    if !fancy(Stream::Err) {
        return work();
    }
    let (done, began) = (mpsc::channel::<()>(), Instant::now());
    std::thread::scope(|scope| {
        let (stop, stopped, status) = (done.0, done.1, &status);
        scope.spawn(move || {
            // Nothing for what is over at once.
            let (mut frame, mut drawn) = (0, false);
            while let Err(RecvTimeoutError::Timeout) = stopped.recv_timeout(TICK) {
                frame += 1;
                if frame > 2 {
                    let spinner = paint(Stream::Err, Style::Cyan, FRAMES[frame % FRAMES.len()]);
                    eprint!("\r\x1b[K{spinner} {}", line(&status(), began.elapsed()));
                    drawn = true;
                }
            }
            if drawn {
                eprint!("\r\x1b[K");
            }
        });
        let out = work();
        drop(stop);
        out
    })
}

fn line(status: &Status, took: Duration) -> String {
    // How fast it goes, once something has got through.
    let speed = match status.bytes {
        Some((done, _)) if done > 0 => format!("{}  ", rate(done, took)),
        _ => String::new(),
    };
    let time = paint(Stream::Err, Style::Dim, &format!("{speed}{}s", took.as_secs()));
    match status.bytes {
        None => format!("{}  {time}", status.what),
        Some((done, None)) => format!("{}  {}  {time}", status.what, size(done)),
        Some((done, Some(total))) => {
            let done = done.min(total);
            let (full, percent) = (done * BAR / total.max(1), done * 100 / total.max(1));
            let bar = paint(Stream::Err, Style::Cyan, &"━".repeat(full as usize)) + &paint(Stream::Err, Style::Dim, &"─".repeat((BAR - full) as usize));
            format!("{}  {bar}  {} of {}  {percent}%  {time}", status.what, size(done), size(total))
        }
    }
}
