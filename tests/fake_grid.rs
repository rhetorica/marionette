//! Runs the real program against a login server and a simulator of our own,
//! on this machine: login, chat both ways, kick, logout.

use aurora_msg::msgs::*;
use aurora_msg::{Msg, build_packet, field_str, parse_packet, str_field};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener, UdpSocket};
use std::path::PathBuf;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{Receiver, channel};
use std::time::{Duration, Instant};
use uuid::Uuid;

const AGENT: Uuid = Uuid::from_u128(1);
const SESSION: Uuid = Uuid::from_u128(2);
const WAIT: Duration = Duration::from_secs(20);

struct Grid {
    sim: UdpSocket,
    bot: Option<SocketAddr>,
    sequence: u32,
    logins: Receiver<String>,
    program: Child,
    input: Option<ChildStdin>,
    output: Receiver<String>,
    dir: PathBuf,
}

impl Grid {
    fn start(name: &str, config: &str) -> Grid {
        let sim = UdpSocket::bind("127.0.0.1:0").unwrap();
        sim.set_read_timeout(Some(Duration::from_millis(50))).unwrap();
        let http = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = http.local_addr().unwrap();
        let port = sim.local_addr().unwrap().port();
        let (login_tx, logins) = channel();
        std::thread::spawn(move || {
            for stream in http.incoming().flatten() {
                let login_tx = login_tx.clone();
                std::thread::spawn(move || {
                    let mut stream = BufReader::new(stream);
                    let (mut first, mut length) = (String::new(), 0);
                    stream.read_line(&mut first).unwrap();
                    loop {
                        let mut line = String::new();
                        if stream.read_line(&mut line).unwrap() == 0 || line == "\r\n" {
                            break;
                        }
                        if let Some(n) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                            length = n.trim().parse().unwrap();
                        }
                    }
                    let mut body = vec![0; length];
                    stream.read_exact(&mut body).unwrap();
                    let answer = if first.starts_with("POST /login") {
                        login_tx.send(String::from_utf8(body).unwrap()).ok();
                        login_answer(address, port)
                    } else {
                        "<llsd><map /></llsd>".to_owned()
                    };
                    let head = "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Type: text/xml";
                    write!(stream.get_mut(), "{head}\r\nContent-Length: {}\r\n\r\n{answer}", answer.len()).ok();
                });
            }
        });

        let dir = std::env::temp_dir().join(format!("marionette-{name}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let config = format!("login_uri = \"http://{address}/login\"\nallow_unencrypted_login = true\n{config}");
        std::fs::write(dir.join("config.toml"), config).unwrap();
        let hash = format!("$1${}", "0".repeat(32));
        std::fs::write(
            dir.join("credentials.toml"),
            format!("username = \"Test Bot\"\npassword_hash = \"{hash}\""),
        )
        .unwrap();
        let mut command = Command::new(env!("CARGO_BIN_EXE_marionette"));
        for proxy in ["http_proxy", "HTTP_PROXY", "https_proxy", "HTTPS_PROXY", "all_proxy", "ALL_PROXY"] {
            command.env_remove(proxy);
        }
        let mut program = command.arg(&dir).stdin(Stdio::piped()).stdout(Stdio::piped()).spawn().unwrap();
        let input = program.stdin.take();
        let stdout = BufReader::new(program.stdout.take().unwrap());
        let (tx, output) = channel();
        std::thread::spawn(move || {
            for line in stdout.lines().map_while(Result::ok) {
                println!("{line}");
                tx.send(line).ok();
            }
        });
        Grid {
            sim,
            bot: None,
            sequence: 0,
            logins,
            program,
            input,
            output,
            dir,
        }
    }

    fn send<M: Msg>(&mut self, message: &M, reliable: bool) {
        self.sequence += 1;
        let mut bytes = Vec::new();
        build_packet(message, self.sequence, reliable, false, &[], &mut bytes);
        self.sim.send_to(&bytes, self.bot.expect("the bot connected")).unwrap();
    }

    /// Plays the simulator until the bot sends an `M`.
    fn expect<M: Msg>(&mut self, limit: Duration) -> Option<M> {
        let end = Instant::now() + limit;
        let mut buffer = [0; 4096];
        while Instant::now() < end {
            let Ok((size, from)) = self.sim.recv_from(&mut buffer) else {
                continue;
            };
            self.bot = Some(from);
            let packet = parse_packet(&buffer[..size]).unwrap();
            if packet.reliable() {
                let mut ack = PacketAck::default();
                ack.packets.push(packet_ack::Packets { id: packet.sequence });
                self.send(&ack, false);
            }
            if packet.id == StartPingCheck::ID {
                let ping: StartPingCheck = packet.decode().unwrap();
                let mut pong = CompletePingCheck::default();
                pong.ping_id.ping_id = ping.ping_id.ping_id;
                self.send(&pong, false);
            }
            if packet.id == M::ID {
                return Some(packet.decode().unwrap());
            }
        }
        None
    }

