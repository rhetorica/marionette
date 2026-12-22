//! Marionette, a lightweight scripted agent for Second Life.
//!
//! This is the first prototype: it logs in, stays connected, relays chat
//! between the grid and the terminal, and reports what it costs to run.

mod command;
mod config;
mod system;

use aurora_net::login::{LastExec, Platform, login_hash, unencrypted_server};
use aurora_net::{
    AgentControls, AssetConnections, ChatMessage, ChatType, InstantMessage, LoginRequest, NetClient, NetCommand, NetEvent, StartLocation,
};
use command::Command;
use config::{Config, Credentials};
use crossbeam_channel::{Receiver, after, never, select, tick, unbounded};
use glam::Vec3;
use std::io::{BufRead, IsTerminal, Write};
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::{Duration, Instant};
use uuid::Uuid;

const FIRST_RETRY: Duration = Duration::from_secs(15);
const LAST_RETRY: Duration = Duration::from_secs(600);
/// A session this long was a good one: the next retry starts short again.
const SETTLED: Duration = Duration::from_secs(300);
/// The session itself gives up on the grid's logout reply after 6 s.
const LOGOUT_LIMIT: Duration = Duration::from_secs(8);

/// Instant message dialogs (`EInstantMessage`).
const IM_NORMAL: u8 = 0;
const IM_GROUP_OR_CONFERENCE: u8 = 17;
const IM_FROM_OBJECT: u8 = 19;
const IM_TYPING: [u8; 2] = [41, 42];

fn main() -> ExitCode {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("warn")).init();
    let mut args = std::env::args_os().skip(1);
    let (Some(dir), None) = (args.next(), args.next()) else {
        eprintln!("usage: marionette INSTANCE_DIRECTORY");
        return ExitCode::from(2);
    };
    if dir == "--help" || dir == "-h" {
        println!("usage: marionette INSTANCE_DIRECTORY\n\nOnce logged in:\n{}", command::HELP);
        return ExitCode::SUCCESS;
    }
    match Bot::new(PathBuf::from(dir)).and_then(Bot::run) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("marionette: {e}");
            ExitCode::FAILURE
        }
    }
}

/// One line of output. What came from the grid cannot drive the terminal,
/// nor pass a second line off as somebody else's.
fn show(line: &str) {
    let mut clean = String::with_capacity(line.len());
    for c in line.chars() {
        match c {
            '\n' => clean.push_str("\n         "),
            c if c.is_control() => clean.push('\u{fffd}'),
            c => clean.push(c),
        }
    }
    // A closed pipe is no reason to drop the connection.
    let _ = writeln!(std::io::stdout(), "{} {clean}", chrono::Local::now().format("%H:%M:%S"));
}

fn ask(question: &str) -> Result<String, String> {
    print!("{question}");
    std::io::stdout().flush().map_err(|e| e.to_string())?;
    let mut line = String::new();
    match std::io::stdin().read_line(&mut line) {
        Ok(0) => Err("input closed".into()),
        Ok(_) => Ok(line.trim().to_owned()),
        Err(e) => Err(e.to_string()),
    }
}

struct Bot {
    dir: PathBuf,
    config: Config,
    credentials: Credentials,
    net: NetClient,
    ids: (String, String),
    /// We may ask questions: a terminal, and nobody else reads it yet.
    interactive: bool,
    /// For the next login only.
    mfa_token: String,
    agree_to_tos: bool,
    read_critical: bool,

    online_since: Option<Instant>,
    /// We were online before: go back to where that ended.
    resume: bool,
    quitting: bool,
    retry: Duration,
    region: String,
    position: Vec3,
    last_im_from: Option<Uuid>,
    teleport: Option<(Uuid, Vec3)>,
    /// Usage at the last report.
    measured: (Instant, Duration),
}

enum Next {
    Continue,
    LoginAgain,
    LoginLater(String),
    LogOut,
    Stop,
}

impl Bot {
    fn new(dir: PathBuf) -> Result<Bot, String> {
        if !dir.is_dir() {
            return Err(format!("{}: no such directory", dir.display()));
        }
        let config = config::load_config(&dir)?;
        let mut credentials = config::load_credentials(&dir)?;
        let interactive = std::io::stdin().is_terminal();
        if !config.username.is_empty() && !credentials.username.eq_ignore_ascii_case(&config.username) {
            credentials = Credentials {
                username: config.username.clone(),
                ..Default::default()
            };
        }
        aurora_proxy::install(aurora_proxy::Rule::direct());
        let net = NetClient::new(AssetConnections::Limited).map_err(|e| e.to_string())?;
        net.set_bandwidth(config.bandwidth_kbps);
        Ok(Bot {
            dir,
            config,
            credentials,
            net,
            ids: system::login_ids(),
            interactive,
            mfa_token: String::new(),
            agree_to_tos: false,
            read_critical: false,
            online_since: None,
            resume: false,
            quitting: false,
            retry: FIRST_RETRY,
            region: String::new(),
            position: Vec3::ZERO,
            last_im_from: None,
            teleport: None,
            measured: (Instant::now(), Duration::ZERO),
        })
    }

