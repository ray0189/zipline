//! Everything that depends on the operating system.

#[cfg(windows)]
mod windows;
#[cfg(windows)]
pub use windows::*;

#[cfg(not(windows))]
mod linux;
#[cfg(not(windows))]
pub use linux::*;

use crate::backend::partial::is_temporary;

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Disk {
    Solid,
    Spinning,
    Network,
}

/// Turn a name into one that is valid and safe on Windows.
pub fn windows_name(name: &str) -> String {
    let s: String = name
        .chars()
        .map(|c| if c.is_control() || r#"<>:"/\|?*"#.contains(c) { '_' } else { c })
        .collect();
    let trimmed = s.trim_end_matches(['.', ' ']);
    let mut s = if trimmed.len() < s.len() { format!("{trimmed}_") } else { s };
    // Device names such as `CON` or `com1.txt` cannot be used as file names.
    let stem = s.split('.').next().unwrap_or("").trim_end().to_ascii_uppercase();
    let numbered = (stem.starts_with("COM") || stem.starts_with("LPT"))
        && stem.chars().count() == 4
        && stem.ends_with(|c: char| c.is_ascii_digit() || "¹²³".contains(c));
    // Names of unfinished transfers: a server must not be able to plant parts of a later one.
    if numbered || is_temporary(&s) || matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$") {
        s.insert(0, '_');
    }
    if s.is_empty() { "_".into() } else { s }
}

/// Turn a name into one that is valid and safe on Linux.
pub fn linux_name(name: &str) -> String {
    let mut s = crate::backend::clean_unix_name(name);
    if is_temporary(&s) {
        s.insert(0, '_');
    }
    s
}
