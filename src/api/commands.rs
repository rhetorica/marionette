//! What each command does.

use super::access::Caller;
use super::{Answer, Api, Order, Params, envelope, fields, vector};
use crate::motion::{Goal, Speed};
use crate::travel::Place;
use crate::world::{Object, World};
use aurora_net::groups::powers;
use aurora_net::{AttachRequest, ChatType, NetCommand, NetEvent};
use glam::Vec3;
use serde_json::{Value, json};
use std::collections::HashSet;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::oneshot;
use uuid::Uuid;

pub const COMMANDS: [&str; 30] = [
    "animation",
    "attach",
    "authorize",
    "batchavatarkeytoname",
    "batchavatarnametokey",
    "detach",
    "fly",
    "follow",
    "getattachments",
    "getavatarsdata",
    "getbalance",
    "getobjectsdata",
    "getregiondata",
    "getselfdata",
    "inventory",
    "invite",
    "listcommands",
    "notify",
    "pay",
    "relax",
    "replytoscriptdialog",
    "replytoscriptpermissionrequest",
    "replytoteleportlure",
    "sit",
    "stand",
    "teleport",
    "tell",
    "touch",
    "turnto",
    "walkto",
];

const TELEPORT: Duration = Duration::from_secs(50);
const SIT: Duration = Duration::from_secs(10);
const WEAR: Duration = Duration::from_secs(20);
const PAYMENT: Duration = Duration::from_secs(30);
/// For the grid to complain about something it only answers when it fails.
const COMPLAINT: Duration = Duration::from_secs(3);
/// Payment confirmations remembered.
const MOST_PAYMENTS: usize = 100;
const MOST_NAMES: usize = 100;

/// Instant message dialogs (`EInstantMessage`).
const IM_GROUP_START: u8 = 15;
const IM_GROUP_SEND: u8 = 17;
const IM_LURE_DECLINED: u8 = 24;

const ASSET_OBJECT: i32 = 6;
const ASSET_ANIMATION: i32 = 20;

const PERMISSION_DEBIT: i32 = 0x2;
const PERMISSIONS: [(i32, &str); 14] = [
    (PERMISSION_DEBIT, "debit"),
    (0x4, "take_controls"),
    (0x10, "trigger_animation"),
    (0x20, "attach"),
    (0x80, "change_links"),
    (0x400, "track_camera"),
    (0x800, "control_camera"),
    (0x1000, "teleport"),
    (0x2000, "experience"),
    (0x4000, "silent_estate_management"),
    (0x8000, "override_animations"),
    (0x10000, "return_objects"),
    (0x40, "release_ownership"),
    (0x200, "change_permissions"),
];

pub fn permission_names(mask: i32) -> Vec<&'static str> {
    PERMISSIONS
        .iter()
        .filter(|(bit, _)| mask & bit != 0)
        .map(|(_, name)| *name)
        .collect()
}

/// Attachment points by number, named as Corrade does.
const POINTS: [&str; 56] = [
    "Default",
    "Chest",
    "Skull",
    "LeftShoulder",
    "RightShoulder",
    "LeftHand",
    "RightHand",
    "LeftFoot",
    "RightFoot",
    "Spine",
    "Pelvis",
    "Mouth",
    "Chin",
    "LeftEar",
    "RightEar",
    "LeftEyeball",
    "RightEyeball",
    "Nose",
    "RightUpperArm",
    "RightForearm",
    "LeftUpperArm",
    "LeftForearm",
    "RightHip",
    "RightUpperLeg",
    "RightLowerLeg",
    "LeftHip",
    "LeftUpperLeg",
    "LeftLowerLeg",
    "Stomach",
    "LeftPec",
    "RightPec",
    "HUDCenter2",
    "HUDTopRight",
    "HUDTop",
    "HUDTopLeft",
    "HUDCenter",
    "HUDBottomLeft",
    "HUDBottom",
    "HUDBottomRight",
    "Neck",
    "Root",
    "LeftHandRing1",
    "RightHandRing1",
    "TailBase",
    "TailTip",
    "LeftWing",
    "RightWing",
    "FaceJaw",
    "FaceLeftEar",
    "FaceRightEar",
    "FaceLeftEye",
    "FaceRightEye",
    "FaceTongue",
    "Groin",
    "HindLeftFoot",
    "HindRightFoot",
];

