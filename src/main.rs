//! Marionette, a lightweight scripted agent for Second Life.
//!
//! It logs in, stays connected, gets back to where it belongs, relays chat
//! between the grid and the terminal, logs it, and does what scripts and
//! programs ask of it through its API.

mod api;
mod chatlog;
mod command;
mod config;
mod motion;
mod system;
mod travel;
mod world;

use api::access::Access;
use api::notify::Notifier;
use api::{Api, Ended, Order, lock};
use aurora_net::login::{LastExec, Platform, login_hash, unencrypted_server};
use aurora_net::{
    AgentControls, AssetConnections, ChatMessage, ChatType, InstantMessage, LoginRequest, NetClient, NetCommand, NetEvent, SessionMethod,
    StartLocation, control,
};
use chatlog::ChatLog;
use command::Command;
use config::{Config, Credentials};
use crossbeam_channel::{Receiver, at, never, select, tick, unbounded};
use glam::Vec3;
use motion::{Motion, Step};
use std::collections::HashMap;
use std::fs::File;
use std::io::{BufRead, IsTerminal, Write};
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::oneshot;
use travel::{Place, Travel};
use uuid::Uuid;
use world::World;

const FIRST_RETRY: Duration = Duration::from_secs(15);
const LAST_RETRY: Duration = Duration::from_secs(600);
/// A session this long was a good one: the next retry starts short again.
const SETTLED: Duration = Duration::from_secs(300);
/// The session itself gives up on the grid's logout reply after 6 s.
const LOGOUT_LIMIT: Duration = Duration::from_secs(8);

/// Moved this far, by whatever means, we tell the simulator where we look
/// from: it shows us what is around there.
const CAMERA_LAG: f32 = 5.0;

/// Instant message dialogs (`EInstantMessage`).
const IM_NORMAL: u8 = 0;
const IM_GROUP_OR_CONFERENCE: u8 = 17;
const IM_FROM_OBJECT: u8 = 19;
const IM_TYPING: [u8; 2] = [41, 42];

/// Exit status when starting again would not help: the login needs a person,
/// or the grid threw us out. The service does not restart after it.
const NEEDS_A_PERSON: u8 = 3;

struct Failure {
    status: u8,
    why: String,
}

impl From<String> for Failure {
    fn from(why: String) -> Failure {
        Failure { status: 1, why }
    }
}

fn needs_a_person(why: impl Into<String>) -> Failure {
    Failure {
        status: NEEDS_A_PERSON,
        why: why.into(),
    }
}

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
            eprintln!("marionette: {}", e.why);
            ExitCode::from(e.status)
        }
    }
}

/// What came from the grid cannot drive the terminal, nor pass a second line
/// off as somebody else's.
fn clean(text: &str) -> String {
    let mut clean = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '\n' => clean.push_str("\n         "),
            c if c.is_control() => clean.push('\u{fffd}'),
            c => clean.push(c),
        }
    }
    clean
}

fn show(line: &str) {
    // A closed pipe is no reason to drop the connection.
    let _ = writeln!(std::io::stdout(), "{} {}", chrono::Local::now().format("%H:%M:%S"), clean(line));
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
    travel: Travel,
    /// The way back as `state.toml` has it.
    remembered: Option<Place>,
    /// Region names by handle, and an arrival whose region has none yet.
    regions: HashMap<u64, String>,
    arriving: Option<(u64, Vec3)>,
    teleport: Option<(Uuid, Vec3)>,
    last_im_from: Option<Uuid>,
    log: ChatLog,
    /// Our name, for the log.
    own_name: String,
    /// Usage at the last report.
    measured: (Instant, Duration),
    world: Arc<Mutex<World>>,
    api: Arc<Api>,
    orders: Receiver<Order>,
    /// On the way somewhere: whom to tell at the end, and the next step.
    motion: Option<(Motion, oneshot::Sender<Ended>, Instant)>,
    /// What the simulator was last told of us.
    controls: AgentControls,
    /// Held while we run: two of us would keep throwing each other out.
    _lock: File,
}

enum Next {
    Continue,
    LoginAgain,
    /// Why, and when if not at the usual growing intervals.
    LoginLater(String, Option<Duration>),
    LogOut,
    Stop,
}

