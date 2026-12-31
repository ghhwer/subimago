//! Sizes, ages and tables.

use crate::style::{paint, Stream, Style};
use std::time::{Duration, SystemTime};

pub fn size(bytes: u64) -> String {
    match bytes {
        0..=999 => format!("{bytes} B"),
        1_000..=999_999 => format!("{:.0} kB", bytes as f64 / 1e3),
        1_000_000..=999_999_999 => format!("{:.0} MB", bytes as f64 / 1e6),
        _ => format!("{:.1} GB", bytes as f64 / 1e9),
    }
}

pub fn rate(bytes: u64, took: Duration) -> String {
    format!("{}/s", size((bytes as f64 / took.as_secs_f64().max(0.001)) as u64))
}

/// `1 layer`, `2 layers`.
pub fn count(n: usize, what: &str) -> String {
    format!("{n} {what}{}", if n == 1 { "" } else { "s" })
}

pub fn ago(t: SystemTime) -> String {
    let minutes = SystemTime::now().duration_since(t).unwrap_or_default().as_secs() / 60;
    let (n, unit) = match minutes {
        0 => return "just now".into(),
        1..=59 => (minutes, "minute"),
        60..=1439 => (minutes / 60, "hour"),
        _ => (minutes / 1440, "day"),
    };
    format!("{n} {unit}{} ago", if n == 1 { "" } else { "s" })
}

/// Columns as wide as their widest cell, two spaces apart. The first row is the header. `styles` says how each column looks.
pub fn table<const N: usize>(stream: Stream, rows: &[[String; N]], styles: [Style; N]) -> Vec<String> {
    let widths: Vec<usize> = (0..N).map(|i| rows.iter().map(|r| r[i].chars().count()).max().unwrap_or(0)).collect();
    let line = |(n, r): (usize, &[String; N])| {
        let last = r.iter().rposition(|cell| !cell.is_empty()).unwrap_or(0);
        let cells = r.iter().take(last + 1).enumerate().map(|(i, cell)| {
            let pad = if i == last { 0 } else { widths[i] - cell.chars().count() + 2 };
            // Painted before padding: the codes take no room.
            paint(stream, if n == 0 { Style::Dim } else { styles[i] }, cell) + &" ".repeat(pad)
        });
        cells.collect()
    };
    rows.iter().enumerate().map(line).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn columns_line_up_and_lines_end_at_their_last_word() {
        let rows = [["A", "B", "C"], ["long", "", "x"], ["y", "zz", ""]].map(|r| r.map(String::from));
        // Tests write to a pipe, so there are no colours.
        assert_eq!(table(Stream::Out, &rows, [Style::Plain; 3]), ["A     B   C", "long      x", "y     zz"]);
        assert_eq!([size(999), size(1_000), size(2_000_000)], ["999 B", "1 kB", "2 MB"]);
        assert_eq!(rate(3_000_000, Duration::from_secs(2)), "2 MB/s");
        assert_eq!([count(1, "file"), count(0, "file")], ["1 file", "0 files"]);
    }
}
