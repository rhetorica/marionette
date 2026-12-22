//! Chat logs, one file per source, in the instance's `logs` directory.
//!
//! Each line opens and closes its file: logrotate can then move the files
//! at any time without telling us.

use aurora_net::GroupMembership;
use std::collections::HashMap;
use std::fs;
use std::io::Write;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::PathBuf;
use uuid::Uuid;

pub struct ChatLog {
    /// None when logging is turned off.
    dir: Option<PathBuf>,
    /// Avatars, groups and conferences by id.
    names: HashMap<Uuid, String>,
    /// Lines to avatars whose name was asked for.
    waiting: HashMap<Uuid, Vec<String>>,
    failed: bool,
}

impl ChatLog {
    pub fn new(dir: Option<PathBuf>) -> std::io::Result<ChatLog> {
        if let Some(dir) = &dir {
            fs::DirBuilder::new().recursive(true).mode(0o700).create(dir)?;
        }
        Ok(ChatLog {
            dir,
            names: HashMap::new(),
            waiting: HashMap::new(),
            failed: false,
        })
    }

    pub fn name(&self, id: Uuid) -> Option<&str> {
        self.names.get(&id).map(String::as_str)
    }

    pub fn learn(&mut self, id: Uuid, name: &str) {
        if id.is_nil() || name.trim().is_empty() {
            return;
        }
        self.names.insert(id, name.to_owned());
        for line in self.waiting.remove(&id).unwrap_or_default() {
            self.append(&format!("im-{}", without_resident(name)), &line);
        }
    }

    pub fn learn_groups(&mut self, groups: &[GroupMembership]) {
        for group in groups {
            self.learn(group.id, &group.name);
        }
    }

    pub fn local(&mut self, text: &str) {
        self.append("local", &stamped(text));
    }

    /// Instant messages from scripted objects, which may have any name.
    pub fn object(&mut self, text: &str) {
        self.append("objects", &stamped(text));
    }

    pub fn avatar_said(&mut self, id: Uuid, name: &str, text: &str) {
        self.learn(id, name);
        self.append(&format!("im-{}", without_resident(name)), &stamped(text));
    }

    /// True when the name must be asked for first; `learn` then writes it.
    pub fn said_to_avatar(&mut self, id: Uuid, text: &str) -> bool {
        let line = stamped(text);
        if let Some(name) = self.names.get(&id) {
            self.append(&format!("im-{}", without_resident(name)), &line);
            return false;
        }
        self.waiting.entry(id).or_default().push(line);
        true
    }

    pub fn session(&mut self, id: Uuid, text: &str) {
        let name = self.names.get(&id).cloned().unwrap_or_else(|| id.to_string());
        self.append(&format!("group-{name}"), &stamped(text));
    }

    /// Writes what still waits for a name under the id instead.
    pub fn give_up_names(&mut self) {
        for (id, lines) in std::mem::take(&mut self.waiting) {
            for line in lines {
                self.append(&format!("im-{id}"), &line);
            }
        }
    }

    fn append(&mut self, source: &str, line: &str) {
        let Some(dir) = &self.dir else {
            return;
        };
        let path = dir.join(format!("{}.log", file_name(source)));
        let written = fs::OpenOptions::new()
            .append(true)
            .create(true)
            .mode(0o600)
            .open(&path)
            .and_then(|mut file| file.write_all(line.as_bytes()));
        // Once is enough: a full disk would otherwise fill the journal too.
        if let Err(e) = &written
            && !self.failed
        {
            eprintln!("marionette: chat log {}: {e}", path.display());
        }
        self.failed = written.is_err();
    }
}

fn stamped(text: &str) -> String {
    format!("{} {}\n", chrono::Local::now().format("%Y-%m-%d %H:%M:%S"), crate::clean(text))
}

fn without_resident(name: &str) -> &str {
    name.strip_suffix(" Resident").unwrap_or(name)
}

/// Names come from the grid: no way out of the directory, and no name too
/// long for the file system with logrotate's suffixes.
fn file_name(source: &str) -> String {
    let mut name = String::new();
    for c in source.chars() {
        let c = if c == '/' || c.is_control() { '_' } else { c };
        if name.len() + c.len_utf8() > 150 {
            break;
        }
        name.push(c);
    }
    name
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn file_names_stay_in_the_directory() {
        assert_eq!(file_name("group-../../etc/x\0"), "group-.._.._etc_x_");
        assert!(file_name(&"é".repeat(500)).len() <= 150);
    }

    #[test]
    fn a_line_waits_for_the_name() {
        let dir = std::env::temp_dir().join(format!("marionette-log-{}", std::process::id()));
        let mut log = ChatLog::new(Some(dir.clone())).unwrap();
        let (friend, stranger) = (Uuid::from_u128(7), Uuid::from_u128(8));
        assert!(log.said_to_avatar(friend, "me: one"));
        log.learn(friend, "Friend Resident");
        assert!(!log.said_to_avatar(friend, "me: two"));
        log.said_to_avatar(stranger, "me: three");
        log.give_up_names();
        let text = fs::read_to_string(dir.join("im-Friend.log")).unwrap();
        assert!(
            text.lines().count() == 2 && text.contains("me: one") && text.contains("me: two"),
            "{text}"
        );
        assert!(dir.join(format!("im-{stranger}.log")).exists());
        fs::remove_dir_all(dir).unwrap();
    }
}