/// "Left Hand", "lefthand" and "5" are the same point.
fn point(name: &str) -> Option<u8> {
    let plain = |text: &str| text.replace([' ', '_'], "").to_ascii_lowercase();
    let wanted = plain(name);
    if let Ok(number) = wanted.parse::<u8>() {
        return (usize::from(number) < POINTS.len()).then_some(number);
    }
    POINTS.iter().position(|point| plain(point) == wanted).map(|i| i as u8)
}

fn point_name(point: u8) -> &'static str {
    POINTS.get(usize::from(point)).copied().unwrap_or("Unknown")
}

/// Content ratings by `SimAccess`.
fn rating(access: u8) -> &'static str {
    match access {
        13 => "general",
        21 => "moderate",
        42 => "adult",
        _ => "unknown",
    }
}

/// The square of the world map a region handle stands for.
fn grid_square(handle: u64) -> [u32; 2] {
    [(handle >> 32) as u32 / 256, handle as u32 / 256]
}

fn speed(params: &Params) -> Result<Speed, String> {
    match params.get("speed") {
        None => Ok(Speed::Walk),
        Some(Value::String(word)) if word == "walk" => Ok(Speed::Walk),
        Some(Value::String(word)) if word == "run" => Ok(Speed::Run),
        Some(Value::Number(_)) => Ok(Speed::Limit(params.within("speed", 0.0, 0.5, 50.0)?)),
        Some(_) => Err("speed must be \"walk\", \"run\" or a number of metres per second".into()),
    }
}

/// How the teleport under way ends. `request` is ours, for one that starts
/// with looking up the region.
fn teleport_end(event: &NetEvent, request: Option<Uuid>) -> Option<Result<Vec3, String>> {
    match event {
        NetEvent::AgentMovementComplete { position, .. } => Some(Ok(*position)),
        NetEvent::TeleportRegionResolved {
            request: answered,
            result: Err(e),
        } if Some(*answered) == request => Some(Err(e.to_string())),
        NetEvent::TeleportFailed { reason, code, .. } => {
            let reason = if reason.is_empty() {
                code.clone().unwrap_or_default()
            } else {
                reason.clone()
            };
            Some(Err(format!("the teleport failed: {reason}")))
        }
        NetEvent::Disconnected { .. } => Some(Err("the connection was lost".into())),
        _ => None,
    }
}

