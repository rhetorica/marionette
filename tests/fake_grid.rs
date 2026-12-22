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
        self.arrive_again([10.0, 20.0, 30.0]);
    }

    fn arrive_again(&mut self, position: [f32; 3]) {
        let mut handshake = RegionHandshake::default();
        handshake.region_info.sim_name = str_field("Testville");
        self.send(&handshake, true);
        let mut arrived = AgentMovementComplete::default();
        arrived.agent_data.agent_id = AGENT;
        arrived.agent_data.session_id = SESSION;
        arrived.data.position = position.into();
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

const TOKEN: &str = "a-token-for-tests-0123456789abcdef";
const KEY: &str = "00000000-1111-2222-3333-444444444444";
const OWNER: Uuid = Uuid::from_u128(77);
const REGION: u64 = (256_000 << 32) | 256_000;

/// A port nobody uses, with the configuration of an API there.
fn api(token: &str) -> (u16, String) {
    let port = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
    let config = format!(
        "callback_hosts = [\"127.0.0.1\"]\n[http]\nport = {port}\n\
         [[token]]\nname = \"test\"\ntoken = \"{TOKEN}\"\ncommands = [\"*\", \"pay\"]\n{token}\n"
    );
    (port, config)
}

/// Sends a request over HTTP, while the test plays the grid.
fn ask(port: u16, headers: &str, request: &str) -> std::thread::JoinHandle<(u16, String)> {
    let request = format!(
        "POST / HTTP/1.1\r\nHost: bot\r\nConnection: close\r\n{headers}Content-Length: {}\r\n\r\n{request}",
        request.len()
    );
    std::thread::spawn(move || {
        let mut stream = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
        stream.write_all(request.as_bytes()).unwrap();
        let mut answer = String::new();
        stream.read_to_string(&mut answer).unwrap();
        let (head, body) = answer.split_once("\r\n\r\n").unwrap();
        (head[9..12].parse().unwrap(), body.to_owned())
    })
}

fn command(command: &str, more: &str) -> String {
    format!("{{\"token\":\"{TOKEN}\",\"command\":\"{command}\"{more}}}")
}

impl Grid {
    /// Shows the bot an avatar or object standing here.
    fn place(&mut self, id: Uuid, local_id: u32, p_code: u8, position: [f32; 3]) {
        let mut object = object_update::ObjectData {
            id: local_id,
            full_id: id,
            p_code,
            object_data: vec![0; 60],
            ..Default::default()
        };
        for (bytes, n) in object.object_data.chunks_mut(4).zip(position) {
            bytes.copy_from_slice(&n.to_le_bytes());
        }
        let mut update = ObjectUpdate::default();
        update.region_data.region_handle = REGION;
        update.object_data.push(object);
        self.send(&update, true);
    }

    fn update_with(&mut self, flags: u32) -> AgentUpdate {
        let end = Instant::now() + WAIT;
        while Instant::now() < end {
            let update: AgentUpdate = self.expect(WAIT).expect("an agent update");
            if update.agent_data.control_flags & flags == flags {
                return update;
            }
        }
        panic!("the bot never pressed {flags:#x}");
    }

    fn tell_balance(&mut self, balance: i32, paid: Option<&MoneyTransferRequest>) {
        let mut reply = MoneyBalanceReply::default();
        reply.money_data.agent_id = AGENT;
        reply.money_data.transaction_success = true;
        reply.money_data.money_balance = balance;
        if let Some(paid) = paid {
            reply.money_data.transaction_id = Uuid::from_u128(1000);
            reply.transaction_info.transaction_type = paid.money_data.transaction_type;
            reply.transaction_info.source_id = AGENT;
            reply.transaction_info.dest_id = paid.money_data.dest_id;
            reply.transaction_info.amount = paid.money_data.amount;
        }
        self.send(&reply, true);
    }

    fn im(&mut self, from: Uuid, dialog: u8, message: &str) {
        let mut im = ImprovedInstantMessage::default();
        im.agent_data.agent_id = from;
        im.message_block.to_agent_id = AGENT;
        im.message_block.dialog = dialog;
        im.message_block.from_agent_name = str_field("Vendor");
        im.message_block.message = str_field(message);
        self.send(&im, true);
    }
}

#[test]
fn takes_requests_over_http() {
    let (port, config) = api("hosts = [\"127.0.0.1\"]");
    let mut grid = Grid::start("http", &config);
    grid.arrive();
    grid.printed("now in Testville");

    let wrong = ask(port, "", "{\"token\":\"nonsense\",\"command\":\"getselfdata\"}")
        .join()
        .unwrap();
    assert_eq!(wrong.0, 403);
    let proxied = ask(port, "X-Forwarded-For: 9.9.9.9\r\n", &command("getselfdata", ""))
        .join()
        .unwrap();
    assert_eq!(proxied.0, 403, "from a proxy nobody told us of");

    let say = command("tell", ",\"entity\":\"local\",\"message\":\"good day\",\"channel\":7,\"id\":\"x1\"");
    let answer = ask(port, "", &say);
    let said: ChatFromViewer = grid.expect(WAIT).expect("chat");
    assert_eq!(
        (field_str(&said.chat_data.message).as_str(), said.chat_data.channel),
        ("good day", 7)
    );
    let (status, body) = answer.join().unwrap();
    assert!(
        status == 200 && body.contains("\"success\":true") && body.contains("\"id\":\"x1\""),
        "{body}"
    );

    let (_, body) = ask(port, "", &command("getselfdata", ",\"data\":[\"region\",\"position\"]"))
        .join()
        .unwrap();
    assert!(
        body.contains("\"region\":\"Testville\"") && body.contains("[10.0,20.0,30.0]"),
        "{body}"
    );
    assert!(!body.contains("balance"), "{body}");
    grid.quit();
}

#[test]
fn walks_flies_and_follows() {
    const AT_POS: u32 = 1;
    const FLY: u32 = 0x2000;
    let (port, config) = api("hosts = [\"127.0.0.1\"]");
    let mut grid = Grid::start("walk", &config);
    grid.arrive();
    grid.printed("now in Testville");
    grid.place(AGENT, 100, 47, [10.0, 20.0, 30.0]);

    let answer = ask(port, "", &command("walkto", ",\"position\":\"<10, 60, 30>\""));
    let update = grid.update_with(AT_POS);
    let facing = update.agent_data.body_rotation * glam::Vec3::X;
    assert!(facing.distance(glam::Vec3::Y) < 0.01, "{facing}");
    grid.place(AGENT, 100, 47, [10.0, 59.0, 30.0]);
    let (_, body) = answer.join().unwrap();
    assert!(body.contains("\"success\":true") && body.contains("[10.0,59.0,30.0]"), "{body}");

    // Flying goes on after a teleport.
    ask(port, "", &command("fly", ",\"fly\":true")).join().unwrap();
    grid.update_with(FLY);
    grid.arrive_again([1.0, 2.0, 3.0]);
    let there = |update: &AgentUpdate| update.agent_data.camera_center.x == 1.0;
    let update = loop {
        let update: AgentUpdate = grid.expect(WAIT).expect("an agent update");
        if there(&update) {
            break update;
        }
    };
    assert_ne!(update.agent_data.control_flags & FLY, 0);

    let target = Uuid::from_u128(500);
    grid.place(AGENT, 100, 47, [1.0, 2.0, 3.0]);
    grid.place(target, 200, 9, [30.0, 2.0, 3.0]);
    std::thread::sleep(Duration::from_millis(300));
    let (_, body) = ask(port, "", &command("follow", &format!(",\"target\":\"{target}\"")))
        .join()
        .unwrap();
    assert!(body.contains("\"following\":true"), "{body}");
    grid.update_with(AT_POS | FLY);
    let mut gone = KillObject::default();
    gone.object_data.push(kill_object::ObjectData { id: 200 });
    grid.send(&gone, true);
    let end = Instant::now() + WAIT;
    loop {
        assert!(Instant::now() < end, "it never gave up");
        let update: AgentUpdate = grid.expect(WAIT).expect("an agent update");
        if update.agent_data.control_flags & AT_POS == 0 {
            break;
        }
    }
    grid.quit();
}

#[test]
fn pays_only_for_those_the_grid_vouches_for() {
    let (port, config) = api(&format!("owners = [\"{OWNER}\"]"));
    let mut grid = Grid::start("pay", &config);
    grid.arrive();
    grid.printed("now in Testville");
    // Every login asks once.
    grid.expect::<MoneyBalanceRequest>(WAIT).expect("a look at the balance");
    let header = format!("X-SecondLife-Owner-Key: {OWNER}\r\n");
    let pay = format!(",\"entity\":\"avatar\",\"agent\":\"{}\",\"amount\":5", Uuid::from_u128(88));

    let (_, body) = ask(port, &header, &command("pay", &pay)).join().unwrap();
    assert!(body.contains("needs proof"), "{body}");
    let (_, body) = ask(port, &header, &command("listcommands", "")).join().unwrap();
    assert!(body.contains("\"pay\""), "{body}");
    assert_eq!(ask(port, "", &command("listcommands", "")).join().unwrap().0, 403);

    // The owner's object proves itself by IM; a stranger's cannot.
    let authorize = command("authorize", &format!(",\"key\":\"{KEY}\""));
    grid.im(Uuid::from_u128(66), 19, &authorize);
    grid.printed("refused a request");
    let with_key = command("pay", &pay).replace(TOKEN, KEY);
    assert_eq!(ask(port, &header, &with_key).join().unwrap().0, 403);
    grid.im(OWNER, 19, &authorize);
    grid.printed("authorize for test");
    std::thread::sleep(Duration::from_millis(200));

    let answer = ask(port, &header, &with_key);
    grid.expect::<MoneyBalanceRequest>(WAIT).expect("a look at the balance");
    grid.tell_balance(100, None);
    let paid: MoneyTransferRequest = grid.expect(WAIT).expect("a payment");
    assert_eq!((paid.money_data.dest_id, paid.money_data.amount), (Uuid::from_u128(88), 5));
    grid.tell_balance(95, Some(&paid));
    let (_, body) = answer.join().unwrap();
    assert!(body.contains("\"success\":true"), "{body}");

    // More than there is.
    let answer = ask(port, &header, &with_key);
    grid.expect::<MoneyBalanceRequest>(WAIT).expect("a look at the balance");
    grid.tell_balance(4, None);
    assert!(answer.join().unwrap().1.contains("only L$4"));

    // The token never reaches the logs.
    let logs = std::fs::read_dir(grid.dir.join("logs")).unwrap();
    for log in logs.flatten() {
        assert!(!std::fs::read_to_string(log.path()).unwrap().contains(TOKEN));
    }
    grid.quit();
}

#[test]
fn tells_of_dialogs_and_answers_them() {
    let script = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/events", script.local_addr().unwrap());
    let (port, config) = api("hosts = [\"127.0.0.1\"]");
    let mut grid = Grid::start("dialog", &config);
    grid.arrive();
    grid.printed("now in Testville");
    let notify = |url: &str| command("notify", &format!(",\"action\":\"add\",\"type\":\"dialog\",\"url\":\"{url}\""));
    let (_, body) = ask(port, "", &notify("http://192.168.0.1/")).join().unwrap();
    assert!(body.contains("not permitted"), "{body}");
    let (_, body) = ask(port, "", &notify(&url)).join().unwrap();
    assert!(body.contains("\"success\":true"), "{body}");
    assert!(std::fs::read_to_string(grid.dir.join("notifications.toml")).unwrap().contains(&url));

    let object = Uuid::from_u128(500);
    let mut dialog = ScriptDialog::default();
    dialog.data.object_id = object;
    dialog.data.object_name = str_field("Menu");
    dialog.data.message = str_field("Pick one");
    dialog.data.chat_channel = -99;
    for label in ["Yes", "No"] {
        dialog.buttons.push(script_dialog::Buttons {
            button_label: str_field(label),
        });
    }
    grid.send(&dialog, true);
    let (mut stream, _) = script.accept().unwrap();
    let mut event = Vec::new();
    while !String::from_utf8_lossy(&event).contains("\"type\":\"dialog\"") {
        let mut buffer = [0; 4096];
        let size = stream.read(&mut buffer).unwrap();
        assert!(size > 0, "{}", String::from_utf8_lossy(&event));
        event.extend_from_slice(&buffer[..size]);
    }
    stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n").unwrap();

    let reply = command("replytoscriptdialog", &format!(",\"object\":\"{object}\",\"button\":\"No\""));
    let answer = ask(port, "", &reply);
    let pressed: ScriptDialogReply = grid.expect(WAIT).expect("a pressed button");
    assert_eq!(
        (
            pressed.data.chat_channel,
            pressed.data.button_index,
            field_str(&pressed.data.button_label).as_str()
        ),
        (-99, 1, "No")
    );
    assert!(answer.join().unwrap().1.contains("\"success\":true"));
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
