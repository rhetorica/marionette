//! What the grid has told us about ourselves and our surroundings, for the
//! commands that ask.

use aurora_net::region_restart::Notice;
use aurora_net::{GroupMembership, InstantMessage, NetEvent, RegionInfo};
use glam::{Quat, Vec3};
use std::collections::{HashMap, HashSet, VecDeque};
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};
use uuid::Uuid;

/// Requests nobody answers: the oldest go first.
const MOST_PENDING: usize = 50;
const MOST_NAMES: usize = 5000;
/// Coarse heights come in steps of 4 m; this one means "1020 m or more".
const COARSE_TOP: f32 = 1020.0;

/// Instant message dialogs of a teleport offer (`EInstantMessage`).
const IM_LURE: u8 = 22;
const IM_GODLIKE_LURE: u8 = 25;

#[derive(Debug, Clone)]
pub struct Object {
    pub id: Uuid,
    pub local_id: u32,
    pub parent: u32,
    pub avatar: bool,
    /// Attachment point, for what an avatar wears.
    pub point: u8,
    /// The inventory item it is worn from.
    pub item: Option<Uuid>,
    /// Relative to the parent, if there is one.
    pub position: Vec3,
    pub rotation: Quat,
    pub velocity: Vec3,
    pub name: Option<String>,
    pub owner: Uuid,
}