impl Api {
    pub(super) async fn run(self: Arc<Self>, command: &str, caller: &Caller, params: Params, callback: Option<String>) -> Answer {
        let p = &params;
        match command {
            "authorize" => {
                let key = p.need_text("key")?;
                super::lock(&self.access).authorize(caller, key, Instant::now())?;
                return Ok(json!({ "expires_in": super::access::KEY_LIFE.as_secs() }));
            }
            "listcommands" => return Ok(json!(super::lock(&self.access).permitted(caller, &COMMANDS))),
            "notify" => return self.notify(&caller.name, p),
            _ if !COMMANDS.contains(&command) => return Err(format!("there is no command {command:?}")),
            _ if !self.world().online => return Err("the bot is not connected".into()),
            _ => {}
        }
        match command {
            "tell" => self.tell(p).await,
            "teleport" => self.teleport(p).await,
            "walkto" => {
                let place = p.vector("position")?.ok_or("position is missing")?;
                let near = p.within("vicinity", 2.0, 0.5, 50.0)?;
                let limit = Duration::from_secs_f32(p.within("duration", 30_000.0, 100.0, 600_000.0)? / 1000.0);
                let ended = self.start_moving(Goal::Place(place), speed(p)?, near, Some(limit))?;
                let position = ended.await.map_err(|_| "the movement was interrupted")??;
                Ok(json!({ "position": vector(position) }))
            }
            "follow" => self.follow(p, callback).await,
            "fly" => {
                if let Some(fly) = p.flag("fly")? {
                    self.order(Order::Fly(fly));
                    return Ok(json!({ "flying": fly }));
                }
                Ok(json!({ "flying": self.world().flying }))
            }
            "turnto" => {
                let place = p.vector("position")?.ok_or("position is missing")?;
                self.order(Order::Face(place));
                Ok(Value::Null)
            }
            "sit" => self.sit(p).await,
            "relax" => {
                self.order(Order::SitOnGround);
                Ok(Value::Null)
            }
            "stand" => {
                self.order(Order::StandUp);
                match self.until(SIT, |world| world.own().is_none_or(|own| own.parent == 0)).await {
                    true => Ok(Value::Null),
                    false => Err("the bot is still sitting; the object may not let it go".into()),
                }
            }
            "touch" => {
                let object = self.object(p).await?;
                self.send(NetCommand::Touch { local_id: object.local_id });
                Ok(json!({ "object": object.id }))
            }
            "replytoscriptdialog" => self.reply_to_dialog(p),
            "replytoscriptpermissionrequest" => self.reply_to_question(p),
            "replytoteleportlure" => self.reply_to_lure(p).await,
            "attach" => self.attach(p).await,
            "detach" => self.detach(p).await,
            "getattachments" => {
                self.name_objects(&self.world_attachments()).await;
                let worn = self.world_attachments();
                let worn = worn
                    .iter()
                    .map(|o| json!({ "point": point_name(o.point), "name": o.name, "object": o.id, "item": o.item }));
                Ok(fields(&p.list("data")?, worn.collect()))
            }
            "animation" => self.animation(p).await,
            "inventory" => match p.need_text("action")? {
                "ls" => Ok(fields(&p.list("data")?, self.list_folder(p.text("path")?.unwrap_or("/")).await?)),
                _ => Err("the only action is ls".into()),
            },
            "getselfdata" => Ok(fields(&p.list("data")?, self_data(&self.world()))),
            "getregiondata" => Ok(fields(&p.list("data")?, region_data(&self.world())?)),
            "getavatarsdata" => self.avatars(p).await,
            "getobjectsdata" => self.objects(p).await,
            "batchavatarkeytoname" => {
                let ids = p.list("avatars")?;
                let ids: Result<Vec<Uuid>, _> = ids
                    .iter()
                    .map(|id| id.trim().parse().map_err(|_| format!("not a UUID: {id}")))
                    .collect();
                let ids = ids?;
                if ids.len() > MOST_NAMES {
                    return Err(format!("no more than {MOST_NAMES} at a time"));
                }
                Ok(json!(self.names(&ids).await))
            }
            "batchavatarnametokey" => {
                let names = p.list("avatars")?;
                if names.len() > 20 {
                    return Err("no more than 20 at a time".into());
                }
                let mut found = serde_json::Map::new();
                for name in names {
                    if let Ok(id) = self.avatar_named(&name).await {
                        found.insert(name, json!(id));
                    }
                }
                Ok(found.into())
            }
            "invite" => self.invite(p).await,
            "pay" => self.pay(p).await,
            "getbalance" => Ok(json!(self.balance().await?)),
            _ => Err(format!("{command} does nothing yet")),
        }
    }

    fn world_attachments(&self) -> Vec<Object> {
        self.world().attachments()
    }

    async fn tell(&self, p: &Params) -> Answer {
        let message = p.need_text("message")?.to_owned();
        if message.is_empty() {
            return Err("message is empty".into());
        }
        match p.need_text("entity")? {
            "local" => {
                let chat_type = match p.text("type")?.unwrap_or("normal").to_ascii_lowercase().as_str() {
                    "normal" => ChatType::Normal,
                    "whisper" => ChatType::Whisper,
                    "shout" => ChatType::Shout,
                    _ => return Err("type must be normal, whisper or shout".into()),
                };
                let channel = p.integer("channel")?.unwrap_or(0);
                self.send(NetCommand::Chat {
                    message,
                    channel,
                    chat_type,
                });
            }
            "avatar" => {
                let to = self.agent(p).await?;
                self.send(NetCommand::SendIm { to, message });
            }
            "group" => {
                let group = self.group(p)?.id;
                self.open_group_chat(group).await?;
                for part in aurora_net::message_split::message_parts(&message) {
                    self.group_im(group, IM_GROUP_SEND, part);
                }
            }
            _ => return Err("entity must be local, avatar or group".into()),
        }
        Ok(Value::Null)
    }

    fn group_im(&self, group: Uuid, dialog: u8, message: &str) {
        self.send(NetCommand::SendImDialog {
            to: group,
            dialog,
            id: group,
            message: message.to_owned(),
            bucket: Vec::new(),
        });
    }

    async fn open_group_chat(&self, group: Uuid) -> Result<(), String> {
        if self.world().sessions.contains(&group) {
            return Ok(());
        }
        let start = || self.group_im(group, IM_GROUP_START, "");
        let started = self.wait_for(SIT, start, move |event| match event {
            NetEvent::SessionStarted {
                temp_session,
                session,
                success,
                error,
                ..
            } if [*temp_session, *session].contains(&group) => Some(if *success { Ok(()) } else { Err(error.clone()) }),
            _ => None,
        });
        match started.await {
            Some(Ok(())) => Ok(()),
            Some(Err(e)) => Err(format!("the group chat did not open: {e}")),
            None => Err("the group chat did not open".into()),
        }
    }