impl Bot {
    fn new(dir: PathBuf) -> Result<Bot, Failure> {
        if !dir.is_dir() {
            return Err(needs_a_person(format!("{}: no such directory", dir.display())));
        }
        let lock = File::create(dir.join("lock")).map_err(|e| format!("{}: {e}", dir.join("lock").display()))?;
        lock.try_lock().map_err(|_| needs_a_person("already running for this directory"))?;
        let config = config::load_config(&dir).map_err(needs_a_person)?;
        let mut credentials = config::load_credentials(&dir).map_err(needs_a_person)?;
        if !config.username.is_empty() && !credentials.username.eq_ignore_ascii_case(&config.username) {
            credentials = Credentials {
                username: config.username.clone(),
                ..Default::default()
            };
        }

        let place = |name: &str, text: &str| place_from(text).map_err(|e| needs_a_person(format!("{name}: {e}")));
        let refuge = match config.evacuate_to.as_str() {
            "" => None,
            text => Some(place("evacuate_to", text)?),
        };
        // A damaged state file is no reason to stay off the grid.
        let remembered = config::load_return(&dir).unwrap_or_else(|e| {
            show(&format!("-- {e}"));
            None
        });
        let home = match config.start.as_str() {
            _ if remembered.is_some() => remembered.clone(),
            "last" | "home" => None,
            text => Some(place("start", text)?),
        };
        let travel = Travel::new(
            home,
            refuge,
            config.return_after_login,
            Duration::from_secs(config.return_retry.max(10)),
        );
        let log = ChatLog::new(config.chat_logs.then(|| dir.join("logs"))).map_err(|e| format!("logs: {e}"))?;

        let access = Access::new(config.token.clone(), &api::COMMANDS).map_err(|e| needs_a_person(format!("config.toml: {e}")))?;
        let notifier = Notifier::new(dir.clone()).map_err(needs_a_person)?;

        aurora_proxy::install(aurora_proxy::Rule::direct());
        let net = NetClient::new(AssetConnections::Limited).map_err(|e| e.to_string())?;
        net.set_bandwidth(config.bandwidth_kbps);
        let world = Arc::new(Mutex::new(World::default()));
        let (order, orders) = unbounded();
        let api = Api::new(
            order,
            world.clone(),
            access,
            net.caps_http(),
            net.runtime().clone(),
            config.callback_hosts.clone(),
            notifier,
        );
        if let Some(http) = &config.http {
            let address = (http.address, http.port);
            let listener = std::net::TcpListener::bind(address)
                .and_then(|listener| listener.set_nonblocking(true).map(|()| listener))
                .map_err(|e| format!("HTTP on {}, port {}: {e}", http.address, http.port))?;
            net.runtime().spawn(api::http::serve(listener, http.clone(), api.clone()));
        }
        Ok(Bot {
            dir,
            config,
            credentials,
            net,
            ids: system::login_ids(),
            interactive: std::io::stdin().is_terminal(),
            mfa_token: String::new(),
            agree_to_tos: false,
            read_critical: false,
            online_since: None,
            resume: false,
            quitting: false,
            retry: FIRST_RETRY,
            travel,
            remembered,
            regions: HashMap::new(),
            arriving: None,
            teleport: None,
            last_im_from: None,
            log,
            own_name: String::new(),
            measured: (Instant::now(), Duration::ZERO),
            world,
            api,
            orders,
            motion: None,
            controls: AgentControls::default(),
            _lock: lock,
        })
    }