    fn run(mut self) -> Result<(), String> {
        let (stop_tx, stop) = unbounded();
        let mut signals =
            signal_hook::iterator::Signals::new([signal_hook::consts::SIGINT, signal_hook::consts::SIGTERM]).map_err(|e| e.to_string())?;
        std::thread::spawn(move || {
            for (count, _) in signals.forever().enumerate() {
                // The second one does not wait for a logout.
                if count > 0 || stop_tx.send(()).is_err() {
                    std::process::exit(1);
                }
            }
        });
        let events = self.net.events.clone();
        let reports = match self.config.stats_interval {
            0 => never(),
            s => tick(Duration::from_secs(s)),
        };
        let mut lines: Receiver<String> = never();
        let mut reading = false;
        // When to log in again, or while quitting, when to stop waiting.
        let mut deadline: Receiver<Instant> = never();

        self.log_in()?;
        loop {
            let next = select! {
                recv(events) -> event => match event {
                    Ok((_, event)) => self.on_event(event)?,
                    Err(_) => return Err("the network thread ended".into()),
                },
                recv(lines) -> line => match line {
                    Ok(line) => self.on_line(&line),
                    // End of input, as under a service manager: carry on.
                    Err(_) => { lines = never(); Next::Continue }
                },
                recv(stop) -> _ => self.quit(),
                recv(reports) -> _ => { self.report_usage(); Next::Continue }
                recv(deadline) -> _ => if self.quitting { Next::Stop } else { Next::LoginAgain },
            };
            match next {
                Next::Continue => {}
                Next::LoginAgain => {
                    deadline = never();
                    self.log_in()?;
                }
                Next::LoginLater(why) => {
                    show(&format!("-- {why}; trying again in {} s", self.retry.as_secs()));
                    deadline = after(self.retry);
                    self.retry = (self.retry * 2).min(LAST_RETRY);
                }
                Next::LogOut => {
                    self.net.send(NetCommand::Logout);
                    deadline = after(LOGOUT_LIMIT);
                }
                Next::Stop => return Ok(()),
            }
            if self.online_since.is_some() && !reading {
                // From here on the terminal is for chat, not for questions.
                reading = true;
                self.interactive = false;
                lines = read_lines();
            }
        }
    }

    fn log_in(&mut self) -> Result<(), String> {
        if self.credentials.username.is_empty() {
            if !self.interactive {
                return Err("no username: set one in config.toml, or log in from a terminal first".into());
            }
            self.credentials.username = ask("Username: ")?;
        }
        if self.credentials.password_hash.is_empty() {
            if !self.interactive {
                return Err("no saved password: log in from a terminal first".into());
            }
            let password =
                rpassword::prompt_password(format!("Password for {}: ", self.credentials.username)).map_err(|e| e.to_string())?;
            self.credentials.password_hash = login_hash(&self.config.login_uri, &password);
        }
        let start = match self.config.start.as_str() {
            _ if self.resume => StartLocation::Last,
            "last" => StartLocation::Last,
            "home" => StartLocation::Home,
            place => {
                let (name, [x, y, z]) = command::parse_place(place)?;
                StartLocation::Region { name, x, y, z }
            }
        };
        show(&format!("-- logging in as {}", self.credentials.username));
        self.net.login(LoginRequest {
            login_uri: self.config.login_uri.clone(),
            username: self.credentials.username.clone(),
            password: self.credentials.password_hash.clone(),
            start,
            agree_to_tos: std::mem::take(&mut self.agree_to_tos),
            read_critical: std::mem::take(&mut self.read_critical),
            mfa_token: std::mem::take(&mut self.mfa_token),
            mfa_hash: self.credentials.mfa_hash.clone(),
            mac: self.ids.0.clone(),
            id0: self.ids.1.clone(),
            last_exec: LastExec::default(),
            platform: Platform::linux(&system::kernel_release()),
            accepted_next_servers: Vec::new(),
            accepted_unencrypted: match self.config.allow_unencrypted_login {
                true => unencrypted_server(&self.config.login_uri).into_iter().collect(),
                false => Vec::new(),
            },
        });
        Ok(())
    }

