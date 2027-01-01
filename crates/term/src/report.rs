//! What a program says about what it does, on standard error: `name: message` in a log, and a symbol before the message on a terminal.
//! What it was asked for goes to standard output, with `result`.

use crate::style::{commands, fancy, paint, Stream, Style};

#[derive(Clone, Copy)]
pub struct Report(pub &'static str);

impl Report {
    fn say(&self, symbol: &str, style: Style, label: &str, message: &str) {
        if fancy(Stream::Err) {
            eprintln!("{} {label}{}", paint(Stream::Err, style, symbol), commands(Stream::Err, message));
        } else {
            eprintln!("{}: {message}", self.0);
        }
    }

    pub fn info(&self, message: &str) {
        self.say("·", Style::Dim, "", message);
    }

    /// The start of something that takes a while.
    pub fn step(&self, message: &str) {
        self.say("▸", Style::Cyan, "", message);
    }

    pub fn ok(&self, message: &str) {
        self.say("✓", Style::Green, "", message);
    }

    pub fn warn(&self, message: &str) {
        self.say("!", Style::Yellow, &paint(Stream::Err, Style::Yellow, "warning: "), message);
    }

    pub fn error(&self, message: &str) {
        self.say("✗", Style::Red, &paint(Stream::Err, Style::Red, "error: "), message);
    }

    pub fn die(&self, message: &str) -> ! {
        self.error(message);
        std::process::exit(2)
    }
}

/// What was done, on standard output: with a mark on a terminal, and as it is for a script.
pub fn result(message: &str) {
    if fancy(Stream::Out) {
        println!("{} {}", paint(Stream::Out, Style::Green, "✓"), commands(Stream::Out, message));
    } else {
        println!("{message}");
    }
}
