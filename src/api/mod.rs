//! The RPC API: one set of commands, whether they come by instant message or
//! over HTTP. Each is a small task that asks `main` to do something through
//! an `Order` and waits for the grid's events to tell how it went.

pub mod access;
mod commands;
pub mod http;
mod inventory;
pub mod notify;
mod people;

pub use commands::COMMANDS;

use crate::motion::{Goal, Speed};
use crate::travel::Place;
use crate::world::World;
use access::{Access, Sender};
use aurora_net::{NetCommand, NetEvent};
use glam::Vec3;
use notify::Notifier;
use serde_json::{Map, Value, json};
use std::collections::VecDeque;
use std::sync::{Arc, Mutex, MutexGuard, Weak};
use std::time::{Duration, Instant};
use tokio::sync::oneshot;
use uuid::Uuid;

/// `llHTTPRequest` waits a minute for its answer.
const LONGEST_ANSWER: Duration = Duration::from_secs(55);
const REFUSALS_SHOWN_EVERY: Duration = Duration::from_secs(10);
const CALLBACK_TIMEOUT: Duration = Duration::from_secs(20);

/// The scripts' own web addresses (`llRequestURL`).
const SIMULATOR_HOSTS: [&str; 2] = [".secondlife.io", ".lindenlab.com"];

pub type Ended = Result<Vec3, String>;

/// What `main` does for a command.
pub enum Order {
    Net(NetCommand),
    Teleport {
        request: Uuid,
        to: Place,
    },
    /// Any other command that ends in a teleport.
    TeleportBy(NetCommand),
    Move {
        goal: Goal,
        speed: Speed,
        near: f32,
        limit: Option<Duration>,
        ended: oneshot::Sender<Ended>,
    },
    StopMoving,
    Face(Vec3),
    Fly(bool),
    StandUp,
    SitOnGround,
    Show(String),
}

/// The token is wrong, or not for this caller. It does not say which.
pub struct Denied;

type Watcher = Box<dyn FnMut(&NetEvent) -> bool + Send>;
type Answer = Result<Value, String>;

pub struct Api {
    orders: crossbeam_channel::Sender<Order>,
    world: Arc<Mutex<World>>,
    access: Mutex<Access>,
    watchers: Mutex<Vec<Watcher>>,
    web: reqwest::Client,
    runtime: tokio::runtime::Handle,
    /// Hosts of callbacks besides Linden Lab's.
    callback_hosts: Vec<String>,
    pub notifier: Notifier,
    /// One payment at a time, and the confirmations already seen: they name
    /// only the amount and who got it, and may come twice.
    payments: tokio::sync::Mutex<VecDeque<Uuid>>,
    last_refusal: Mutex<Option<Instant>>,
    myself: Weak<Api>,
}

pub fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

impl Api {
    pub fn new(
        orders: crossbeam_channel::Sender<Order>,
        world: Arc<Mutex<World>>,
        access: Access,
        web: reqwest::Client,
        runtime: tokio::runtime::Handle,
        callback_hosts: Vec<String>,
        notifier: Notifier,
    ) -> Arc<Api> {
        Arc::new_cyclic(|myself| Api {
            orders,
            world,
            access: Mutex::new(access),
            watchers: Mutex::new(Vec::new()),
            web,
            runtime,
            callback_hosts,
            notifier,
            payments: Default::default(),
            last_refusal: Mutex::new(None),
            myself: myself.clone(),
        })
    }

    /// `main` tells every event here, after the world was updated.
    pub fn on_event(&self, event: &NetEvent) {
        lock(&self.watchers).retain_mut(|watcher| !watcher(event));
    }