    async fn teleport(&self, p: &Params) -> Answer {
        let request = Uuid::new_v4();
        let order = match p.text("entity")?.unwrap_or("region") {
            "region" => {
                let region = p.need_text("region")?.trim().to_owned();
                let position = p.vector("position")?.unwrap_or(Vec3::new(128.0, 128.0, 25.0));
                Order::Teleport {
                    request,
                    to: Place { region, position },
                }
            }
            "home" => Order::TeleportBy(NetCommand::TeleportHome),
            "landmark" => {
                let landmark = self.item(p.need_text("item")?).await?;
                Order::TeleportBy(NetCommand::TeleportLandmark(landmark.asset_id))
            }
            _ => return Err("entity must be region, home or landmark".into()),
        };
        self.teleport_with(order, Some(request)).await
    }

    async fn teleport_with(&self, order: Order, request: Option<Uuid>) -> Answer {
        // Within a region the agent is told so, not moved in anew.
        let world = self.world.clone();
        let end = move |event: &NetEvent| match event {
            NetEvent::TeleportLocal { .. } => Some(Ok(super::lock(&world).own_position())),
            _ => teleport_end(event, request),
        };
        let position = self
            .wait_for(TELEPORT, || self.order(order), end)
            .await
            .ok_or("the teleport did not finish in time")??;
        // The region says its name about when we arrive, before or after.
        self.until(Duration::from_secs(5), |world| world.region_info().is_some()).await;
        let region = self.world().region_info().map(|region| region.name.clone());
        Ok(json!({ "region": region, "position": vector(position) }))
    }

    fn start_moving(
        &self,
        goal: Goal,
        speed: Speed,
        near: f32,
        limit: Option<Duration>,
    ) -> Result<oneshot::Receiver<super::Ended>, String> {
        if self.world().own().is_some_and(|own| own.parent != 0) {
            return Err("the bot is sitting: stand first".into());
        }
        let (ended, result) = oneshot::channel();
        self.order(Order::Move {
            goal,
            speed,
            near,
            limit,
            ended,
        });
        Ok(result)
    }

    async fn follow(self: Arc<Self>, p: &Params, callback: Option<String>) -> Answer {
        match p.text("action")?.unwrap_or("start") {
            "start" => {}
            "stop" => {
                self.order(Order::StopMoving);
                return Ok(Value::Null);
            }
            _ => return Err("action must be start or stop".into()),
        }
        let target = p.need_uuid("target")?;
        if target == self.world().me {
            return Err("the bot cannot follow itself".into());
        }
        if self.world().locate(target).is_none() {
            return Err("the bot does not see this target in its region".into());
        }
        let near = p.within("vicinity", 3.0, 0.5, 50.0)?;
        let limit = match p.get("duration") {
            Some(_) => Some(Duration::from_secs_f32(p.within("duration", 0.0, 1000.0, 86_400_000.0)? / 1000.0)),
            None => None,
        };
        let ended = self.start_moving(Goal::Target(target), speed(p)?, near, limit)?;
        // The answer says that it began; a callback also hears how it ends.
        if let Some(url) = callback {
            let id = p.get("id").cloned();
            tokio::spawn(async move {
                let result = ended.await.unwrap_or_else(|_| Err("the movement was interrupted".into()));
                let why = result.err().unwrap_or_else(|| "stopped".into());
                let answer = envelope("follow", id.as_ref(), Ok(json!({ "following": false, "ended": why })));
                self.call_back(&url, &answer).await;
            });
        }
        Ok(json!({ "following": true }))
    }

    async fn sit(&self, p: &Params) -> Answer {
        let object = self.object(p).await?;
        let handle = self.world().region.ok_or("the bot is nowhere yet")?;
        let offset = p.vector("offset")?.unwrap_or(Vec3::ZERO);
        self.order(Order::StopMoving);
        let start = || {
            self.send(NetCommand::RequestSit {
                handle,
                target: object.id,
                offset,
            })
        };
        // The region answers with a seat, or with a notice why not.
        let seat = self
            .wait_for(SIT, start, |event| match event {
                NetEvent::SitResponse { object, .. } => Some(Ok(*object)),
                NetEvent::Alert { message } => Some(Err(message.clone())),
                _ => None,
            })
            .await
            .ok_or("the object did not offer a seat")??;
        Ok(json!({ "object": seat }))
    }

