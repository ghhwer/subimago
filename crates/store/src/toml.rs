//! The small part of TOML that our files need: sections, strings, whole numbers, and lists of strings on one line.

use std::path::Path;

/// Numbers are kept as they were written.
#[derive(Debug, Clone, PartialEq)]
pub enum Value {
    One(String),
    List(Vec<String>),
}

impl std::fmt::Display for Value {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        match self {
            Value::One(v) => f.write_str(v),
            Value::List(l) => f.write_str(&l.join(", ")),
        }
    }
}

/// `key = value` of a line, or the `[section]` it starts, or neither. `[releases."acme/python"]` is the section `releases.acme/python`.
pub enum Line {
    Section(String),
    Pair(String, Value),
    Nothing,
}

/// The text in quotes that `s` starts with, and what follows it. None if it starts with something else.
fn parse_text(s: &str) -> Result<Option<(String, &str)>, String> {
    const OPEN: &str = "the closing quote is missing";
    if let Some(text) = s.strip_prefix('\'') {
        return text.split_once('\'').map(|(v, rest)| Some((v.to_string(), rest))).ok_or(OPEN.into());
    }
    let Some(text) = s.strip_prefix('"') else { return Ok(None) };
    let (mut out, mut chars) = (String::new(), text.chars());
    loop {
        match chars.next().ok_or(OPEN)? {
            '"' => return Ok(Some((out, chars.as_str()))),
            '\\' => out.push(chars.next().filter(|c| matches!(c, '"' | '\\')).ok_or("only \\\" and \\\\ can follow a backslash; '...' takes text as it is")?),
            c => out.push(c),
        }
    }
}

/// The list after its `[`, and what follows it.
fn parse_list(s: &str) -> Result<(Vec<String>, &str), String> {
    let (mut out, mut s) = (Vec::new(), s.trim_start());
    loop {
        if let Some(rest) = s.strip_prefix(']') {
            return Ok((out, rest));
        }
        let (text, rest) = parse_text(s)?.ok_or("a list is written [\"a\", \"b\"], on one line")?;
        out.push(text);
        s = rest.trim_start();
        match s.strip_prefix(',') {
            Some(rest) => s = rest.trim_start(),
            None if s.starts_with(']') => {}
            None => return Err("a list is written [\"a\", \"b\"], on one line".into()),
        }
    }
}

/// The name of a section, whose last part can be in quotes. It has to be, as in all of TOML, if there is more in it than letters, digits, - and _.
fn parse_section(name: &str) -> Result<String, String> {
    let bare = |s: &str| s.bytes().all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b));
    let quoted = name.split_once('.').filter(|(_, own)| own.starts_with(['"', '\'']));
    let (first, own) = match quoted {
        Some((first, own)) => match parse_text(own)? {
            Some((own, "")) => (first, Some(own)),
            _ => return Err("unexpected text after the name in quotes".into()),
        },
        None => (name, None),
    };
    if !bare(first) {
        return Err("a section is written [name] or [name.\"acme/python\"]: a name with a slash goes in quotes".into());
    }
    Ok(own.map_or(first.into(), |own| format!("{first}.{own}")))
}

pub fn parse_line(line: &str) -> Result<Line, String> {
    let only_comment = |rest: &str| rest.trim_start().is_empty() || rest.trim_start().starts_with('#');
    let line = line.trim();
    if only_comment(line) {
        return Ok(Line::Nothing);
    }
    if let Some(rest) = line.strip_prefix('[') {
        let (name, rest) = rest.split_once(']').ok_or("a section is written [name]")?;
        return if only_comment(rest) { parse_section(name.trim()).map(Line::Section) } else { Err("unexpected text after the section".into()) };
    }
    let (key, value) = line.split_once('=').ok_or("expected key = value")?;
    let value = value.trim_start();
    let (value, rest) = if let Some((text, rest)) = parse_text(value)? {
        (Value::One(text), rest)
    } else if let Some(list) = value.strip_prefix('[') {
        let (list, rest) = parse_list(list)?;
        (Value::List(list), rest)
    } else {
        let end = value.find(|c: char| !c.is_ascii_digit()).unwrap_or(value.len());
        if end == 0 {
            return Err("a value is a \"text\", a whole number or a list of texts".into());
        }
        (Value::One(value[..end].into()), &value[end..])
    };
    if !only_comment(rest) {
        return Err("unexpected text after the value".into());
    }
    Ok(Line::Pair(key.trim().into(), value))
}

/// What a file says: the number of the line, `section.key` and the value.
pub fn pairs(text: &str, file: &Path) -> Result<Vec<(usize, String, Value)>, String> {
    let (mut section, mut out) = (String::new(), Vec::new());
    for (i, line) in text.lines().enumerate() {
        match parse_line(line).map_err(|e| format!("{}:{}: {e}", file.display(), i + 1))? {
            Line::Section(name) => section = name + ".",
            Line::Pair(key, value) => out.push((i + 1, section.clone() + &key, value)),
            Line::Nothing => {}
        }
    }
    Ok(out)
}