#[derive(Debug, Clone)]
pub struct Dialog {
    pub id: Uuid,
    pub sender: SocketAddr,
    pub object: Uuid,
    pub object_name: String,
    pub owner: Uuid,
    pub message: String,
    pub channel: i32,
    pub buttons: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct Question {
    pub id: Uuid,
    pub object: Uuid,
    pub item: Uuid,
    pub object_name: String,
    pub owner_name: String,
    pub permissions: i32,
    pub region: u64,
}

#[derive(Debug, Clone)]
pub struct Lure {
    pub id: Uuid,
    pub from: Uuid,
    pub from_name: String,
    pub message: String,
    pub godlike: bool,
}

#[derive(Default)]
pub struct World {
    pub online: bool,
    pub me: Uuid,
    pub name: String,
    pub inventory_root: Uuid,
    /// The region we are in, once arrived.
    pub region: Option<u64>,
    pub regions: HashMap<u64, Arc<RegionInfo>>,
    pub restart_at: Option<Instant>,
    pub frame_rate: Option<f32>,
    pub balance: Option<i32>,
    pub flying: bool,
    pub groups: Vec<GroupMembership>,
    /// Group chats that are open, so that we can talk in them.
    pub sessions: HashSet<Uuid>,
    pub names: HashMap<Uuid, String>,
    pub dialogs: VecDeque<Dialog>,
    pub questions: VecDeque<Question>,
    pub lures: VecDeque<Lure>,
    objects: HashMap<u64, HashMap<u32, Object>>,
    coarse: HashMap<u64, Vec<(Uuid, Vec3)>>,
    /// Where the last arrival put us, until the region shows our avatar.
    arrived_at: Vec3,
}

fn remember<T>(list: &mut VecDeque<T>, value: T) {
    if list.len() == MOST_PENDING {
        list.pop_front();
    }
    list.push_back(value);
}

impl World {
    pub fn update(&mut self, event: &NetEvent) {
        match event {
            NetEvent::LoggedIn(login) => {
                *self = World {
                    online: true,
                    me: login.agent_id,
                    name: format!("{} {}", login.first_name, login.last_name),
                    inventory_root: login.inventory_root,
                    flying: self.flying,
                    names: std::mem::take(&mut self.names),
                    ..Default::default()
                };
            }
            NetEvent::Disconnected { .. } | NetEvent::LoggedOut => self.online = false,
            NetEvent::RegionHandshake(region) => {
                self.regions.insert(region.handle, region.clone());
            }
            NetEvent::RegionRemoved { handle } => {
                self.regions.remove(handle);
                self.objects.remove(handle);
                self.coarse.remove(handle);
            }
            NetEvent::AgentMovementComplete { handle, position, .. } => {
                if self.region != Some(*handle) {
                    self.restart_at = None;
                }
                self.region = Some(*handle);
                self.arrived_at = *position;
                // The object is the last place's until its next update.
                let me = self.me;
                if let Some(own) = self.objects.get_mut(handle).and_then(|o| o.values_mut().find(|o| o.id == me)) {
                    (own.position, own.velocity, own.parent) = (*position, Vec3::ZERO, 0);
                }
            }
            NetEvent::ObjectUpdates { handle, objects } => {
                let region = self.objects.entry(*handle).or_default();
                for update in objects {
                    let known = region.remove(&update.local_id).filter(|o| o.id == update.full_id);
                    let avatar = update.is_avatar();
                    let name = match avatar {
                        true => match (update.name_value("FirstName"), update.name_value("LastName")) {
                            (Some(first), Some(last)) => Some(format!("{first} {last}")),
                            _ => None,
                        },
                        false => None,
                    };
                    let item = update.name_value("AttachItemID").and_then(|id| id.parse().ok());
                    let owner = if update.owner_id.is_nil() {
                        known.as_ref().map(|o| o.owner)
                    } else {
                        Some(update.owner_id)
                    };
                    region.insert(
                        update.local_id,
                        Object {
                            id: update.full_id,
                            local_id: update.local_id,
                            parent: update.parent_id,
                            avatar,
                            point: if item.is_some() { update.attachment_point() } else { 0 },
                            item,
                            position: update.position,
                            rotation: update.rotation,
                            velocity: update.velocity,
                            name: name.or_else(|| known.and_then(|o| o.name)),
                            owner: owner.unwrap_or_default(),
                        },
                    );
                }
            }
            NetEvent::TerseUpdates { handle, updates } => {
                let Some(region) = self.objects.get_mut(handle) else {
                    return;
                };
                for update in updates {
                    if let Some(object) = region.get_mut(&update.local_id) {
                        object.position = update.position;
                        object.rotation = update.rotation;
                        object.velocity = update.velocity;
                    }
                }
            }
            NetEvent::ObjectsKilled { handle, local_ids } => {
                if let Some(region) = self.objects.get_mut(handle) {
                    region.retain(|id, o| !local_ids.contains(id) && (o.parent == 0 || !local_ids.contains(&o.parent)));
                }
            }
            NetEvent::ObjectProperties(list) => {
                for properties in list {
                    for object in self.objects.values_mut().flat_map(HashMap::values_mut) {
                        if object.id == properties.object_id {
                            object.name = Some(properties.name.clone());
                            object.owner = properties.owner_id;
                        }
                    }
                }
            }
            NetEvent::CoarseLocations { handle, positions } => {
                self.coarse.insert(*handle, positions.clone());
            }
            NetEvent::Names(names) => {
                for (id, first, last) in names {
                    self.learn_name(*id, format!("{first} {last}"));
                }
            }
            NetEvent::Groups(groups) => self.groups = groups.clone(),
            NetEvent::GroupDropped(group) => self.groups.retain(|g| g.id != *group),
            NetEvent::SessionInvite(invite) => {
                self.sessions.insert(invite.session);
            }
            NetEvent::SessionStarted {
                session, success: true, ..
            } => {
                self.sessions.insert(*session);
            }
            NetEvent::SessionClosed { session, .. } => {
                self.sessions.remove(session);
            }
            NetEvent::Balance(balance) => self.balance = Some(*balance),
            NetEvent::SimFrameRate(rate) => self.frame_rate = Some(*rate),
            NetEvent::RegionRestart(Notice { seconds, .. }) => {
                self.restart_at = Some(Instant::now() + Duration::from_secs((*seconds).max(0) as u64));
            }
            NetEvent::RegionRestartCancelled => self.restart_at = None,
            NetEvent::ScriptDialog {
                sender,
                object_id,
                object_name,
                owner_id,
                message,
                channel,
                buttons,
                ..
            } => remember(
                &mut self.dialogs,
                Dialog {
                    id: Uuid::new_v4(),
                    sender: *sender,
                    object: *object_id,
                    object_name: object_name.clone(),
                    owner: *owner_id,
                    message: message.clone(),
                    channel: *channel,
                    buttons: buttons.clone(),
                },
            ),
            NetEvent::ScriptQuestion {
                task_id,
                item_id,
                object_name,
                owner_name,
                questions,
                region,
                ..
            } => remember(
                &mut self.questions,
                Question {
                    id: Uuid::new_v4(),
                    object: *task_id,
                    item: *item_id,
                    object_name: object_name.clone(),
                    owner_name: owner_name.clone(),
                    permissions: *questions,
                    region: *region,
                },
            ),
            NetEvent::InstantMessage(im) => {
                if let Some(lure) = lure(im) {
                    remember(&mut self.lures, lure);
                }
            }
            _ => {}
        }
    }

    fn learn_name(&mut self, id: Uuid, name: String) {
        if self.names.len() >= MOST_NAMES {
            self.names.clear();
        }
        self.names.insert(id, name);
    }

    pub fn region_info(&self) -> Option<&Arc<RegionInfo>> {
        self.regions.get(&self.region?)
    }

    /// Everything the simulator shows us in our region.
    pub fn objects(&self) -> impl Iterator<Item = &Object> {
        self.region
            .and_then(|handle| self.objects.get(&handle))
            .into_iter()
            .flat_map(HashMap::values)
    }

    fn by_local_id(&self, local_id: u32) -> Option<&Object> {
        self.objects.get(&self.region?)?.get(&local_id)
    }