    fn arrive(&mut self) {
        self.expect::<CompleteAgentMovement>(WAIT).expect("the bot enters the region");
        let mut handshake = RegionHandshake::default();
        handshake.region_info.sim_name = str_field("Testville");
        self.send(&handshake, true);
        let mut arrived = AgentMovementComplete::default();
        arrived.agent_data.agent_id = AGENT;
        arrived.agent_data.session_id = SESSION;
        arrived.data.position = glam::Vec3::new(10.0, 20.0, 30.0);
        arrived.data.look_at = glam::Vec3::Y;
        arrived.data.region_handle = (256_000 << 32) | 256_000;
        self.send(&arrived, true);
    }

    fn printed(&self, text: &str) -> String {
        let end = Instant::now() + WAIT;
        while let Ok(line) = self.output.recv_timeout(end.saturating_duration_since(Instant::now())) {
            if line.contains(text) {
                return line;
            }
        }
        panic!("never printed: {text}");
    }

    fn type_line(&mut self, line: &str) {
        writeln!(self.input.as_mut().unwrap(), "{line}").unwrap();
    }

    fn quit(&mut self) {
        self.type_line("/quit");
        self.expect::<LogoutRequest>(WAIT).expect("a logout");
        let mut reply = LogoutReply::default();
        reply.agent_data.agent_id = AGENT;
        reply.agent_data.session_id = SESSION;
        reply.inventory_data.push(Default::default());
        self.send(&reply, true);
        assert!(self.program.wait().unwrap().success());
    }
}