    fn reply_to_dialog(&self, p: &Params) -> Answer {
        let mut world = self.world();
        let action = p.text("action")?.unwrap_or("reply");
        if action == "purge" {
            world.dialogs.clear();
            return Ok(Value::Null);
        }
        let (id, object) = (p.uuid("dialog")?, p.uuid("object")?);
        if id.is_none() && object.is_none() {
            return Err("give the dialog, or the object it is from".into());
        }
        // Of several from one object, the last is the one on screen.
        let found = world
            .dialogs
            .iter()
            .rposition(|d| id.is_none_or(|id| d.id == id) && object.is_none_or(|object| d.object == object))
            .ok_or("there is no such dialog")?;
        if action == "ignore" {
            world.dialogs.remove(found);
            return Ok(Value::Null);
        }
        if action != "reply" {
            return Err("action must be reply, ignore or purge".into());
        }
        let dialog = &world.dialogs[found];
        let (index, label) = if dialog.buttons.first().is_some_and(|b| b == "!!llTextBox!!") {
            (0, p.need_text("text")?.to_owned())
        } else {
            let index = match (p.text("button")?, p.integer("index")?) {
                (Some(button), _) => dialog.buttons.iter().position(|b| b == button),
                (None, Some(index)) => usize::try_from(index).ok(),
                (None, None) => return Err("give the button or its index".into()),
            };
            let button = index.and_then(|i| Some((i, dialog.buttons.get(i)?)));
            let (index, label) = button.ok_or_else(|| format!("the buttons are {}", dialog.buttons.join(", ")))?;
            (index as i32, label.clone())
        };
        let reply = NetCommand::ScriptDialogReply {
            sender: Some(dialog.sender),
            object_id: dialog.object,
            channel: dialog.channel,
            index,
            label,
        };
        world.dialogs.remove(found);
        drop(world);
        self.send(reply);
        Ok(Value::Null)
    }

    fn reply_to_question(&self, p: &Params) -> Answer {
        let mut world = self.world();
        let action = p.text("action")?.unwrap_or("reply");
        if action == "purge" {
            world.questions.clear();
            return Ok(Value::Null);
        }
        let (id, object) = (p.uuid("request")?, p.uuid("object")?);
        if id.is_none() && object.is_none() {
            return Err("give the request, or the object it is from".into());
        }
        let found = world
            .questions
            .iter()
            .rposition(|q| id.is_none_or(|id| q.id == id) && object.is_none_or(|object| q.object == object))
            .ok_or("there is no such request")?;
        if action == "ignore" {
            world.questions.remove(found);
            return Ok(Value::Null);
        }
        if action != "reply" {
            return Err("action must be reply, ignore or purge".into());
        }
        let question = &world.questions[found];
        let mut granted = question.permissions & !PERMISSION_DEBIT;
        if p.get("permissions").is_some() {
            let mut chosen = 0;
            for name in p.list("permissions")? {
                if name == "debit" {
                    return Err("debit is never granted: the script could take all the bot's L$".into());
                }
                let known = PERMISSIONS.iter().find(|(_, n)| *n == name);
                chosen |= known.ok_or_else(|| format!("there is no permission {name:?}"))?.0;
            }
            granted &= chosen;
        }
        let answer = NetCommand::ScriptAnswer {
            task_id: question.object,
            item_id: question.item,
            questions: granted,
            region: question.region,
        };
        world.questions.remove(found);
        drop(world);
        self.send(answer);
        Ok(json!({ "granted": permission_names(granted) }))
    }

    async fn reply_to_lure(&self, p: &Params) -> Answer {
        let lure = {
            let mut world = self.world();
            let action = p.text("action")?.unwrap_or("accept");
            if action == "purge" {
                world.lures.clear();
                return Ok(Value::Null);
            }
            let (id, agent) = (p.uuid("lure")?, p.uuid("agent")?);
            if id.is_none() && agent.is_none() {
                return Err("give the lure, or the agent it is from".into());
            }
            let found = world
                .lures
                .iter()
                .rposition(|l| id.is_none_or(|id| l.id == id) && agent.is_none_or(|agent| l.from == agent))
                .ok_or("there is no such teleport offer")?;
            if !["accept", "decline", "ignore"].contains(&action) {
                return Err("action must be accept, decline, ignore or purge".into());
            }
            let lure = world.lures.remove(found).ok_or("there is no such teleport offer")?;
            drop(world);
            match action {
                "accept" => lure,
                "decline" => {
                    self.send(NetCommand::SendImDialog {
                        to: lure.from,
                        dialog: IM_LURE_DECLINED,
                        id: lure.id,
                        message: String::new(),
                        bucket: Vec::new(),
                    });
                    return Ok(Value::Null);
                }
                _ => return Ok(Value::Null),
            }
        };
        let accept = NetCommand::AcceptLure {
            lure_id: lure.id,
            godlike: lure.godlike,
        };
        self.teleport_with(Order::TeleportBy(accept), None).await
    }