    pub fn object(&self, id: Uuid) -> Option<&Object> {
        self.objects().find(|o| o.id == id)
    }

    /// Position and rotation in the region, through whatever it is part of,
    /// worn by or sitting on.
    pub fn placed(&self, object: &Object) -> Option<(Vec3, Quat)> {
        let (mut position, mut rotation, mut parent) = (object.position, object.rotation, object.parent);
        for _ in 0..4 {
            if parent == 0 {
                return Some((position, rotation));
            }
            let above = self.by_local_id(parent)?;
            position = above.position + above.rotation * position;
            rotation = above.rotation * rotation;
            parent = above.parent;
        }
        None
    }

    pub fn own(&self) -> Option<&Object> {
        self.object(self.me)
    }

    pub fn own_position(&self) -> Vec3 {
        self.own()
            .and_then(|own| self.placed(own))
            .map_or(self.arrived_at, |(position, _)| position)
    }

    pub fn own_velocity(&self) -> Vec3 {
        self.own().map_or(Vec3::ZERO, |own| own.velocity)
    }

    /// What we sit on: the object, or None on the ground or standing.
    pub fn seat(&self) -> Option<&Object> {
        self.by_local_id(self.own().filter(|own| own.parent != 0)?.parent)
    }

    /// Where an object or avatar is, and whether that is exact: far avatars
    /// are only known to the metre, and to 4 m in height.
    pub fn locate(&self, id: Uuid) -> Option<(Vec3, bool)> {
        if let Some((position, _)) = self.object(id).and_then(|o| self.placed(o)) {
            return Some((position, true));
        }
        let (_, mut position) = *self.coarse_avatars().find(|(avatar, _)| *avatar == id)?;
        if position.z <= 0.0 || position.z >= COARSE_TOP {
            position.z = self.own_position().z;
        }
        Some((position, false))
    }

    pub fn coarse_avatars(&self) -> impl Iterator<Item = &(Uuid, Vec3)> {
        self.region.and_then(|handle| self.coarse.get(&handle)).into_iter().flatten()
    }

    /// What we wear, without the parts of each object.
    pub fn attachments(&self) -> Vec<Object> {
        let Some(own) = self.own() else {
            return Vec::new();
        };
        self.objects()
            .filter(|o| o.parent == own.local_id && o.item.is_some())
            .cloned()
            .collect()
    }
}

fn lure(im: &InstantMessage) -> Option<Lure> {
    if ![IM_LURE, IM_GODLIKE_LURE].contains(&im.dialog) || im.offline {
        return None;
    }
    Some(Lure {
        id: im.session_id,
        from: im.from_agent_id,
        from_name: im.from_name.clone(),
        message: im.message.clone(),
        godlike: im.dialog == IM_GODLIKE_LURE,
    })
}

#[cfg(test)]
pub mod tests {
    use super::*;

    pub fn object(id: u128, local_id: u32, parent: u32, position: Vec3) -> Object {
        Object {
            id: Uuid::from_u128(id),
            local_id,
            parent,
            avatar: false,
            point: 0,
            item: None,
            position,
            rotation: Quat::IDENTITY,
            velocity: Vec3::ZERO,
            name: None,
            owner: Uuid::nil(),
        }
    }

    pub fn world(objects: Vec<Object>) -> World {
        World {
            online: true,
            me: Uuid::from_u128(1),
            region: Some(7),
            objects: HashMap::from([(7, objects.into_iter().map(|o| (o.local_id, o)).collect())]),
            ..Default::default()
        }
    }

    #[test]
    fn a_sitting_avatar_is_where_its_seat_is() {
        let mut seat = object(5, 50, 0, Vec3::new(100.0, 100.0, 20.0));
        seat.rotation = Quat::from_rotation_z(std::f32::consts::FRAC_PI_2);
        let world = world(vec![seat, object(1, 10, 50, Vec3::X)]);
        let (position, exact) = world.locate(Uuid::from_u128(1)).unwrap();
        assert!(exact && position.distance(Vec3::new(100.0, 101.0, 20.0)) < 0.001, "{position}");
        assert_eq!(world.seat().map(|o| o.id), Some(Uuid::from_u128(5)));
    }

    #[test]
    fn far_avatars_are_known_roughly() {
        let mut world = world(vec![object(1, 10, 0, Vec3::new(1.0, 2.0, 33.0))]);
        world
            .coarse
            .insert(7, vec![(Uuid::from_u128(9), Vec3::new(200.0, 10.0, COARSE_TOP))]);
        assert_eq!(world.locate(Uuid::from_u128(9)), Some((Vec3::new(200.0, 10.0, 33.0), false)));
        assert_eq!(world.locate(Uuid::from_u128(8)), None);
    }
}
