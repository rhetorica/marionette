//! Avatars, groups and objects by name or UUID.

use super::{Api, Params};
use crate::world::Object;
use aurora_net::land::{FoundAvatar, LandCommand, LandEvent};
use aurora_net::{GroupMembership, NetCommand, NetEvent};
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use uuid::Uuid;

const LOOKUP: Duration = Duration::from_secs(10);
/// Each object's name takes a request of its own.
const MOST_NAMED: usize = 60;

/// "First Last", "first.last" and "first" for "First Resident" are the same.
fn username(name: &str) -> String {
    let name = name.trim().to_lowercase().replace(' ', ".");
    name.strip_suffix(".resident").map(str::to_owned).unwrap_or(name)
}

impl Api {
    pub(super) async fn names(&self, ids: &[Uuid]) -> HashMap<Uuid, String> {
        let mut names = HashMap::new();
        let mut unknown = HashSet::new();
        {
            let world = self.world();
            for id in ids.iter().filter(|id| !id.is_nil()) {
                match world.names.get(id) {
                    Some(name) => _ = names.insert(*id, name.clone()),
                    None => _ = unknown.insert(*id),
                }
            }
        }
        if unknown.is_empty() {
            return names;
        }
        // Some may never be answered: keep what came.
        let found = Arc::new(Mutex::new(HashMap::new()));
        let (collected, mut missing) = (found.clone(), unknown.clone());
        let ask = NetCommand::RequestNames(unknown.into_iter().collect());
        self.wait_for(
            LOOKUP,
            || self.send(ask),
            move |event| {
                if let NetEvent::Names(list) = event {
                    for (id, first, last) in list {
                        if missing.remove(id) {
                            super::lock(&collected).insert(*id, format!("{first} {last}"));
                        }
                    }
                }
                missing.is_empty().then_some(())
            },
        )
        .await;
        names.extend(super::lock(&found).drain());
        names
    }

    pub(super) async fn avatar_named(&self, name: &str) -> Result<Uuid, String> {
        let wanted = username(name);
        if wanted.is_empty() {
            return Err("an avatar's name is missing".into());
        }
        let known = self.world().names.iter().find(|(_, n)| username(n) == wanted).map(|(id, _)| *id);
        if let Some(id) = known {
            return Ok(id);
        }
        // As it is typed in the viewer's search: "first last".
        let query = wanted.replace('.', " ");
        let asked = query.clone();
        let found = self
            .wait_for(
                LOOKUP,
                || self.send(NetCommand::Land(LandCommand::AvatarSearch { query })),
                move |event| match event {
                    NetEvent::Land(LandEvent::AvatarSearch { query, results }) if *query == asked => Some(results.clone()),
                    _ => None,
                },
            )
            .await
            .flatten()
            .ok_or("the avatar search did not answer")?;
        let exact = |avatar: &&FoundAvatar| username(&avatar.username) == wanted;
        found
            .iter()
            .find(exact)
            .map(|avatar| avatar.id)
            .ok_or_else(|| format!("there is no avatar named {name}"))
    }

    /// `agent`: a UUID or a name.
    pub(super) async fn agent(&self, params: &Params) -> Result<Uuid, String> {
        let agent = params.need_text("agent")?;
        match agent.trim().parse() {
            Ok(id) => Ok(id),
            Err(_) => self.avatar_named(agent).await,
        }
    }

    /// `group`: the UUID or name of a group the bot is in.
    pub(super) fn group(&self, params: &Params) -> Result<GroupMembership, String> {
        let wanted = params.need_text("group")?.trim();
        let id: Option<Uuid> = wanted.parse().ok();
        let world = self.world();
        let mut groups = world.groups.iter();
        groups
            .find(|g| id.map_or_else(|| g.name.eq_ignore_ascii_case(wanted), |id| g.id == id))
            .cloned()
            .ok_or_else(|| format!("the bot is not in a group {wanted}"))
    }

    /// Asks for the names of these objects, where they are not known yet.
    pub(super) async fn name_objects(&self, objects: &[Object]) {
        let missing: HashSet<Uuid> = objects.iter().filter(|o| o.name.is_none()).take(MOST_NAMED).map(|o| o.id).collect();
        let Some(handle) = self.world().region.filter(|_| !missing.is_empty()) else {
            return;
        };
        let mut waiting = missing.clone();
        self.wait_for(
            LOOKUP,
            || {
                for object in missing {
                    self.send(NetCommand::RequestObjectProperties { handle, object });
                }
            },
            move |event| {
                if let NetEvent::ObjectProperties(list) = event {
                    for properties in list {
                        waiting.remove(&properties.object_id);
                    }
                }
                waiting.is_empty().then_some(())
            },
        )
        .await;
    }

    /// The objects within `range`, nearest first, with their distance.
    /// Attachments and avatars only if `all`.
    pub(super) fn objects_near(&self, range: f32, all: bool) -> Vec<(f32, Object)> {
        let world = self.world();
        let here = world.own_position();
        let mut near: Vec<_> = world
            .objects()
            .filter(|o| all || o.parent == 0 && !o.avatar)
            .filter_map(|o| Some((world.placed(o)?.0.distance(here), o.clone())))
            .filter(|(distance, _)| *distance <= range)
            .collect();
        near.sort_by(|a, b| a.0.total_cmp(&b.0));
        near
    }

    /// `item`: the UUID of an object, or the name of the nearest one that is
    /// called so within `range`.
    pub(super) async fn object(&self, params: &Params) -> Result<Object, String> {
        let wanted = params.need_text("item")?.trim();
        if let Ok(id) = wanted.parse::<Uuid>() {
            return self
                .world()
                .object(id)
                .cloned()
                .ok_or_else(|| "the bot sees no object with this UUID".to_owned());
        }
        let range = params.within("range", 10.0, 0.0, 256.0)?;
        let near: Vec<Object> = self.objects_near(range, false).into_iter().map(|(_, o)| o).collect();
        self.name_objects(&near).await;
        let world = self.world();
        near.iter()
            .filter_map(|o| world.object(o.id))
            .find(|o| o.name.as_deref() == Some(wanted))
            .cloned()
            .ok_or_else(|| format!("the bot sees no object named {wanted:?} within {range} m"))
    }
}

#[cfg(test)]
mod tests {
    use super::username;

    #[test]
    fn names_are_written_in_several_ways() {
        assert_eq!(username("Example Resident"), username("example"));
        assert_eq!(username("Some Body "), username("some.body"));
        assert_ne!(username("some body"), username("somebody"));
    }
}