    async fn attach(&self, p: &Params) -> Answer {
        let Some(Value::Array(wanted)) = p.get("attachments") else {
            return Err("attachments must be a list".into());
        };
        let replace = p.flag("replace")?.unwrap_or(false);
        let mut requests = Vec::new();
        for one in wanted {
            let (path, on) = match one {
                Value::String(path) => (path.as_str(), "Default"),
                Value::Object(one) => {
                    let text = |key: &str| one.get(key).and_then(Value::as_str);
                    (
                        text("item").ok_or("an attachment without item")?,
                        text("point").unwrap_or("Default"),
                    )
                }
                _ => return Err("each attachment must be a path, or an item and a point".into()),
            };
            let point = point(on).ok_or_else(|| format!("there is no attachment point {on:?}"))?;
            let item = self.item(path).await?;
            if item.asset_type != ASSET_OBJECT {
                return Err(format!("{:?} is not an object: clothing is changed in a viewer", item.name));
            }
            requests.push(AttachRequest {
                item_id: item.id,
                owner_id: self.world().me,
                point,
                add: !replace,
                flags: item.flags,
                group_mask: item.group_mask,
                everyone_mask: item.everyone_mask,
                next_owner_mask: item.next_owner_mask,
                name: item.name,
                desc: item.desc,
            });
        }
        let items: HashSet<Uuid> = requests.iter().map(|r| r.item_id).collect();
        // Worn already: wearing it again would take it off and on.
        let worn = worn_items(&self.world());
        requests.retain(|r| !worn.contains(&r.item_id));
        if !requests.is_empty() {
            self.send(NetCommand::RezAttachments(requests));
        }
        let all = items.clone();
        self.until(WEAR, move |world| all.is_subset(&worn_items(world))).await;
        let worn = worn_items(&self.world());
        self.wear_result(&items, |item| worn.contains(item), "attached")
    }

    async fn detach(&self, p: &Params) -> Answer {
        let wanted = p.list("attachments")?;
        if wanted.is_empty() {
            return Err("attachments is missing".into());
        }
        let mut items = HashSet::new();
        for one in &wanted {
            let worn = self.world_attachments();
            let id: Option<Uuid> = one.trim().parse().ok();
            let mut found: Vec<Uuid> = match (id, point(one)) {
                (Some(id), _) => worn
                    .iter()
                    .filter(|o| o.id == id || o.item == Some(id))
                    .filter_map(|o| o.item)
                    .collect(),
                (None, Some(point)) => worn.iter().filter(|o| o.point == point).filter_map(|o| o.item).collect(),
                (None, None) => {
                    let item = self.item(one).await?.id;
                    worn.iter().filter_map(|o| o.item).filter(|worn| *worn == item).collect()
                }
            };
            if found.is_empty() {
                return Err(format!("nothing worn matches {one:?}"));
            }
            items.extend(found.drain(..));
        }
        self.send(NetCommand::DetachAttachments(items.iter().copied().collect()));
        let all = items.clone();
        self.until(WEAR, move |world| all.is_disjoint(&worn_items(world))).await;
        let worn = worn_items(&self.world());
        self.wear_result(&items, |item| !worn.contains(item), "detached")
    }

    fn wear_result(&self, items: &HashSet<Uuid>, done: impl Fn(&Uuid) -> bool, verb: &str) -> Answer {
        let (done, not): (Vec<&Uuid>, Vec<&Uuid>) = items.iter().partition(|item| done(item));
        match not.as_slice() {
            [] => Ok(json!({ verb: done })),
            not => {
                let not: Vec<String> = not.iter().map(|id| id.to_string()).collect();
                Err(format!("{} of {} {verb}; not {}", done.len(), items.len(), not.join(", ")))
            }
        }
    }