    fn run(mut self) -> Result<(), Failure> {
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
        let orders = self.orders.clone();
        let reports = match self.config.stats_interval {
            0 => never(),
            s => tick(Duration::from_secs(s)),
        };
        let mut lines: Receiver<String> = never();
        let mut reading = false;
        // When to log in again, or while quitting, when to stop waiting.
        let mut deadline: Option<Instant> = None;

        self.log_in()?;
        loop {
            let step = self.motion.as_ref().map(|(_, _, next)| *next);
            let alarm = [deadline, self.travel.due(), step]
                .into_iter()
                .flatten()
                .min()
                .map_or_else(never, at);
            let next = select! {
                recv(events) -> event => match event {
                    Ok((_, event)) => {
                        lock(&self.world).update(&event);
                        self.api.on_event(&event);
                        if !is_request(&event) {
                            self.api.publish_event(&event);
                        }
                        self.on_event(event)?
                    }
                    Err(_) => return Err("the network thread ended".to_owned().into()),
                },
                recv(lines) -> line => match line {
                    Ok(line) => self.on_line(&line),
                    // End of input, as under a service manager: carry on.
                    Err(_) => { lines = never(); Next::Continue }
                },
                recv(orders) -> order => {
                    if let Ok(order) = order {
                        self.obey(order);
                    }
                    Next::Continue
                }
                recv(stop) -> _ => self.quit(),
                recv(reports) -> _ => { self.report_usage(); Next::Continue }
                recv(alarm) -> _ => match deadline {
                    Some(t) if t <= Instant::now() => if self.quitting { Next::Stop } else { Next::LoginAgain },
                    _ => { self.go_back(); self.keep_moving(); Next::Continue }
                },
            };
            match next {
                Next::Continue => {}
                Next::LoginAgain => {
                    deadline = None;
                    self.log_in()?;
                }
                Next::LoginLater(why, wait) => {
                    let wait = wait.unwrap_or_else(|| {
                        let next = (self.retry * 2).min(LAST_RETRY);
                        std::mem::replace(&mut self.retry, next)
                    });
                    show(&format!("-- {why}; trying again in {} s", wait.as_secs()));
                    deadline = Some(Instant::now() + wait);
                }
                Next::LogOut => {
                    self.net.send(NetCommand::Logout);
                    deadline = Some(Instant::now() + LOGOUT_LIMIT);
                }
                Next::Stop => {
                    self.log.give_up_names();
                    return Ok(());
                }
            }
            if self.online_since.is_some() && !reading {
                // From here on the terminal is for chat, not for questions.
                reading = true;
                self.interactive = false;
                lines = read_lines();
            }
        }
    }

