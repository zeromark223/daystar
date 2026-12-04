//! `.env` files, as Bun used to load them: KEY=value lines, # comments, optional
//! quotes. Variables already in the environment win.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

pub fn parse(text: &str) -> Vec<(String, String)> {
    text.lines()
        .filter_map(|line| {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                return None;
            }
            let (key, value) = line.strip_prefix("export ").unwrap_or(line).split_once('=')?;
            let value = value.trim();
            let value = match value.as_bytes().first() {
                Some(q @ (b'"' | b'\'')) if value.len() >= 2 && value.as_bytes()[value.len() - 1] == *q => &value[1..value.len() - 1],
                // An unquoted value ends at a " #" comment.
                _ => value.split(" #").next().unwrap_or("").trim_end(),
            };
            Some((key.trim().to_string(), value.to_string()))
        })
        .collect()
}

/// The repository's .env: in the working directory, or next to the workspace.
fn find() -> Option<PathBuf> {
    let workspace = Path::new(env!("CARGO_MANIFEST_DIR")).join("../.env");
    [PathBuf::from(".env"), workspace].into_iter().find(|p| p.is_file())
}

fn file() -> &'static HashMap<String, String> {
    static FILE: OnceLock<HashMap<String, String>> = OnceLock::new();
    FILE.get_or_init(|| find().and_then(|p| std::fs::read_to_string(p).ok()).map(|t| parse(&t).into_iter().collect()).unwrap_or_default())
}

/// A variable from the environment, else from .env; empty counts as unset.
pub fn var(name: &str) -> Option<String> {
    std::env::var(name).ok().or_else(|| file().get(name).cloned()).filter(|v| !v.is_empty())
}

/// Puts .env's variables in the process environment (those not set already).
///
/// # Safety
/// Call before any other thread starts (it uses `std::env::set_var`).
pub unsafe fn load() -> Option<PathBuf> {
    let path = find()?;
    for (k, v) in file() {
        if std::env::var_os(k).is_none() {
            unsafe { std::env::set_var(k, v) };
        }
    }
    Some(path)
}

#[cfg(test)]
mod tests {
    #[test]
    fn parses_lines_comments_and_quotes() {
        let got = super::parse("# c\nA=1\n export B = two words # note\nC=\"x # y\"\nD='q'\nbad line\nE=");
        let want: Vec<(String, String)> =
            [("A", "1"), ("B", "two words"), ("C", "x # y"), ("D", "q"), ("E", "")].iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
        assert_eq!(got, want);
    }
}
