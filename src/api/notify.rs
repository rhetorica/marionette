//! Events sent out to whoever subscribed to them with `notify`.

use super::{Answer, Api, Params, lock, vector};
use crate::config;
use crate::world::World;
use aurora_net::{ChatSourceType, ChatType, NetEvent};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Mutex;
use tokio::sync::mpsc;
use uuid::Uuid;

pub const TYPES: [&str; 13] = [
    "local",
    "ownersay",
    "regionsayto",
    "message",
    "objectim",
    "group",
    "dialog",
    "permission",
    "lure",
    "teleport",
    "sit",
    "alert",
    "login",
];

const MOST_SUBSCRIPTIONS: usize = 50;
/// Events waiting for one address; more are dropped.
const LONGEST_QUEUE: usize = 200;
/// Failures in a row after which an address is given up.
const MOST_FAILURES: u32 = 10;

const IM_NORMAL: u8 = 0;
const IM_GROUP_OR_CONFERENCE: u8 = 17;
const IM_FROM_OBJECT: u8 = 19;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct Subscription {
    /// Name of the token that made it.
    token: String,
    url: String,
    types: Vec<String>,
}

/// `notifications.toml`: subscriptions survive a restart of the program.
#[derive(Default, Serialize, Deserialize)]
#[serde(default)]
struct Saved {
    subscription: Vec<Subscription>,
}

#[derive(Default)]
struct State {
    subscriptions: Vec<Subscription>,
    queues: HashMap<String, mpsc::Sender<Value>>,
    seat: Option<Uuid>,
}

pub struct Notifier {
    dir: PathBuf,
    state: Mutex<State>,
}

impl Notifier {
    pub fn new(dir: PathBuf) -> Result<Notifier, String> {
        let saved: Saved = config::load(&dir.join("notifications.toml"))?;
        Ok(Notifier {
            dir,
            state: Mutex::new(State {
                subscriptions: saved.subscription,
                ..Default::default()
            }),
        })
    }

    fn save(&self, state: &State) -> Result<(), String> {
        let saved = Saved {
            subscription: state.subscriptions.clone(),
        };
        config::write_private(&self.dir, "notifications.toml", &saved).map_err(|e| format!("notifications.toml: {e}"))
    }
}

impl Api {
    pub(super) fn notify(&self, token: &str, params: &Params) -> Answer {
        let action = params.need_text("action")?;
        let types = params.list("type")?;
        if let Some(unknown) = types.iter().find(|t| !TYPES.contains(&t.as_str())) {
            return Err(format!("there is no event type {unknown:?}; there are {}", TYPES.join(", ")));
        }
        let url = params.text("url")?;
        let mut state = lock(&self.notifier.state);
        let State { subscriptions, queues, .. } = &mut *state;
        match action {
            "add" | "set" => {
                let url = self.checked_url(url.ok_or("url is missing")?)?;
                if types.is_empty() {
                    return Err("type is missing".into());
                }
                if action == "set" {
                    // These types go to this address and to no other of ours.
                    for ours in subscriptions.iter_mut().filter(|s| s.token == token) {
                        ours.types.retain(|t| !types.contains(t));
                    }
                }
                let full = subscriptions.len() >= MOST_SUBSCRIPTIONS;
                match subscriptions.iter_mut().find(|s| s.token == token && s.url == url) {
                    Some(known) => {
                        known.types.extend(types);
                        known.types.sort();
                        known.types.dedup();
                    }
                    None if full => return Err("too many addresses already".into()),
                    None => subscriptions.push(Subscription {
                        token: token.to_owned(),
                        url,
                        types,
                    }),
                }
            }
            "remove" => {
                if types.is_empty() && url.is_none() {
                    return Err("give a type, a url or both; `purge` removes everything".into());
                }
                for ours in subscriptions
                    .iter_mut()
                    .filter(|s| s.token == token && url.is_none_or(|url| url == s.url))
                {
                    ours.types.retain(|t| !types.is_empty() && !types.contains(t));
                }
            }
            "purge" => subscriptions.retain(|s| s.token != token),
            "list" => {
                let ours = subscriptions.iter().filter(|s| s.token == token);
                return Ok(ours.map(|s| json!({ "url": s.url, "type": s.types })).collect());
            }
            _ => return Err("action must be add, set, remove, purge or list".into()),
        }
        subscriptions.retain(|s| !s.types.is_empty());
        queues.retain(|url, _| subscriptions.iter().any(|s| s.url == *url));
        self.notifier.save(&state)?;
        Ok(Value::Null)
    }

    /// Sends out what an event is to subscribers. `main` calls this after
    /// the world was updated.
    pub fn publish_event(&self, event: &NetEvent) {
        let (kind, data) = {
            let world = self.world();
            if let NetEvent::ObjectUpdates { .. } = event {
                let seat = world.seat().map(|seat| (seat.id, seat.name.clone()));
                let mut state = lock(&self.notifier.state);
                let id = seat.as_ref().map(|(id, _)| *id);
                if state.seat == id {
                    return;
                }
                state.seat = id;
                drop(state);
                ("sit", json!({ "object": id, "name": seat.and_then(|(_, name)| name) }))
            } else {
                match describe(event, &world) {
                    Some(described) => described,
                    None => return,
                }
            }
        };
        self.publish(kind, data);
    }