    fn log_in(&mut self) -> Result<(), Failure> {
        if self.credentials.username.is_empty() {
            if !self.interactive {
                return Err(needs_a_person(
                    "no username: set one in config.toml, or log in from a terminal first",
                ));
            }
            self.credentials.username = ask("Username: ")?;
        }
        if self.credentials.password_hash.is_empty() {
            if !self.interactive {
                return Err(needs_a_person("no saved password: log in from a terminal first"));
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
        self.travel.login_started();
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

    fn on_event(&mut self, event: NetEvent) -> Result<Next, Failure> {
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
                self.own_name = format!("{} {}", login.first_name, login.last_name);
                self.regions.clear();
                self.arriving = None;
                self.net.send(NetCommand::RefuseNeighbourRegions(!self.config.neighbours));
                self.net.send(NetCommand::RequestGroups);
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
                        return Err(format!("login failed: {error}").into());
                    }
                    return Ok(Next::LoginLater(format!("login failed: {error}"), None));
                }
                if !self.interactive {
                    return Err(needs_a_person(format!(
                        "login needs you, start Marionette from a terminal: {error}"
                    )));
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
                        return Err(needs_a_person("login stopped"));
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
                return self.on_disconnect(&reason, lost);
            }
            NetEvent::RegionHandshake(region) => {
                self.regions.insert(region.handle, region.name.clone());
                self.arrive();
            }
            NetEvent::RegionRemoved { handle } => {
                self.regions.remove(&handle);
            }
            NetEvent::AgentMovementComplete { handle, position, look_at } => {
                self.stop_moving("the bot teleported");
                self.stand(position, look_at);
                self.arriving = Some((handle, position));
                self.arrive();
            }
            NetEvent::TeleportLocal { .. } => {
                self.stop_moving("the bot teleported");
                self.control(self.controls.control_flags);
                show("-- teleported within the region");
            }
            // Carried along by a seat or a script, or on our own feet.
            NetEvent::TerseUpdates { .. } => {
                let position = lock(&self.world).own_position();
                if position.distance(self.controls.camera_center) > CAMERA_LAG {
                    self.controls.camera_center = position;
                    self.net.set_controls(self.controls);
                }
            }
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
                        Err(e) => {
                            self.travel.teleport_failed();
                            show(&format!("-- teleport: {e}"));
                        }
                    }
                }
            }
            NetEvent::TeleportFailed { reason, code, .. } => {
                self.travel.teleport_failed();
                let reason = if reason.is_empty() { code.unwrap_or_default() } else { reason };
                show(&format!("-- teleport failed: {reason}"));
            }
            NetEvent::Alert { message } => show(&format!("-- {message}")),
            NetEvent::RegionRestart(notice) => {
                show(&format!("-- this region restarts in {} s", notice.seconds));
                let left = Duration::from_secs(notice.seconds.max(0) as u64);
                if let Some(refuge) = self.travel.restarting(left, Instant::now()) {
                    show(&format!("-- waiting for it in {}", refuge.region));
                    self.teleport_to(refuge);
                }
                self.remember_return();
            }
            NetEvent::RegionRestartCancelled => {
                show("-- the region restart was cancelled");
                self.travel.restart_cancelled(Instant::now());
                self.remember_return();
            }
            NetEvent::Groups(groups) => self.log.learn_groups(&groups),
            NetEvent::Names(names) => {
                for (id, first, last) in names {
                    self.log.learn(id, &format!("{first} {last}"));
                }
            }
            NetEvent::Chat(chat) => {
                if let Some(line) = chat_line(&chat) {
                    show(&line);
                    self.log.local(&line);
                }
            }
            // The first message of a group chat or conference comes with an
            // invitation; the next ones only come once it is accepted.
            NetEvent::SessionInvite(invite) => {
                self.log.learn(invite.session, &invite.session_name);
                if !invite.message.is_empty() {
                    self.show_session(invite.session, &invite.from_name, &invite.message);
                }
                self.net.send(NetCommand::ChatSession {
                    method: SessionMethod::AcceptInvitation,
                    session: invite.session,
                });
            }
            NetEvent::InstantMessage(im) if im.dialog == IM_GROUP_OR_CONFERENCE => {
                self.show_session(im.session_id, &im.from_name, &im.message);
            }
            NetEvent::InstantMessage(im) => self.on_im(&im),
            _ => {}
        }
        Ok(Next::Continue)
    }

    fn on_disconnect(&mut self, reason: &str, lost: bool) -> Result<Next, Failure> {
        self.stop_moving("the connection was lost");
        self.log.give_up_names();
        self.resume = true;
        let settled = self.online_since.take().is_some_and(|t| t.elapsed() > SETTLED);
        if !self.config.reconnect {
            return Err(needs_a_person(format!("disconnected: {reason}")));
        }
        // A kick may be a login from elsewhere: coming straight back would be
        // a fight. One that follows a restart notice is only the restart.
        if !lost && !self.travel.restart_expected(Instant::now()) {
            if self.config.kick_retry == 0 {
                return Err(needs_a_person(format!("disconnected: {reason}")));
            }
            let wait = Duration::from_secs(self.config.kick_retry * 60);
            return Ok(Next::LoginLater(format!("disconnected: {reason}"), Some(wait)));
        }
        if settled {
            self.retry = FIRST_RETRY;
        }
        Ok(Next::LoginLater(format!("connection lost: {reason}"), None))
    }

    fn on_im(&mut self, im: &InstantMessage) {
        // Not shown nor logged: it has a token in it.
        if let Some(asked) = api_request(im) {
            let (api, from, to_object) = (self.api.clone(), im.from_agent_id, im.dialog == IM_FROM_OBJECT);
            self.net
                .runtime()
                .spawn(async move { api.request_by_im(asked, from, to_object).await });
            return;
        }
        if api::request_in(&im.message).is_some() {
            return show(&format!("-- ignored an old request from {}", im.from_name));
        }
        let Some(line) = im_line(im) else {
            return;
        };
        show(&line);
        if im.dialog == IM_FROM_OBJECT {
            self.log.object(&line);
        } else {
            self.log
                .avatar_said(im.from_agent_id, &im.from_name, &format!("{}: {}", im.from_name, im.message));
        }
        if im.dialog == IM_NORMAL && !im.from_group && !im.from_agent_id.is_nil() {
            self.last_im_from = Some(im.from_agent_id);
        }
    }

    fn show_session(&mut self, session: Uuid, from: &str, message: &str) {
        let name = self.log.name(session).map_or_else(|| session.to_string(), str::to_owned);
        show(&format!("[group {name}] {from}: {message}"));
        self.log.session(session, &format!("{from}: {message}"));
    }

    /// An arrival is complete once the region has told its name.
    fn arrive(&mut self) {
        let Some((handle, position)) = self.arriving else {
            return;
        };
        let Some(region) = self.regions.get(&handle).cloned() else {
            return;
        };
        self.arriving = None;
        if self.travel.here().is_none_or(|here| !here.is_in(&region)) {
            show(&format!("-- now in {region}"));
        }
        self.api
            .publish("teleport", serde_json::json!({ "region": region, "position": position.to_array() }));
        self.travel.arrived(Place { region, position }, Instant::now());
        self.remember_return();
    }

    fn go_back(&mut self) {
        if let Some(place) = self.travel.attempt(Instant::now()) {
            show(&format!("-- going back to {}", place.region));
            self.teleport_to(place);
        }
    }

    fn teleport_to(&mut self, place: Place) {
        self.teleport_as(Uuid::new_v4(), place);
    }

    fn teleport_as(&mut self, request: Uuid, place: Place) {
        self.teleport = Some((request, place.position));
        self.net.send(NetCommand::TeleportToRegion {
            request,
            name: place.region,
            position: place.position,
            look_at: Vec3::Y,
        });
    }

    /// Keeps the way back on disk while there is one.
    fn remember_return(&mut self) {
        let owed = self.travel.owed();
        if owed == self.remembered.as_ref() {
            return;
        }
        if let Err(e) = config::save_return(&self.dir, owed) {
            show(&format!("-- state.toml: {e}"));
        }
        self.remembered = owed.cloned();
    }

    fn obey(&mut self, order: Order) {
        match order {
            Order::Show(line) => show(&line),
            _ if self.online_since.is_none() => {}
            Order::Net(command) => self.net.send(command),
            Order::Teleport { request, to } => {
                self.travel.operator_teleport();
                self.teleport_as(request, to);
            }
            Order::TeleportBy(command) => {
                self.travel.operator_teleport();
                self.net.send(command);
            }
            Order::Move {
                goal,
                speed,
                near,
                limit,
                ended,
            } => {
                self.stop_moving("another movement took over");
                let now = Instant::now();
                if speed.runs() {
                    self.net.send(NetCommand::SetAlwaysRun(true));
                }
                self.motion = Some((Motion::new(goal, speed, near, limit, now), ended, now));
            }
            Order::StopMoving => self.stop_moving("stopped"),
            Order::Face(place) => {
                self.stop_moving("the bot was told to turn");
                let way = place - lock(&self.world).own_position();
                self.face(way);
                self.control(0);
            }
            Order::Fly(fly) => {
                lock(&self.world).flying = fly;
                self.control(self.controls.control_flags);
            }
            Order::StandUp => {
                self.net.send(NetCommand::OneShotControl(control::STAND_UP));
                self.net.send(NetCommand::ForceAgentUpdate);
            }
            Order::SitOnGround => {
                self.stop_moving("the bot sat down");
                self.net.send(NetCommand::OneShotControl(control::SIT_ON_GROUND));
                self.net.send(NetCommand::ForceAgentUpdate);
            }
        }
    }

    fn keep_moving(&mut self) {
        let now = Instant::now();
        let Some((motion, _, next)) = self.motion.as_mut().filter(|(_, _, next)| *next <= now) else {
            return;
        };
        *next = now + motion::STEP;
        let (position, velocity, target, flying, sitting) = {
            let world = lock(&self.world);
            let target = match motion.goal {
                motion::Goal::Place(place) => Some(place),
                motion::Goal::Target(id) => world.locate(id).map(|(position, _)| position),
            };
            let sitting = world.own().is_some_and(|own| own.parent != 0);
            (world.own_position(), world.own_velocity(), target, world.flying, sitting)
        };
        if sitting {
            return self.stop_moving("the bot sat down");
        }
        match motion.step(position, velocity, target, flying, now) {
            Step::Go(flags, way) => {
                if let Some(way) = way {
                    self.face(way);
                }
                self.controls.camera_center = position;
                self.control(flags);
            }
            Step::Arrived => self.end_motion(Ok(position)),
            Step::Failed(why) => self.end_motion(Err(why.to_owned())),
        }
    }

    fn stop_moving(&mut self, why: &str) {
        self.end_motion(Err(why.to_owned()));
    }

    fn end_motion(&mut self, how: Ended) {
        let Some((motion, ended, _)) = self.motion.take() else {
            return;
        };
        if motion.speed.runs() {
            self.net.send(NetCommand::SetAlwaysRun(false));
        }
        self.control(0);
        let _ = ended.send(how);
    }

    /// Turns level towards a direction. The simulator learns it from the next
    /// `control`.
    fn face(&mut self, way: Vec3) {
        let ahead = Vec3::new(way.x, way.y, 0.0).normalize_or(self.controls.camera_at);
        let turn = glam::Quat::from_rotation_z(ahead.y.atan2(ahead.x));
        self.controls.body_rotation = turn;
        self.controls.head_rotation = turn;
        self.controls.camera_at = ahead;
        self.controls.camera_left = Vec3::Z.cross(ahead);
        self.controls.camera_up = Vec3::Z;
    }

    /// Holds these keys down, and goes on flying if we are to fly.
    fn control(&mut self, flags: u32) {
        let fly = if lock(&self.world).flying { control::FLY } else { 0 };
        self.controls.control_flags = flags & !control::FLY | fly;
        self.controls.far = self.config.draw_distance;
        self.net.set_controls(self.controls);
    }

    /// Where the avatar stands decides which objects the simulator tells us
    /// about: `camera_center` is the middle of the interest area.
    fn stand(&mut self, position: Vec3, look_at: Vec3) {
        self.controls.camera_center = position;
        self.controls.camera_at = Vec3::X;
        self.face(look_at);
        self.control(0);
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
            Command::Where => match self.travel.here() {
                Some(Place { region, position: p }) => {
                    show(&format!("-- arrived in {region} at {:.0}, {:.0}, {:.0}", p.x, p.y, p.z));
                    if let Some(place) = self.travel.owed() {
                        show(&format!("-- to go back to {}", place.region));
                    }
                }
                None => show("-- nowhere yet"),
            },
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
                self.travel.operator_teleport();
                self.teleport_to(Place {
                    region,
                    position: Vec3::new(x as f32, y as f32, z as f32),
                });
            }
        }
        Next::Continue
    }

    fn send_im(&mut self, to: Uuid, message: String) {
        let name = self.log.name(to).map_or_else(|| to.to_string(), str::to_owned);
        show(&format!("[IM to {name}] {message}"));
        if self.log.said_to_avatar(to, &format!("{}: {message}", self.own_name)) {
            self.net.send(NetCommand::RequestNames(vec![to]));
        }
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

/// A request to the API. Not one from while we were away: whoever sent it has
/// long stopped waiting.
fn api_request(im: &InstantMessage) -> Option<serde_json::Map<String, serde_json::Value>> {
    if im.offline || im.from_group || ![IM_NORMAL, IM_FROM_OBJECT].contains(&im.dialog) {
        return None;
    }
    api::request_in(&im.message)
}

/// Has a token in it: nobody else's to see.
fn is_request(event: &NetEvent) -> bool {
    matches!(event, NetEvent::InstantMessage(im) if api::request_in(&im.message).is_some())
}

fn place_from(text: &str) -> Result<Place, String> {
    let (region, [x, y, z]) = command::parse_place(text)?;
    Ok(Place {
        region,
        position: Vec3::new(x as f32, y as f32, z as f32),
    })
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
        other => format!("IM type {other}"),
    };
    Some(format!("[{kind}] {} ({}): {}", im.from_name, im.from_agent_id, im.message))
}