    async fn animation(&self, p: &Params) -> Answer {
        let start = match p.text("action")?.unwrap_or("start") {
            "start" => true,
            "stop" => false,
            _ => return Err("action must be start or stop".into()),
        };
        let wanted = p.need_text("item")?;
        let id = wanted.trim().parse::<Uuid>().ok();
        let anim = match (id, p.text("type")?.unwrap_or("UUID")) {
            (Some(id), "UUID") => id,
            (_, "UUID" | "inventory") => {
                let item = self.item(wanted).await?;
                if item.asset_type != ASSET_ANIMATION {
                    return Err(format!("{:?} is not an animation", item.name));
                }
                item.asset_id
            }
            _ => return Err("type must be UUID or inventory".into()),
        };
        self.send(NetCommand::AgentAnimation { anim, start });
        Ok(json!({ "animation": anim }))
    }

    async fn avatars(&self, p: &Params) -> Answer {
        let range = p.within("range", f32::MAX, 0.0, f32::MAX)?;
        let mut found = Vec::new();
        {
            let world = self.world();
            let here = world.own_position();
            let near = world.objects().filter(|o| o.avatar).map(|o| o.id);
            let mut ids: HashSet<Uuid> = near.chain(world.coarse_avatars().map(|(id, _)| *id)).collect();
            ids.remove(&world.me);
            for id in ids {
                if let Some((position, exact)) = world.locate(id) {
                    let name = world.object(id).and_then(|o| o.name.clone());
                    found.push((position.distance(here), id, name, position, exact));
                }
            }
        }
        found.retain(|(distance, ..)| *distance <= range);
        found.sort_by(|a, b| a.0.total_cmp(&b.0));
        let unknown: Vec<Uuid> = found.iter().filter(|f| f.2.is_none()).map(|f| f.1).collect();
        let names = self.names(&unknown).await;
        let list = found.into_iter().map(|(distance, id, name, position, exact)| {
            json!({
                "id": id,
                "name": name.or_else(|| names.get(&id).cloned()),
                "position": vector(position),
                "distance": distance.round(),
                "exact": exact,
            })
        });
        Ok(fields(&p.list("data")?, list.collect()))
    }

    async fn objects(&self, p: &Params) -> Answer {
        let range = p.within("range", 10.0, 0.0, 256.0)?;
        let most = p.within("limit", 20.0, 1.0, 60.0)? as usize;
        let mut near = self.objects_near(range, false);
        near.truncate(most);
        let objects: Vec<Object> = near.iter().map(|(_, o)| o.clone()).collect();
        self.name_objects(&objects).await;
        let world = self.world();
        let list = near.iter().filter_map(|(distance, o)| {
            let o = world.object(o.id)?;
            Some(json!({
                "id": o.id,
                "name": o.name,
                "owner": o.owner,
                "position": vector(world.placed(o)?.0),
                "distance": (distance * 10.0).round() / 10.0,
            }))
        });
        Ok(fields(&p.list("data")?, list.collect()))
    }

    async fn invite(&self, p: &Params) -> Answer {
        let group = self.group(p)?;
        if group.powers & powers::MEMBER_INVITE == 0 {
            return Err(format!("the bot may not invite people to {}", group.name));
        }
        let agent = self.agent(p).await?;
        let role = match p.text("role")? {
            None => Uuid::nil(),
            Some(role) => match role.trim().parse() {
                Ok(id) => id,
                Err(_) => self.role(group.id, role).await?,
            },
        };
        let start = || {
            self.send(NetCommand::InviteToGroup {
                group: group.id,
                invites: vec![(agent, role)],
            })
        };
        // The grid only answers when something is wrong, and not always then.
        let complaint = self.wait_for(COMPLAINT, start, |event| match event {
            NetEvent::Alert { message } => Some(message.clone()),
            _ => None,
        });
        match complaint.await {
            Some(message) => Err(message),
            None => Ok(json!({ "agent": agent, "group": group.id })),
        }
    }

    async fn role(&self, group: Uuid, name: &str) -> Result<Uuid, String> {
        let request = Uuid::new_v4();
        let wanted = name.to_owned();
        let ask = || self.send(NetCommand::GroupRoleDataRequest { group, request });
        let found = self.wait_for(SIT, ask, move |event| match event {
            NetEvent::GroupRoles(page) if page.request == request => page
                .roles
                .iter()
                .find(|role| role.name.eq_ignore_ascii_case(&wanted))
                .map(|role| role.id),
            _ => None,
        });
        found
            .await
            .ok_or_else(|| format!("the group has no role {name}, or does not show it"))
    }

