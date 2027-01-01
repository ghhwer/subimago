//! Whether to decorate what goes to a stream, and how. https://no-color.org: NO_COLOR takes the colours away, and only those.

use std::io::IsTerminal;

#[derive(Clone, Copy)]
pub enum Stream {
    Out,
    Err,
}

#[derive(Clone, Copy)]
pub enum Style {
    Plain,
    Bold,
    Dim,
    Red,
    Green,
    Yellow,
    Cyan,
}

/// Whether a person reads it, on a terminal that can do more than plain text.
pub fn fancy(stream: Stream) -> bool {
    let terminal = match stream {
        Stream::Out => std::io::stdout().is_terminal(),
        Stream::Err => std::io::stderr().is_terminal(),
    };
    terminal && std::env::var_os("TERM").is_none_or(|t| t != "dumb")
}

pub fn colour(stream: Stream) -> bool {
    fancy(stream) && std::env::var_os("NO_COLOR").is_none_or(|v| v.is_empty())
}

pub fn paint(stream: Stream, style: Style, text: &str) -> String {
    if colour(stream) { wrap(style, text) } else { text.into() }
}

fn wrap(style: Style, text: &str) -> String {
    let code = match style {
        Style::Plain => return text.into(),
        Style::Bold => "1",
        Style::Dim => "2",
        Style::Red => "1;31",
        Style::Green => "32",
        Style::Yellow => "33",
        Style::Cyan => "36",
    };
    format!("\x1b[{code}m{text}\x1b[0m")
}

/// Colour what is between backticks: in a message that is what to type. The backticks stay, for where there is no colour.
pub fn commands(stream: Stream, text: &str) -> String {
    if colour(stream) { between(text) } else { text.into() }
}

fn between(text: &str) -> String {
    let parts: Vec<_> = text.split('`').collect();
    if parts.len() % 2 == 0 {
        return text.into(); // one without its pair
    }
    parts.iter().enumerate().map(|(i, p)| if i % 2 == 1 { wrap(Style::Cyan, p) } else { p.to_string() }).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_to_type_is_coloured() {
        assert_eq!(between("run `a b` now"), "run \x1b[36ma b\x1b[0m now");
        assert_eq!(between("a ` alone"), "a ` alone");
    }
}