    pub fn publish(&self, kind: &str, mut data: Value) {
        let mut state = lock(&self.notifier.state);
        let State { subscriptions, queues, .. } = &mut *state;
        data["type"] = kind.into();
        for subscription in subscriptions.iter().filter(|s| s.types.iter().any(|t| t == kind)) {
            let queue = queues
                .entry(subscription.url.clone())
                .or_insert_with(|| self.start_delivery(subscription.url.clone()));
            if queue.try_send(data.clone()).is_err() {
                log::warn!("notify: an address is too slow, dropped a {kind} event");
            }
        }
    }

    /// One after the other, so that they arrive in order.
    fn start_delivery(&self, url: String) -> mpsc::Sender<Value> {
        let (tx, mut events) = mpsc::channel(LONGEST_QUEUE);
        let myself = self.myself.clone();
        self.runtime.spawn(async move {
            let mut failures = 0;
            while let Some(event) = events.recv().await {
                let Some(api) = myself.upgrade() else {
                    return;
                };
                let why = match api.post(&url, &event).await {
                    // A script's address dies with the script, or its region.
                    Ok(status @ (404 | 410)) => {
                        failures = MOST_FAILURES;
                        format!("status {status}")
                    }
                    Ok(status) if status >= 400 => {
                        failures += 1;
                        format!("status {status}")
                    }
                    Ok(_) => {
                        failures = 0;
                        continue;
                    }
                    Err(e) => {
                        failures += 1;
                        e
                    }
                };
                if failures >= MOST_FAILURES {
                    api.give_up(&url, &why);
                    return;
                }
            }
        });
        tx
    }

    fn give_up(&self, url: &str, why: &str) {
        let mut state = lock(&self.notifier.state);
        state.subscriptions.retain(|s| s.url != url);
        state.queues.remove(url);
        if let Err(e) = self.notifier.save(&state) {
            log::warn!("{e}");
        }
        self.show(format!("-- no more events to an address that does not answer ({why})"));
    }
}

/// The kind of an event and what subscribers are told of it.
fn describe(event: &NetEvent, world: &World) -> Option<(&'static str, Value)> {
    Some(match event {
        NetEvent::Chat(chat) if !chat.message.is_empty() && chat.source_id != world.me => {
            let kind = match chat.chat_type {
                ChatType::OwnerSay => "ownersay",
                ChatType::Region => "regionsayto",
                ChatType::StartTyping | ChatType::StopTyping => return None,
                _ => "local",
            };
            let source = match chat.source_type {
                ChatSourceType::System => "system",
                ChatSourceType::Agent => "avatar",
                ChatSourceType::Object => "object",
            };
            let volume = match chat.chat_type {
                ChatType::Whisper => "whisper",
                ChatType::Shout => "shout",
                ChatType::Debug => "debug",
                _ => "normal",
            };
            let data = json!({
                "from": chat.source_id,
                "name": chat.from_name,
                "owner": chat.owner_id,
                "source": source,
                "volume": volume,
                "position": vector(chat.position),
                "message": chat.message,
            });
            (kind, data)
        }
        NetEvent::InstantMessage(im) => match im.dialog {
            IM_NORMAL if !im.from_group => (
                "message",
                json!({ "agent": im.from_agent_id, "name": im.from_name, "message": im.message, "offline": im.offline }),
            ),
            IM_FROM_OBJECT => (
                "objectim",
                json!({ "object": im.session_id, "name": im.from_name, "owner": im.from_agent_id, "message": im.message }),
            ),
            IM_GROUP_OR_CONFERENCE if im.from_agent_id != world.me => {
                ("group", group(world, im.session_id, im.from_agent_id, &im.from_name, &im.message))
            }
            _ => {
                let lure = world.lures.back().filter(|lure| lure.id == im.session_id)?;
                let data = json!({ "lure": lure.id, "agent": lure.from, "name": lure.from_name, "message": lure.message });
                ("lure", data)
            }
        },
        NetEvent::SessionInvite(invite) if !invite.message.is_empty() => (
            "group",
            group(world, invite.session, invite.from, &invite.from_name, &invite.message),
        ),
        NetEvent::ScriptDialog { .. } => {
            let dialog = world.dialogs.back()?;
            let data = json!({
                "dialog": dialog.id,
                "object": dialog.object,
                "name": dialog.object_name,
                "owner": dialog.owner,
                "message": dialog.message,
                "channel": dialog.channel,
                "button": dialog.buttons,
            });
            ("dialog", data)
        }
        NetEvent::ScriptQuestion { .. } => {
            let question = world.questions.back()?;
            let data = json!({
                "request": question.id,
                "object": question.object,
                "name": question.object_name,
                "owner_name": question.owner_name,
                "permissions": super::commands::permission_names(question.permissions),
            });
            ("permission", data)
        }
        NetEvent::Alert { message } => ("alert", json!({ "message": message })),
        NetEvent::RegionRestart(notice) => (
            "alert",
            json!({ "message": "the region is about to restart", "restart_in": notice.seconds }),
        ),
        NetEvent::LoggedIn(_) => ("login", json!({ "online": true })),
        NetEvent::Disconnected { reason, .. } => ("login", json!({ "online": false, "message": reason })),
        _ => return None,
    })
}

fn group(world: &World, session: Uuid, from: Uuid, from_name: &str, message: &str) -> Value {
    let name = world.groups.iter().find(|g| g.id == session).map(|g| &g.name);
    json!({ "group": session, "group_name": name, "agent": from, "name": from_name, "message": message })
}