    fn on_event(&mut self, event: NetEvent) -> Result<Next, String> {
        match event {
            NetEvent::LoggedIn(login) => {
                show(&format!(
                    "-- logged in as {} {} ({})",
                    login.first_name, login.last_name, login.agent_id
                ));
                if !login.message.is_empty() {
                    show(&format!("-- {}", login.message));
                }
                let known = config::load_credentials(&self.dir).unwrap_or_default();
                if let Some(hash) = &login.mfa_hash {
                    self.credentials.mfa_hash = hash.clone();
                }
                if known != self.credentials {
                    match config::save_credentials(&self.dir, &self.credentials) {
                        Ok(()) => show("-- login saved in credentials.toml for unattended starts"),
                        Err(e) => show(&format!("-- could not save the login: {e}")),
                    }
                }
                self.online_since = Some(Instant::now());
                self.region.clear();
                self.net.send(NetCommand::RefuseNeighbourRegions(!self.config.neighbours));
                self.net.send(NetCommand::RequestOfflineMessages);
            }
            NetEvent::OfflineMessagesFailed => self.net.send(NetCommand::RequestOfflineMessagesLegacy),
            NetEvent::LoginFailed {
                error,
                mfa_required,
                tos_required,
                critical_required,
                bad_credentials,
                ..
            } => {
                if self.quitting {
                    return Ok(Next::Stop);
                }
                if !(mfa_required || tos_required || critical_required || bad_credentials) {
                    // Nobody is waiting at a terminal: the grid may be down for a while.
                    if self.interactive || !self.config.reconnect {
                        return Err(format!("login failed: {error}"));
                    }
                    return Ok(Next::LoginLater(format!("login failed: {error}")));
                }
                if !self.interactive {
                    return Err(format!("login needs you, start Marionette from a terminal: {error}"));
                }
                show(&format!("-- {error}"));
                if mfa_required {
                    self.credentials.mfa_hash.clear();
                    self.mfa_token = ask("Two-factor code: ")?;
                } else if bad_credentials {
                    self.credentials.password_hash.clear();
                } else {
                    let question = if tos_required {
                        "Do you accept these terms? [y/N] "
                    } else {
                        "Have you read this message? [y/N] "
                    };
                    if !ask(question)?.eq_ignore_ascii_case("y") {
                        return Err("login stopped".into());
                    }
                    (self.agree_to_tos, self.read_critical) = (tos_required, critical_required);
                }
                return Ok(Next::LoginAgain);
            }
            NetEvent::LoggedOut | NetEvent::LoginCanceled => return Ok(Next::Stop),
            NetEvent::Disconnected { reason, lost } => {
                if self.quitting {
                    return Ok(Next::Stop);
                }
                // Kicked, or logged in somewhere else: coming back would be a fight.
                if !lost || !self.config.reconnect {
                    return Err(format!("disconnected: {reason}"));
                }
                if self.online_since.is_some_and(|t| t.elapsed() > SETTLED) {
                    self.retry = FIRST_RETRY;
                }
                self.online_since = None;
                self.resume = true;
                return Ok(Next::LoginLater(format!("connection lost: {reason}")));
            }
            NetEvent::RegionHandshake(region) if region.is_main && region.name != self.region => {
                self.region = region.name.clone();
                show(&format!("-- now in {}", self.region));
            }
            NetEvent::AgentMovementComplete { position, look_at, .. } => {
                self.position = position;
                self.stand(position, look_at);
            }
            NetEvent::TeleportLocal { .. } => show("-- teleported within the region"),
            NetEvent::TeleportRegionResolved { request, result } => {
                if let Some((wanted, position)) = self.teleport
                    && wanted == request
                {
                    self.teleport = None;
                    match result {
                        Ok(handle) => self.net.send(NetCommand::TeleportTo {
                            handle,
                            position,
                            look_at: Vec3::Y,
                        }),
                        Err(e) => show(&format!("-- teleport: {e}")),
                    }
                }
            }
            NetEvent::TeleportFailed { reason, code, .. } => {
                let reason = if reason.is_empty() { code.unwrap_or_default() } else { reason };
                show(&format!("-- teleport failed: {reason}"));
            }
            NetEvent::Alert { message } => show(&format!("-- {message}")),
            NetEvent::RegionRestart(_) => show("-- this region is about to restart"),
            NetEvent::RegionRestartCancelled => show("-- the region restart was cancelled"),
            NetEvent::Chat(chat) => {
                if let Some(line) = chat_line(&chat) {
                    show(&line);
                }
            }
            NetEvent::InstantMessage(im) => {
                if let Some(line) = im_line(&im) {
                    show(&line);
                }
                if im.dialog == IM_NORMAL && !im.from_group && !im.from_agent_id.is_nil() {
                    self.last_im_from = Some(im.from_agent_id);
                }
            }
            _ => {}
        }
        Ok(Next::Continue)
    }