    fn world(&self) -> MutexGuard<'_, World> {
        lock(&self.world)
    }

    fn order(&self, order: Order) {
        let _ = self.orders.send(order);
    }

    fn show(&self, line: String) {
        self.order(Order::Show(line));
    }

    fn send(&self, command: NetCommand) {
        self.order(Order::Net(command));
    }

    /// Does `start`, then waits for the first event that `pick` makes
    /// something of.
    async fn wait_for<T: Send + 'static>(
        &self,
        limit: Duration,
        start: impl FnOnce(),
        mut pick: impl FnMut(&NetEvent) -> Option<T> + Send + 'static,
    ) -> Option<T> {
        let (tx, rx) = oneshot::channel();
        let mut tx = Some(tx);
        lock(&self.watchers).push(Box::new(move |event| {
            if tx.as_ref().is_none_or(oneshot::Sender::is_closed) {
                return true;
            }
            let Some(found) = pick(event) else {
                return false;
            };
            if let Some(tx) = tx.take() {
                let _ = tx.send(found);
            }
            true
        }));
        start();
        tokio::time::timeout(limit, rx).await.ok()?.ok()
    }

    /// Looks at the world again on every event, until `ready` or the limit.
    async fn until(&self, limit: Duration, ready: impl Fn(&World) -> bool + Send + 'static) -> bool {
        if ready(&self.world()) {
            return true;
        }
        let world = self.world.clone();
        self.wait_for(limit, || (), move |_| ready(&lock(&world)).then_some(()))
            .await
            .is_some()
    }

    /// One request, from whichever transport. The answer is for the sender,
    /// unless the request names a callback: that gets the result instead.
    pub async fn request(&self, asked: Map<String, Value>, sender: Sender) -> Result<Value, Denied> {
        let text = |key: &str| asked.get(key).and_then(Value::as_str).unwrap_or_default().to_owned();
        let command = text("command");
        let identified = lock(&self.access).identify(&text("token"), sender, Instant::now());
        let Some(caller) = identified else {
            self.refused(sender);
            return Err(Denied);
        };
        let id = asked.get("id").cloned();
        let answer = move |result: Answer| envelope(&command, id.as_ref(), result);

        let command: String = text("command").chars().take(40).collect();
        self.show(format!("-- {command} for {} ({})", caller.name, describe(sender)));
        let callback = match asked.get("callback").map(|url| self.checked_url(url.as_str().unwrap_or_default())) {
            None => None,
            Some(Ok(url)) => Some(url),
            Some(Err(e)) => return Ok(answer(Err(e))),
        };
        let refusal = lock(&self.access).refusal(&caller, &command);
        if !["authorize", "listcommands"].contains(&command.as_str())
            && let Some(why) = refusal
        {
            return Ok(answer(Err(why)));
        }
        let Some(api) = self.myself.upgrade() else {
            return Err(Denied);
        };
        let params = Params(asked);
        // A task of its own: it ends properly even if the client hangs up.
        let work = tokio::spawn({
            let (api, callback) = (api.clone(), callback.clone());
            async move { api.run(&command, &caller, params, callback).await }
        });
        if let Some(url) = callback {
            tokio::spawn(async move {
                let result = work.await.unwrap_or_else(|_| Err("the command failed inside Marionette".into()));
                api.call_back(&url, &answer(result)).await;
            });
            return Ok(json!({ "success": true, "accepted": true }));
        }
        Ok(answer(match tokio::time::timeout(LONGEST_ANSWER, work).await {
            Ok(Ok(result)) => result,
            Ok(Err(_)) => Err("the command failed inside Marionette".into()),
            Err(_) => Err("no result yet, and this answer cannot wait longer: use a callback".into()),
        }))
    }

    /// A request by instant message, answered by one, except that objects
    /// cannot receive any: theirs is answered through a callback or not at all.
    pub async fn request_by_im(&self, asked: Map<String, Value>, from: Uuid, from_object: bool) {
        let Ok(answer) = self.request(asked, Sender::Grid(from)).await else {
            return;
        };
        if !from_object {
            self.send(NetCommand::SendIm {
                to: from,
                message: answer.to_string(),
            });
        } else if let Some(error) = answer.get("error") {
            self.show(format!("-- could not tell the object: {error}"));
        }
    }

    /// Says so now and then: anyone can knock, and as often as they like.
    fn refused(&self, sender: Sender) {
        let mut last = lock(&self.last_refusal);
        if last.is_none_or(|then| then.elapsed() > REFUSALS_SHOWN_EVERY) {
            *last = Some(Instant::now());
            self.show(format!("-- refused a request from {}", describe(sender)));
        }
    }

    /// Callbacks go to scripts' own addresses, unless the configuration says
    /// otherwise: a request must not make us knock on just any door.
    fn checked_url(&self, url: &str) -> Result<String, String> {
        let parsed = reqwest::Url::parse(url).map_err(|_| "not a web address".to_owned())?;
        let host = parsed.host_str().unwrap_or_default().to_ascii_lowercase();
        let ours =
            SIMULATOR_HOSTS.iter().any(|end| host.ends_with(end)) || self.callback_hosts.iter().any(|h| h.eq_ignore_ascii_case(&host));
        if !["http", "https"].contains(&parsed.scheme()) || !ours {
            return Err(format!("callbacks to {host:?} are not permitted by callback_hosts"));
        }
        Ok(url.to_owned())
    }

    async fn call_back(&self, url: &str, body: &Value) {
        if let Err(e) = self.post(url, body).await {
            self.show(format!("-- a callback failed: {e}"));
        }
    }

    /// The HTTP status of the answer, if there was one.
    async fn post(&self, url: &str, body: &Value) -> Result<u16, String> {
        let sent = self
            .web
            .post(url)
            .timeout(CALLBACK_TIMEOUT)
            .header("Content-Type", "application/json")
            .body(body.to_string())
            .send()
            .await;
        // The address is a secret of the script's.
        sent.map(|answer| answer.status().as_u16()).map_err(|e| e.without_url().to_string())
    }
}