impl Drop for Grid {
    fn drop(&mut self) {
        let _ = self.program.kill();
        let _ = self.program.wait();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn login_answer(http: SocketAddr, sim_port: u16) -> String {
    let fields = [
        ("login", "true".to_owned()),
        ("first_name", "Test".into()),
        ("last_name", "Bot".into()),
        ("agent_id", AGENT.to_string()),
        ("session_id", SESSION.to_string()),
        ("secure_session_id", Uuid::from_u128(3).to_string()),
        ("sim_ip", "127.0.0.1".into()),
        ("sim_port", sim_port.to_string()),
        ("circuit_code", "1234".into()),
        ("region_x", "256000".into()),
        ("region_y", "256000".into()),
        ("seed_capability", format!("http://{http}/seed")),
        ("look_at", "[r0,r1,r0]".into()),
        ("message", "Welcome to the test grid".into()),
    ];
    let members: String = fields
        .iter()
        .map(|(name, value)| format!("<member><name>{name}</name><value><string>{value}</string></value></member>"))
        .collect();
    format!(
        "<?xml version=\"1.0\"?><methodResponse><params><param><value><struct>{members}</struct></value></param></params></methodResponse>"
    )
}

#[test]
fn logs_in_relays_chat_and_logs_out() {
    let mut grid = Grid::start("chat", "");
    let login = grid.logins.recv_timeout(WAIT).unwrap();
    assert!(login.contains("<name>channel</name><value><string>Marionette</string>"), "{login}");
    grid.arrive();
    grid.printed("now in Testville");

    let mut chat = ChatFromSimulator::default();
    chat.chat_data.from_name = str_field("Somebody Resident");
    chat.chat_data.source_type = 1;
    chat.chat_data.chat_type = 1;
    chat.chat_data.audible = 1;
    chat.chat_data.message = str_field("hello\x1b[2J bot");
    grid.send(&chat, true);
    assert!(grid.printed("Somebody Resident: hello").ends_with("hello\u{fffd}[2J bot"));

    grid.type_line("good evening");
    let said: ChatFromViewer = grid.expect(WAIT).expect("chat");
    assert_eq!(
        (field_str(&said.chat_data.message).as_str(), said.chat_data.channel),
        ("good evening", 0)
    );

    let mut im = ImprovedInstantMessage::default();
    im.agent_data.agent_id = Uuid::from_u128(77);
    im.message_block.to_agent_id = AGENT;
    im.message_block.from_agent_name = str_field("Friend Resident");
    im.message_block.message = str_field("psst");
    grid.send(&im, true);
    grid.printed("[IM] Friend Resident");
    grid.type_line("/r what?");
    let reply: ImprovedInstantMessage = grid.expect(WAIT).expect("an IM");
    assert_eq!(
        (reply.message_block.to_agent_id, field_str(&reply.message_block.message).as_str()),
        (Uuid::from_u128(77), "what?")
    );

    let log = |name: &str| std::fs::read_to_string(grid.dir.join("logs").join(name)).unwrap();
    assert!(log("local.log").contains("Somebody Resident: hello"));
    let im = log("im-Friend.log");
    assert!(im.contains("Friend Resident: psst") && im.contains("Test Bot: what?"), "{im}");
    grid.quit();
}

/// The region a teleport asks the map for.
fn wanted_region(grid: &mut Grid) -> String {
    let request: MapNameRequest = grid.expect(WAIT).expect("a teleport");
    field_str(&request.name_data.name)
}

#[test]
fn goes_back_after_landing_elsewhere() {
    let mut grid = Grid::start("elsewhere", "start = \"Hometown/1/2/3\"");
    grid.arrive();
    grid.printed("now in Testville");
    assert_eq!(wanted_region(&mut grid), "Hometown");
    let state = std::fs::read_to_string(grid.dir.join("state.toml")).unwrap();
    assert!(state.contains("Hometown"), "{state}");
    grid.quit();
}

#[test]
fn leaves_before_a_region_restart() {
    let mut grid = Grid::start("restart", "evacuate_to = \"Safe Hub/4/5/6\"");
    grid.arrive();
    grid.printed("now in Testville");
    let mut alert = AlertMessage::default();
    alert.alert_data.message = str_field("Restarting");
    alert.alert_info.push(alert_message::AlertInfo {
        message: str_field("RegionRestartMinutes"),
        extra_params: str_field("<llsd><map><key>MINUTES</key><integer>5</integer><key>NAME</key><string>Testville</string></map></llsd>"),
    });
    grid.send(&alert, true);
    grid.printed("restarts in 300 s");
    assert_eq!(wanted_region(&mut grid), "Safe Hub");

    // Too slow: the restart throws it out. That is not a reason to stay out.
    let mut kick = KickUser::default();
    kick.user_info.agent_id = AGENT;
    kick.user_info.session_id = SESSION;
    kick.user_info.reason = str_field("The region is restarting");
    grid.send(&kick, true);
    grid.printed("trying again in 15 s");
    assert!(std::fs::read_to_string(grid.dir.join("state.toml")).unwrap().contains("Testville"));
}

#[test]
fn runs_once_per_directory() {
    let grid = Grid::start("twice", "");
    grid.printed("logged in");
    let second = Command::new(env!("CARGO_BIN_EXE_marionette"))
        .arg(&grid.dir)
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert_eq!(second.status.code(), Some(3));
    assert!(String::from_utf8_lossy(&second.stderr).contains("already running"));
}

#[test]
fn does_not_fight_a_kick() {
    let mut grid = Grid::start("kick", "");
    grid.arrive();
    grid.printed("now in Testville");
    let mut kick = KickUser::default();
    kick.user_info.agent_id = AGENT;
    kick.user_info.session_id = SESSION;
    kick.user_info.reason = str_field("Logged in elsewhere");
    grid.send(&kick, true);
    assert_eq!(grid.program.wait().unwrap().code(), Some(3), "the service stays down");
    assert_eq!(grid.logins.try_iter().count(), 1);
}

#[test]
#[ignore = "waits for the connection to time out, about 2 minutes"]
fn comes_back_after_a_lost_connection() {
    let mut grid = Grid::start("lost", "start = \"Testville/1/2/3\"");
    assert!(grid.logins.recv_timeout(WAIT).unwrap().contains("uri:Testville&amp;1&amp;2&amp;3"));
    grid.arrive();
    grid.printed("now in Testville");
    // The simulator falls silent.
    let login = grid.logins.recv_timeout(Duration::from_secs(180)).expect("a second login");
    assert!(login.contains("<name>start</name><value><string>last</string>"), "{login}");
    // Skip what the first session sent in vain.
    grid.sim.set_nonblocking(true).unwrap();
    while grid.sim.recv_from(&mut [0; 4096]).is_ok() {}
    grid.sim.set_nonblocking(false).unwrap();
    grid.arrive();
    grid.printed("connection lost");
    grid.printed("now in Testville");
    grid.quit();
}

/// Not a check: what an idle session costs, printed.
/// `cargo test --release --test fake_grid -- --ignored --nocapture`
#[test]
#[ignore = "a measurement, 45 s"]
fn idle_cost() {
    let mut grid = Grid::start("idle", "stats_interval = 10");
    grid.arrive();
    grid.expect::<LogoutRequest>(Duration::from_secs(45));
    grid.quit();
}
