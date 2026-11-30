//! Minimal reader/writer for the QSettings INI files KDE Connect keeps in
//! `~/.config/kdeconnect` (`config`, `trusted_devices`, plugin configs).
//!
//! Edits are line based: groups and keys this module does not touch stay
//! byte-for-byte as KDE Connect wrote them.

use std::path::{Path, PathBuf};

use anyhow::Context as _;

#[derive(Debug, Default)]
pub struct Ini {
    path: PathBuf,
    lines: Vec<String>,
}

impl Ini {
    /// Read `path`. A missing file is an empty document.
    pub fn read(path: &Path) -> anyhow::Result<Self> {
        let text = match std::fs::read_to_string(path) {
            Ok(text) => text,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
            Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
        };
        Ok(Self {
            path: path.to_path_buf(),
            lines: text.lines().map(str::to_owned).collect(),
        })
    }

    pub fn groups(&self) -> Vec<String> {
        self.lines.iter().filter_map(|l| group_name(l)).collect()
    }

    pub fn get(&self, group: &str, key: &str) -> Option<String> {
        let (start, end) = self.group_range(group)?;
        self.lines[start + 1..end].iter().find_map(|line| {
            let (k, v) = line.split_once('=')?;
            (k.trim() == key).then(|| unescape(v.trim()))
        })
    }

    /// Set one key, creating the group if needed. Other keys keep their lines.
    pub fn set(&mut self, group: &str, key: &str, value: &str) {
        let line = format!("{key}={}", escape(value));
        match self.group_range(group) {
            Some((start, end)) => {
                let existing = (start + 1..end).find(|&i| {
                    self.lines[i]
                        .split_once('=')
                        .is_some_and(|(k, _)| k.trim() == key)
                });
                match existing {
                    Some(i) => self.lines[i] = line,
                    None => {
                        // Insert after the group's last non-blank line.
                        let at = (start + 1..end)
                            .rev()
                            .find(|&i| !self.lines[i].trim().is_empty())
                            .map_or(start + 1, |i| i + 1);
                        self.lines.insert(at, line);
                    }
                }
            }
            None => {
                if self.lines.last().is_some_and(|l| !l.trim().is_empty()) {
                    self.lines.push(String::new());
                }
                self.lines.push(format!("[{group}]"));
                self.lines.push(line);
            }
        }
    }

    pub fn remove_group(&mut self, group: &str) -> bool {
        let Some((start, end)) = self.group_range(group) else {
            return false;
        };
        self.lines.drain(start..end);
        // Drop the blank line that only separated the removed group.
        while self.lines.last().is_some_and(|l| l.trim().is_empty()) {
            self.lines.pop();
        }
        true
    }

    /// Write through a temporary file in the same directory, then rename.
    /// The file keeps its permission bits.
    pub fn write(&self) -> anyhow::Result<()> {
        let dir = self
            .path
            .parent()
            .context("settings file has no parent directory")?;
        std::fs::create_dir_all(dir)?;
        let mut text = self.lines.join("\n");
        text.push('\n');
        let tmp = tempfile::NamedTempFile::new_in(dir)?;
        std::fs::write(tmp.path(), text)?;
        if let Ok(meta) = std::fs::metadata(&self.path) {
            std::fs::set_permissions(tmp.path(), meta.permissions())?;
        }
        tmp.persist(&self.path)
            .with_context(|| format!("writing {}", self.path.display()))?;
        Ok(())
    }

    /// Line range `[header, next header)` of a group.
    fn group_range(&self, group: &str) -> Option<(usize, usize)> {
        let start = self
            .lines
            .iter()
            .position(|l| group_name(l).as_deref() == Some(group))?;
        let end = (start + 1..self.lines.len())
            .find(|&i| group_name(&self.lines[i]).is_some())
            .unwrap_or(self.lines.len());
        Some((start, end))
    }
}

fn group_name(line: &str) -> Option<String> {
    let t = line.trim();
    t.strip_prefix('[')?.strip_suffix(']').map(str::to_owned)
}

/// Decode a QSettings value: quoted segments, `\n \t \r \\ \"` and `\xHHHH`.
pub fn unescape(raw: &str) -> String {
    let mut out = String::new();
    let mut chars = raw.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '"' => {}
            '\\' => match chars.next() {
                Some('n') => out.push('\n'),
                Some('t') => out.push('\t'),
                Some('r') => out.push('\r'),
                Some('x') => {
                    let mut hex = String::new();
                    while hex.len() < 4 && chars.peek().is_some_and(char::is_ascii_hexdigit) {
                        hex.extend(chars.next());
                    }
                    if let Some(ch) = u32::from_str_radix(&hex, 16).ok().and_then(char::from_u32) {
                        out.push(ch);
                    }
                }
                Some(other) => out.push(other),
                None => {}
            },
            _ => out.push(c),
        }
    }
    out
}

/// Encode like Qt 6 QSettings: UTF-8 kept as is, quoted when the value has
/// characters QSettings would otherwise read as a list or comment.
pub fn escape(value: &str) -> String {
    let plain = !value.is_empty()
        && value.trim() == value
        && !value
            .chars()
            .any(|c| matches!(c, ',' | ';' | '=' | '"' | '\\' | '#') || c.is_control());
    if plain {
        return value.to_owned();
    }
    let mut out = String::from('"');
    for c in value.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c.is_control() => out.push_str(&format!("\\x{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// `@ByteArray(...)` payload, as QSettings stores QByteArray values.
pub fn byte_array(value: &str) -> &str {
    value
        .strip_prefix("@ByteArray(")
        .and_then(|v| v.strip_suffix(')'))
        .unwrap_or(value)
}

#[cfg(test)]
mod tests {
    use super::*;

    const TRUSTED: &str = "[a973]\ncertificate=\"-----BEGIN CERTIFICATE-----\\nMIIB\\n-----END CERTIFICATE-----\\n\"\nname=V2201\ntype=phone\n\n[b]\nname=Other\n";

    fn doc(text: &str) -> (tempfile::TempDir, Ini) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("trusted_devices");
        std::fs::write(&path, text).unwrap();
        let ini = Ini::read(&path).unwrap();
        (dir, ini)
    }

    #[test]
    fn reads_kde_values() {
        let (_d, ini) = doc(TRUSTED);
        assert_eq!(ini.groups(), ["a973", "b"]);
        assert_eq!(ini.get("a973", "name").as_deref(), Some("V2201"));
        assert_eq!(
            ini.get("a973", "certificate").as_deref(),
            Some("-----BEGIN CERTIFICATE-----\nMIIB\n-----END CERTIFICATE-----\n")
        );
        assert_eq!(ini.get("b", "type"), None);
        assert_eq!(unescape(r"caf\xe9"), "café");
    }

    #[test]
    fn edits_keep_other_lines_and_round_trip() {
        let (_d, mut ini) = doc(TRUSTED);
        ini.set("c", "name", "Pixel, \"9\"");
        ini.set("b", "type", "tablet");
        assert!(ini.remove_group("a973"));
        ini.write().unwrap();
        let text = std::fs::read_to_string(&ini.path).unwrap();
        assert_eq!(
            text,
            "[b]\nname=Other\ntype=tablet\n\n[c]\nname=\"Pixel, \\\"9\\\"\"\n"
        );
        let again = Ini::read(&ini.path).unwrap();
        assert_eq!(again.get("c", "name").as_deref(), Some("Pixel, \"9\""));
    }

    #[test]
    fn byte_array_payload() {
        assert_eq!(byte_array("@ByteArray({\"a\":1})"), "{\"a\":1}");
        assert_eq!(byte_array("{}"), "{}");
    }
}