fn envelope(command: &str, id: Option<&Value>, result: Answer) -> Value {
    let mut answer = match result {
        Ok(Value::Null) => json!({ "command": command, "success": true }),
        Ok(data) => json!({ "command": command, "success": true, "data": data }),
        Err(error) => json!({ "command": command, "success": false, "error": error }),
    };
    if let Some(id) = id {
        answer["id"] = id.clone();
    }
    answer
}

fn describe(sender: Sender) -> String {
    match sender {
        Sender::Grid(owner) => format!("IM, {owner}"),
        Sender::Web { address, .. } => format!("HTTP, {address}"),
    }
}

/// An instant message that is a request, rather than conversation.
pub fn request_in(message: &str) -> Option<Map<String, Value>> {
    if !message.trim_start().starts_with('{') {
        return None;
    }
    match serde_json::from_str(message) {
        Ok(Value::Object(asked)) if asked.contains_key("command") && asked.contains_key("token") => Some(asked),
        _ => None,
    }
}

/// The parameters of a request, with errors that say which one is wrong.
struct Params(Map<String, Value>);

impl Params {
    fn get(&self, key: &str) -> Option<&Value> {
        self.0.get(key).filter(|value| !value.is_null())
    }

    fn text(&self, key: &str) -> Result<Option<&str>, String> {
        match self.get(key) {
            None => Ok(None),
            Some(Value::String(text)) => Ok(Some(text)),
            Some(_) => Err(format!("{key} must be text")),
        }
    }

    fn need_text(&self, key: &str) -> Result<&str, String> {
        self.text(key)?.ok_or_else(|| format!("{key} is missing"))
    }

    fn uuid(&self, key: &str) -> Result<Option<Uuid>, String> {
        self.text(key)?
            .map(|text| text.trim().parse().map_err(|_| format!("{key} must be a UUID")))
            .transpose()
    }

    fn need_uuid(&self, key: &str) -> Result<Uuid, String> {
        self.uuid(key)?.ok_or_else(|| format!("{key} is missing"))
    }

    fn integer(&self, key: &str) -> Result<Option<i32>, String> {
        self.get(key)
            .map(|value| {
                let number = value.as_i64().and_then(|n| n.try_into().ok());
                number.ok_or_else(|| format!("{key} must be a whole number"))
            })
            .transpose()
    }

    fn number(&self, key: &str) -> Result<Option<f32>, String> {
        self.get(key)
            .map(|value| {
                let number = value.as_f64().map(|n| n as f32).filter(|n| n.is_finite());
                number.ok_or_else(|| format!("{key} must be a number"))
            })
            .transpose()
    }

    /// A distance or duration: `usual` if left out.
    fn within(&self, key: &str, usual: f32, least: f32, most: f32) -> Result<f32, String> {
        let number = self.number(key)?.unwrap_or(usual);
        if !(least..=most).contains(&number) {
            return Err(format!("{key} must be from {least} to {most}"));
        }
        Ok(number)
    }

    /// LSL has no booleans: its TRUE is 1.
    fn flag(&self, key: &str) -> Result<Option<bool>, String> {
        self.get(key)
            .map(|value| match (value.as_bool(), value.as_i64()) {
                (Some(flag), _) => Ok(flag),
                (_, Some(number @ (0 | 1))) => Ok(number == 1),
                _ => Err(format!("{key} must be true or false")),
            })
            .transpose()
    }