    async fn balance(&self) -> Result<i32, String> {
        self.wait_for(
            SIT,
            || self.send(NetCommand::RequestBalance),
            |event| match event {
                NetEvent::Balance(balance) => Some(*balance),
                _ => None,
            },
        )
        .await
        .ok_or_else(|| "the grid did not tell the balance".into())
    }

    async fn pay(&self, p: &Params) -> Answer {
        let amount = p.integer("amount")?.filter(|amount| *amount > 0);
        let amount = amount.ok_or("amount must be a whole number of L$, 1 or more")?;
        let message = p.text("description")?.unwrap_or_default().to_owned();
        // Who the confirmation names; for an object that is its owner.
        let (payment, dest) = match p.need_text("entity")? {
            "avatar" => {
                let to = self.agent(p).await?;
                let pay = NetCommand::PayResident {
                    to,
                    group: false,
                    amount,
                    message,
                };
                (pay, Some(to))
            }
            "group" => {
                // Not only groups the bot is in.
                let to = match p.uuid("group") {
                    Ok(Some(id)) => id,
                    _ => self.group(p)?.id,
                };
                let pay = NetCommand::PayResident {
                    to,
                    group: true,
                    amount,
                    message,
                };
                (pay, Some(to))
            }
            "object" => {
                let target = p.need_uuid("target")?;
                let world = self.world();
                let handle = world.region.filter(|_| world.object(target).is_some());
                let pay = NetCommand::PayObject {
                    handle: handle.ok_or("the bot sees no object with this UUID")?,
                    object: target,
                    amount,
                    description: message,
                };
                (pay, None)
            }
            _ => return Err("entity must be avatar, group or object".into()),
        };

        let mut seen = self.payments.lock().await;
        let balance = self.balance().await?;
        if balance < amount {
            return Err(format!("the bot has only L${balance}"));
        }
        let me = self.world().me;
        let before = seen.clone();
        let confirmed = self
            .wait_for(
                PAYMENT,
                || self.send(payment),
                move |event| match event {
                    NetEvent::MoneyTransaction {
                        id,
                        success,
                        source,
                        dest: paid,
                        amount: moved,
                        description,
                        ..
                    } if *source == me && *moved == amount && dest.is_none_or(|dest| dest == *paid) && !before.contains(id) => {
                        Some((*id, *success, description.clone()))
                    }
                    _ => None,
                },
            )
            .await;
        let Some((id, success, description)) = confirmed else {
            return Err("the payment was sent but not confirmed: check before paying again".into());
        };
        if seen.len() == MOST_PAYMENTS {
            seen.pop_front();
        }
        seen.push_back(id);
        if !success {
            return Err(format!("the grid refused the payment: {description}"));
        }
        self.show(format!("-- paid L${amount}: {description}"));
        Ok(json!({ "transaction": id, "amount": amount }))
    }
}

fn worn_items(world: &World) -> HashSet<Uuid> {
    world.attachments().iter().filter_map(|o| o.item).collect()
}

fn self_data(world: &World) -> Value {
    json!({
        "id": world.me,
        "name": world.name,
        "region": world.region_info().map(|region| &region.name),
        "position": vector(world.own_position()),
        "velocity": vector(world.own_velocity()),
        "sitting": world.own().is_some_and(|own| own.parent != 0),
        "seat": world.seat().map(|seat| seat.id),
        "flying": world.flying,
        "balance": world.balance,
        "groups": world.groups.iter().map(|g| json!({ "id": g.id, "name": g.name })).collect::<Value>(),
    })
}

fn region_data(world: &World) -> Answer {
    let region = world.region_info().ok_or("the bot is nowhere yet")?;
    let restart = world.restart_at.map(|at| at.saturating_duration_since(Instant::now()).as_secs());
    Ok(json!({
        "name": region.name,
        "id": region.region_id,
        "grid_position": grid_square(region.handle),
        "rating": rating(region.sim_access),
        "product": region.product_name,
        "owner": region.owner,
        "avatars": world.coarse_avatars().count(),
        "frame_rate": world.frame_rate,
        "restart_in": restart,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn attachment_points() {
        for name in ["LeftHand", "left hand", "Left_Hand", "5"] {
            assert_eq!(point(name), Some(5), "{name}");
        }
        assert_eq!((point("Skull"), point("elbow"), point("200")), (Some(2), None, None));
        assert_eq!((POINTS[38], POINTS[40], POINTS[55]), ("HUDBottomRight", "Root", "HindRightFoot"));
    }

    #[test]
    fn commands_are_sorted_and_unique() {
        assert!(COMMANDS.is_sorted_by(|a, b| a < b));
    }
}