    /// Where the avatar stands decides which objects the simulator tells us
    /// about: `camera_center` is the middle of the interest area.
    fn stand(&self, position: Vec3, look_at: Vec3) {
        let ahead = Vec3::new(look_at.x, look_at.y, 0.0).normalize_or(Vec3::X);
        let turn = glam::Quat::from_rotation_z(ahead.y.atan2(ahead.x));
        self.net.set_controls(AgentControls {
            body_rotation: turn,
            head_rotation: turn,
            camera_center: position,
            camera_at: ahead,
            camera_left: Vec3::Z.cross(ahead),
            camera_up: Vec3::Z,
            far: self.config.draw_distance,
            ..Default::default()
        });
    }

    fn on_line(&mut self, line: &str) -> Next {
        let command = match command::parse(line) {
            Ok(Some(command)) => command,
            Ok(None) => return Next::Continue,
            Err(e) => {
                show(&format!("-- {e}"));
                return Next::Continue;
            }
        };
        match command {
            Command::Quit => return self.quit(),
            Command::Help => show(command::HELP),
            Command::Stats => self.report_usage(),
            Command::Where if self.region.is_empty() => show("-- nowhere yet"),
            Command::Where => {
                let p = self.position;
                show(&format!("-- arrived in {} at {:.0}, {:.0}, {:.0}", self.region, p.x, p.y, p.z));
            }
            _ if self.online_since.is_none() => show("-- not connected"),
            // Heard back from the simulator, so not shown here.
            Command::Say { text, channel, how } => self.net.send(NetCommand::Chat {
                message: text,
                channel,
                chat_type: how,
            }),
            Command::Im { to, text } => self.send_im(to, text),
            Command::Reply(text) => match self.last_im_from {
                Some(to) => self.send_im(to, text),
                None => show("-- nobody to reply to"),
            },
            Command::Teleport {
                region,
                position: [x, y, z],
            } => {
                let (request, position) = (Uuid::new_v4(), Vec3::new(x as f32, y as f32, z as f32));
                self.teleport = Some((request, position));
                self.net.send(NetCommand::TeleportToRegion {
                    request,
                    name: region,
                    position,
                    look_at: Vec3::Y,
                });
            }
        }
        Next::Continue
    }

    fn send_im(&self, to: Uuid, message: String) {
        show(&format!("[IM to {to}] {message}"));
        self.net.send(NetCommand::SendIm { to, message });
    }

    fn quit(&mut self) -> Next {
        self.quitting = true;
        if self.online_since.is_none() {
            // Logging in, or waiting to: an answer that still comes ends it too.
            self.net.cancel_login();
            return Next::Stop;
        }
        show("-- logging out");
        Next::LogOut
    }

    fn report_usage(&mut self) {
        let Some((rss, cpu)) = system::usage() else {
            return;
        };
        let now = Instant::now();
        let (then, before) = std::mem::replace(&mut self.measured, (now, cpu));
        let share = (cpu.saturating_sub(before)).as_secs_f64() / (now - then).as_secs_f64().max(0.001) * 100.0;
        show(&format!(
            "-- memory {:.1} MB, CPU {share:.2}% of one core since the last report",
            rss as f64 / 1024.0
        ));
    }
}

/// A detached thread: a blocked read of the terminal cannot be interrupted.
fn read_lines() -> Receiver<String> {
    let (tx, rx) = unbounded();
    std::thread::spawn(move || {
        for line in std::io::stdin().lock().lines().map_while(Result::ok) {
            if tx.send(line).is_err() {
                break;
            }
        }
    });
    rx
}

fn chat_line(chat: &ChatMessage) -> Option<String> {
    let how = match chat.chat_type {
        ChatType::StartTyping | ChatType::StopTyping => return None,
        ChatType::Whisper => " whispers",
        ChatType::Shout => " shouts",
        ChatType::OwnerSay => " (to owner)",
        ChatType::Region => " (region)",
        ChatType::Debug => " (debug)",
        ChatType::Normal | ChatType::Other(_) => "",
    };
    if chat.message.is_empty() {
        return None;
    }
    Some(match chat.message.strip_prefix("/me") {
        Some(action) if action.starts_with([' ', '\'']) => format!("* {}{action}", chat.from_name),
        _ => format!("{}{how}: {}", chat.from_name, chat.message),
    })
}

fn im_line(im: &InstantMessage) -> Option<String> {
    if IM_TYPING.contains(&im.dialog) {
        return None;
    }
    let kind = match im.dialog {
        IM_NORMAL if im.offline => "IM, sent while offline".to_owned(),
        IM_NORMAL => "IM".to_owned(),
        IM_FROM_OBJECT => "object IM".to_owned(),
        IM_GROUP_OR_CONFERENCE => format!("group {}", im.session_id),
        other => format!("IM type {other}"),
    };
    Some(format!("[{kind}] {} ({}): {}", im.from_name, im.from_agent_id, im.message))
}
