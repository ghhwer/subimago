//! Template files: a public layer carries a file with placeholders, and whoever mounts it supplies
//! the values. The filled-in file exists only in memory. See docs/STORAGE.md.

use std::collections::BTreeMap;

/// A placeholder is `{{subimago:NAME}}`.
const OPEN: &[u8] = b"{{subimago:";
const CLOSE: &[u8] = b"}}";

/// Largest template file, before filling in.
pub const MAX_TEMPLATE: u64 = 1 << 20;
/// Largest value of one parameter.
pub const MAX_VALUE: usize = 64 << 10;
/// Most bytes all filled-in files of a stack may take: a small template can repeat a large value.
pub const MAX_RENDERED: usize = 16 << 20;
/// Values shorter than this are not searched for at commit: they turn up by chance.
pub const MIN_SEARCHED: usize = 8;

/// Values by parameter name. They are treated as secrets: never stored, never printed.
#[derive(Default, Clone)]
pub struct Params(BTreeMap<String, Vec<u8>>);

impl std::fmt::Debug for Params {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.debug_set().entries(self.0.keys()).finish()
    }
}

/// `[A-Za-z_][A-Za-z0-9_]*`, at most 64 bytes.
pub fn valid_param(name: &str) -> bool {
    name.len() <= 64 && name.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_') && name.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_')
}

impl Params {
    pub fn insert(&mut self, name: &str, value: Vec<u8>) -> Result<(), String> {
        if !valid_param(name) {
            return Err(format!("bad parameter name {name:?}"));
        }
        if value.is_empty() || value.len() > MAX_VALUE {
            return Err(format!("the value of {name} is empty or longer than {MAX_VALUE} bytes"));
        }
        if self.has(name) {
            return Err(format!("parameter {name} is given twice"));
        }
        self.0.insert(name.into(), value);
        Ok(())
    }

    pub fn names(&self) -> impl Iterator<Item = &str> {
        self.0.keys().map(|k| k.as_str())
    }

    /// Those of them that are among `names`.
    pub fn only(&self, names: &[String]) -> Params {
        Params(self.0.iter().filter(|(k, _)| names.contains(k)).map(|(k, v)| (k.clone(), v.clone())).collect())
    }

    pub fn has(&self, name: &str) -> bool {
        self.0.contains_key(name)
    }

    /// Whether `data` holds one of the values as it is. An encoded or split value is not found.
    pub fn found_in(&self, data: &[u8]) -> bool {
        self.0.values().filter(|v| v.len() >= MIN_SEARCHED).any(|v| data.windows(v.len()).any(|w| w[0] == v[0] && w == &v[..]))
    }
}

fn find(data: &[u8], what: &[u8]) -> Option<usize> {
    data.windows(what.len()).position(|w| w == what)
}

/// Call `text` for each stretch of plain text and `param` for each placeholder, in order.
fn scan<'a>(mut data: &'a [u8], mut each: impl FnMut(&'a [u8], Option<&'a str>) -> Result<(), String>) -> Result<(), String> {
    while let Some(i) = find(data, OPEN) {
        let rest = &data[i + OPEN.len()..];
        // The name is short, so do not look far for its end.
        let n = find(&rest[..rest.len().min(64 + CLOSE.len())], CLOSE).ok_or("a placeholder is not closed")?;
        let name = std::str::from_utf8(&rest[..n]).ok().filter(|n| valid_param(n)).ok_or("a placeholder has a bad name")?;
        each(&data[..i], Some(name))?;
        data = &rest[n + CLOSE.len()..];
    }
    each(data, None)
}

/// The parameters a template uses, sorted.
pub fn params_of(template: &[u8]) -> Result<Vec<String>, String> {
    let mut names = std::collections::BTreeSet::new();
    scan(template, |_, name| {
        names.extend(name.map(String::from));
        Ok(())
    })?;
    Ok(names.into_iter().collect())
}

/// Fill in a template, once: a value that looks like a placeholder stays as it is. `declared` are the
/// names the layer's manifest lists; `max` bounds the result.
pub fn render(template: &[u8], declared: &[String], params: &Params, max: usize) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    scan(template, |text, name| {
        let value = match name {
            Some(n) if !declared.iter().any(|d| d == n) => return Err(format!("it uses parameter {n}, which the layer does not declare")),
            Some(n) => params.0.get(n).ok_or_else(|| format!("no value for parameter {n}"))?.as_slice(),
            None => &[],
        };
        if out.len() + text.len() + value.len() > max {
            return Err("the filled-in files are too large".into());
        }
        out.extend_from_slice(text);
        out.extend_from_slice(value);
        Ok(())
    })?;
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn params(list: &[(&str, &str)]) -> Params {
        let mut p = Params::default();
        for (k, v) in list {
            p.insert(k, v.as_bytes().to_vec()).unwrap();
        }
        p
    }

    #[test]
    fn fills_in_once_and_verbatim() {
        let p = params(&[("A", "{{subimago:B}}"), ("B", "b")]);
        let decl = ["A".to_string(), "B".to_string()];
        let t = b"x={{subimago:A}} y={{subimago:B}}{{subimago:B}} {{other}}";
        assert_eq!(render(t, &decl, &p, 1000).unwrap(), b"x={{subimago:B}} y=bb {{other}}");
        assert_eq!(params_of(t).unwrap(), ["A", "B"]);
        assert_eq!(render(b"plain", &[], &p, 1000).unwrap(), b"plain");
    }

    #[test]
    fn bad_templates_are_refused() {
        let p = params(&[("A", "0123456789")]);
        let decl = ["A".to_string(), "C".to_string()];
        for t in ["{{subimago:A", "{{subimago:}}", "{{subimago:a b}}", "{{subimago:B}}", "{{subimago:C}}"] {
            assert!(render(t.as_bytes(), &decl, &p, 1000).is_err(), "{t}");
        }
        assert!(render("{{subimago:A}}".repeat(11).as_bytes(), &decl, &p, 100).is_err(), "too large");
    }

    #[test]
    fn values_are_checked_and_not_printed() {
        let mut p = params(&[("KEY", "hunter2hunter2")]);
        assert!(p.insert("KEY", b"x".to_vec()).is_err(), "twice");
        assert!(p.insert("E", vec![]).is_err(), "empty");
        assert!(p.insert("1A", b"x".to_vec()).is_err(), "bad name");
        assert_eq!(format!("{p:?}"), "{\"KEY\"}");
        assert!(p.found_in(b"a hunter2hunter2 b") && !p.found_in(b"hunter2"));
    }
}
