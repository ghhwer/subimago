//! A program's help, as data: an overview of its commands, a page for each, and the command that a mistyped one is likely to be.

use crate::report::Report;
use crate::style::{commands, paint, Stream, Style};

/// What is typed or given, and what it does. Further lines of the second are indented like the first.
pub type Row = (&'static str, &'static str);

pub struct Command {
    pub name: &'static str,
    pub summary: &'static str,
    pub usage: &'static [Row],
    pub about: &'static str,
    /// Options, under titles.
    pub options: &'static [(&'static str, &'static [Row])],
    pub examples: &'static [&'static str],
}

pub struct Help {
    pub report: Report,
    pub about: &'static str,
    /// The overview: titles, each with the names of its commands.
    pub groups: &'static [(&'static str, &'static [&'static str])],
    pub commands: &'static [Command],
    /// Pages that are not commands: a name, what it is about, and its text.
    pub topics: &'static [(&'static str, &'static str, &'static str)],
    pub footer: &'static str,
}

fn heading(stream: Stream, text: &str) -> String {
    paint(stream, Style::Bold, text) + "\n"
}

fn rows(stream: Stream, rows: &[Row]) -> String {
    let width = rows.iter().map(|r| r.0.chars().count()).max().unwrap_or(0);
    let mut out = String::new();
    for (left, right) in rows {
        let mut lines = right.lines();
        let pad = " ".repeat(width - left.chars().count() + 3);
        out += &format!("  {}{pad}{}\n", paint(stream, Style::Cyan, left), commands(stream, lines.next().unwrap_or_default()));
        for more in lines {
            out += &format!("  {}{}\n", " ".repeat(width + 3), commands(stream, more));
        }
    }
    out
}

impl Help {
    pub fn find(&self, name: &str) -> Option<&Command> {
        self.commands.iter().find(|c| c.name == name)
    }

    pub fn overview(&self, stream: Stream) -> String {
        let program = self.report.0;
        let mut out = format!("{} · {}\n", paint(stream, Style::Bold, program), self.about);
        let width = self.commands.iter().map(|c| c.name.len()).max().unwrap_or(0);
        for (title, names) in self.groups {
            out += "\n";
            out += &heading(stream, title);
            for c in names.iter().filter_map(|n| self.find(n)) {
                out += &format!("  {}{}{}\n", paint(stream, Style::Cyan, c.name), " ".repeat(width - c.name.len() + 3), c.summary);
            }
        }
        out += &format!("\n{}\n", commands(stream, &format!("`{program} help COMMAND` says more about one.")));
        for (name, about, _) in self.topics {
            out += &format!("{}\n", commands(stream, &format!("`{program} help {name}` is about {about}.")));
        }
        if !self.footer.is_empty() {
            out += &format!("\n{}\n", commands(stream, self.footer));
        }
        out
    }

    fn command(&self, stream: Stream, c: &Command) -> String {
        let program = self.report.0;
        let mut out = format!("{} · {}\n\n", paint(stream, Style::Bold, &format!("{program} {}", c.name)), c.summary);
        out += &heading(stream, "Usage");
        out += &rows(stream, c.usage);
        if !c.about.is_empty() {
            out += &format!("\n{}\n", commands(stream, c.about));
        }
        for (title, options) in c.options {
            out += "\n";
            out += &heading(stream, title);
            out += &rows(stream, options);
        }
        if !c.examples.is_empty() {
            out += "\n";
            out += &heading(stream, "Examples");
            for e in c.examples {
                out += &format!("  {}\n", paint(stream, Style::Dim, e));
            }
        }
        out
    }

    /// The page of a command or a topic, or else the overview.
    pub fn page(&self, stream: Stream, name: Option<&str>) -> Result<String, String> {
        let Some(name) = name else { return Ok(self.overview(stream)) };
        if let Some(c) = self.find(name) {
            return Ok(self.command(stream, c));
        }
        match self.topics.iter().find(|t| t.0 == name) {
            Some((_, _, text)) => Ok(commands(stream, text) + "\n"),
            None => Err(self.unknown(name)),
        }
    }

    /// Print a page, as was asked for. Ends the program if there is none of this name.
    pub fn print(&self, name: Option<&str>) {
        match self.page(Stream::Out, name) {
            Ok(page) => print!("{page}"),
            Err(e) => self.report.die(&e),
        }
    }

    /// Why `name` is not a command, and what was likely meant.
    pub fn unknown(&self, name: &str) -> String {
        let program = self.report.0;
        let meant = match self.meant(name) {
            Some(m) => format!("Did you mean `{program} {m}`?"),
            None => format!("`{program} help` lists them"),
        };
        format!("there is no command {name:?}. {meant}")
    }

    /// A command spelled much like `name`, or one that has `name` as a subcommand.
    fn meant(&self, name: &str) -> Option<String> {
        let close = self.commands.iter().map(|c| (distance(name, c.name), c.name)).min().filter(|(d, n)| *d <= 2 && *d < n.len());
        let sub = self.commands.iter().find(|c| c.usage.iter().any(|u| u.0.split_whitespace().take(3).eq([program_of(u.0), c.name, name])));
        sub.map(|c| format!("{} {name}", c.name)).or(close.map(|(_, n)| n.into()))
    }
}

fn program_of(usage: &str) -> &str {
    usage.split_whitespace().next().unwrap_or_default()
}

/// How many letters must be added, taken or changed to make one word of the other.
fn distance(a: &str, b: &str) -> usize {
    let b: Vec<char> = b.chars().collect();
    let mut row: Vec<usize> = (0..=b.len()).collect();
    for (i, x) in a.chars().enumerate() {
        let mut before = std::mem::replace(&mut row[0], i + 1);
        for (j, y) in b.iter().enumerate() {
            let changed = before + usize::from(x != *y);
            before = row[j + 1];
            row[j + 1] = changed.min(row[j] + 1).min(before + 1);
        }
    }
    row[b.len()]
}

#[cfg(test)]
mod tests {
    use super::*;

    const HELP: Help = Help {
        report: Report("p"),
        about: "a program",
        groups: &[("Work", &["build", "layer"])],
        commands: &[
            Command { name: "build", summary: "make", usage: &[("p build X", "make X")], about: "", options: &[], examples: &[] },
            Command { name: "layer", summary: "layers", usage: &[("p layer list", "all")], about: "", options: &[], examples: &[] },
        ],
        topics: &[],
        footer: "",
    };

    #[test]
    fn a_mistake_is_answered_with_what_was_meant() {
        assert!(HELP.unknown("biuld").contains("`p build`"));
        assert!(HELP.unknown("list").contains("`p layer list`"));
        assert!(HELP.unknown("zzzzzz").contains("`p help`"));
        assert_eq!(distance("kitten", "sitting"), 3);
    }

    #[test]
    fn every_command_of_the_overview_is_there() {
        let page = HELP.page(Stream::Out, None).unwrap();
        assert!(page.contains("build   make") && page.contains("layer   layers"), "{page}");
        assert!(HELP.page(Stream::Out, Some("build")).unwrap().contains("p build X   make X"));
        assert!(HELP.page(Stream::Out, Some("x")).is_err());
    }
}