    /// `[x, y, z]`, or LSL's `"<x, y, z>"`.
    fn vector(&self, key: &str) -> Result<Option<Vec3>, String> {
        let Some(value) = self.get(key) else {
            return Ok(None);
        };
        let numbers: Option<Vec<f32>> = match value {
            Value::Array(list) => list.iter().map(|n| n.as_f64().map(|n| n as f32)).collect(),
            Value::String(text) => text
                .trim()
                .strip_prefix('<')
                .and_then(|text| text.strip_suffix('>'))
                .and_then(|text| text.split(',').map(|n| n.trim().parse().ok()).collect()),
            _ => None,
        };
        match numbers.as_deref() {
            Some(&[x, y, z]) if x.is_finite() && y.is_finite() && z.is_finite() => Ok(Some(Vec3::new(x, y, z))),
            _ => Err(format!("{key} must be [x, y, z] or \"<x, y, z>\"")),
        }
    }

    /// A list of texts; a single text counts as a list of one.
    fn list(&self, key: &str) -> Result<Vec<String>, String> {
        let wrong = || format!("{key} must be a list of texts");
        match self.get(key) {
            None => Ok(Vec::new()),
            Some(Value::String(text)) => Ok(vec![text.clone()]),
            Some(Value::Array(list)) => list.iter().map(|v| v.as_str().map(str::to_owned).ok_or_else(wrong)).collect(),
            Some(_) => Err(wrong()),
        }
    }
}

fn vector(v: Vec3) -> Value {
    // Not the noise of f32 written as f64.
    let round = |n: f32| (f64::from(n) * 1000.0).round() / 1000.0;
    json!([round(v.x), round(v.y), round(v.z)])
}

/// Only the fields asked for in `data`, to fit what a script can read.
fn fields(wanted: &[String], mut value: Value) -> Value {
    if wanted.is_empty() {
        return value;
    }
    match &mut value {
        Value::Array(list) => list.iter_mut().for_each(|v| *v = fields(wanted, v.take())),
        Value::Object(map) => map.retain(|key, _| wanted.contains(key)),
        _ => {}
    }
    value
}

#[cfg(test)]
mod tests {
    use super::*;

    fn params(value: Value) -> Params {
        match value {
            Value::Object(map) => Params(map),
            _ => panic!("not an object"),
        }
    }

    #[test]
    fn values_may_be_written_as_in_lsl() {
        let p = params(json!({ "a": [1, 2.5, -3], "b": "<1.0, 2.50000, -3>" }));
        assert_eq!(p.vector("a"), Ok(Some(Vec3::new(1.0, 2.5, -3.0))));
        assert_eq!(p.vector("b"), p.vector("a"));
        assert_eq!(p.vector("z"), Ok(None));
        let p = params(json!({ "a": true, "b": 0, "c": 2, "d": "yes" }));
        assert_eq!((p.flag("a"), p.flag("b")), (Ok(Some(true)), Ok(Some(false))));
        assert!(p.flag("c").is_err() && p.flag("d").is_err());
    }

    #[test]
    fn bad_vectors_are_refused() {
        let p = params(json!({ "c": "1,2,3", "d": [1, 2], "e": "<nan, 0, 0>" }));
        assert!(["c", "d", "e"].iter().all(|key| p.vector(key).is_err()));
    }

    #[test]
    fn numbers_keep_to_their_bounds() {
        let p = params(json!({ "range": 5000, "amount": 1.5, "big": 5_000_000_000_i64 }));
        assert!(p.within("range", 10.0, 0.0, 256.0).is_err());
        assert_eq!(p.within("other", 10.0, 0.0, 256.0), Ok(10.0));
        assert!(p.integer("amount").is_err() && p.integer("big").is_err());
    }

    #[test]
    fn conversation_is_not_a_request() {
        assert!(request_in("hello {there}").is_none());
        assert!(request_in("{\"command\": \"sit\"}").is_none());
        assert!(request_in("{\"command\": \"sit\", \"token\": \"x\"}").is_some());
    }

    #[test]
    fn answers_can_be_cut_down() {
        let all = json!([{ "id": 1, "name": "a" }, { "id": 2, "name": "b" }]);
        assert_eq!(fields(&["id".into()], all), json!([{ "id": 1 }, { "id": 2 }]));
    }
}
