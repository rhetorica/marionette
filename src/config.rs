//! The instance directory: `config.toml`, written by the operator, and
//! `credentials.toml`, written by Marionette after a successful login.

use crate::api::access::Token;
use crate::api::http::Http;
use crate::travel::Place;
use serde::{Deserialize, Serialize};
use std::io::{ErrorKind, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

#[derive(Debug, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    /// "First Last" or a single username. Asked for when empty.
    pub username: String,
    /// "last", "home" or "Region/x/y/z".
    pub start: String,
    pub login_uri: String,
    /// How far away the simulator should tell us about objects, in metres.
    pub draw_distance: f32,
    /// The most the simulator may send, in kb/s (100 to 10000).
    pub bandwidth_kbps: f32,
    /// Also connect to the neighbouring regions.
    pub neighbours: bool,
    /// Come back by itself when the connection is lost.
    pub reconnect: bool,
    /// After a kick, log in again this many minutes later; 0 to stay out.
    /// A kick is also what a login from elsewhere looks like.
    pub kick_retry: u64,
    /// After a login that ended in another region, go back to the last one.
    pub return_after_login: bool,
    /// Seconds between attempts to get back to a region.
    pub return_retry: u64,
    /// "Region/x/y/z" to wait in while our region restarts; empty to stay.
    pub evacuate_to: String,
    /// Keep chat in `logs`, one file per source.
    pub chat_logs: bool,
    /// Print CPU and memory use this often, in seconds; 0 for never.
    pub stats_interval: u64,
    /// Hosts, besides Linden Lab's, that answers and events may be sent to.
    pub callback_hosts: Vec<String>,
    /// Who may use the API, by instant message or HTTP.
    pub token: Vec<Token>,
    /// The API's web server; none without this section.
    pub http: Option<Http>,
    /// Permit a plain-http `login_uri` (local test grids only).
    pub allow_unencrypted_login: bool,
}

impl Default for Config {
    fn default() -> Self {
        Config {
            username: String::new(),
            start: "last".into(),
            login_uri: aurora_net::login::SL_MAIN_GRID.into(),
            draw_distance: 32.0,
            bandwidth_kbps: 500.0,
            neighbours: false,
            reconnect: true,
            kick_retry: 0,
            return_after_login: true,
            return_retry: 60,
            evacuate_to: String::new(),
            chat_logs: true,
            stats_interval: 0,
            callback_hosts: Vec::new(),
            token: Vec::new(),
            http: None,
            allow_unencrypted_login: false,
        }
    }
}

/// What a later unattended login needs. The hash works as the password does,
/// so the file is readable by its owner only.
#[derive(Debug, Default, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Credentials {
    pub username: String,
    pub password_hash: String,
    pub mfa_hash: String,
}

pub fn load<T: Default + for<'a> Deserialize<'a>>(path: &Path) -> Result<T, String> {
    match std::fs::read_to_string(path) {
        // The parser's full message quotes the line, which may be a secret.
        Ok(text) => toml::from_str(&text).map_err(|e: toml::de::Error| format!("{}: {}", path.display(), e.message())),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(T::default()),
        Err(e) => Err(format!("{}: {e}", path.display())),
    }
}

/// Where to go back to, kept while the bot is somewhere else, so that a
/// restart of the program does not strand it there.
#[derive(Debug, Default, Serialize, Deserialize)]
struct State {
    return_to: Option<Place>,
}

pub fn load_return(dir: &Path) -> Result<Option<Place>, String> {
    load::<State>(&dir.join("state.toml")).map(|state| state.return_to)
}

pub fn save_return(dir: &Path, place: Option<&Place>) -> std::io::Result<()> {
    write_private(dir, "state.toml", &State { return_to: place.cloned() })
}

pub fn load_config(dir: &Path) -> Result<Config, String> {
    load(&dir.join("config.toml"))
}

pub fn load_credentials(dir: &Path) -> Result<Credentials, String> {
    load(&dir.join("credentials.toml"))
}

pub fn save_credentials(dir: &Path, credentials: &Credentials) -> std::io::Result<()> {
    write_private(dir, "credentials.toml", credentials)
}

/// Replaces a file in one step, readable by its owner only.
pub fn write_private(dir: &Path, name: &str, value: &impl Serialize) -> std::io::Result<()> {
    let text = toml::to_string(value).map_err(std::io::Error::other)?;
    let temporary = dir.join(format!("{name}.new"));
    match std::fs::remove_file(&temporary) {
        Err(e) if e.kind() != ErrorKind::NotFound => return Err(e),
        _ => {}
    }
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&temporary)?;
    file.write_all(text.as_bytes())?;
    file.sync_all()?;
    std::fs::rename(&temporary, dir.join(name))
}
