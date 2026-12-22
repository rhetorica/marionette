//! The bot's inventory by path, such as "/Objects/Helmet". Nothing is kept:
//! each folder on the way is asked for when needed.

use super::Api;
use aurora_net::inventory::{FolderContents, InvItem};
use aurora_net::{NetCommand, NetEvent};
use serde_json::{Value, json};
use std::time::Duration;
use uuid::Uuid;

const ANSWER: Duration = Duration::from_secs(20);

const TYPE_LINK: i32 = 24;
const TYPE_FOLDER_LINK: i32 = 25;

/// The parts of a path, without the root, which may be named or not.
fn parts(path: &str) -> Vec<&str> {
    let mut parts: Vec<&str> = path.split('/').map(str::trim).filter(|part| !part.is_empty()).collect();
    if parts.first().is_some_and(|first| first.eq_ignore_ascii_case("My Inventory")) {
        parts.remove(0);
    }
    parts
}

fn kind(asset_type: i32) -> &'static str {
    match asset_type {
        0 => "texture",
        1 => "sound",
        2 => "callingcard",
        3 => "landmark",
        5 => "clothing",
        6 => "object",
        7 => "notecard",
        10 => "script",
        13 => "bodypart",
        20 => "animation",
        21 => "gesture",
        TYPE_LINK => "link",
        TYPE_FOLDER_LINK => "folderlink",
        49 => "mesh",
        56 => "settings",
        57 => "material",
        _ => "other",
    }
}

impl Api {
    async fn folder(&self, folder: Uuid) -> Result<FolderContents, String> {
        let owner = self.world().me;
        self.wait_for(
            ANSWER,
            || {
                self.send(NetCommand::FetchInventory {
                    folders: vec![folder],
                    owner,
                    library: false,
                })
            },
            move |event| match event {
                NetEvent::InventoryContents(list) => list.iter().find(|c| c.folder_id == folder).cloned().map(Ok),
                NetEvent::InventoryFetchFailed { folders, .. } if folders.contains(&folder) => {
                    Some(Err("the grid would not list that folder".to_owned()))
                }
                _ => None,
            },
        )
        .await
        .unwrap_or_else(|| Err("the inventory did not answer".into()))
    }

    /// The folder these parts lead to.
    async fn walk(&self, parts: &[&str]) -> Result<FolderContents, String> {
        let root = self.world().inventory_root;
        if root.is_nil() {
            return Err("the login did not say where the inventory is".into());
        }
        let mut here = self.folder(root).await?;
        for part in parts {
            let next = here.folders.iter().find(|f| f.name.trim() == *part);
            let next = next.ok_or_else(|| format!("there is no inventory folder {part:?}"))?.id;
            here = self.folder(next).await?;
        }
        Ok(here)
    }

    pub(super) async fn list_folder(&self, path: &str) -> Result<Value, String> {
        let contents = match path.trim().parse() {
            Ok(id) => self.folder(id).await?,
            Err(_) => self.walk(&parts(path)).await?,
        };
        let folders = contents
            .folders
            .iter()
            .map(|f| json!({ "name": f.name, "id": f.id, "type": "folder" }));
        let items = contents
            .items
            .iter()
            .map(|i| json!({ "name": i.name, "id": i.id, "type": kind(i.asset_type) }));
        Ok(folders.chain(items).collect())
    }

    /// An item by path or UUID; a link leads to what it links to.
    pub(super) async fn item(&self, wanted: &str) -> Result<InvItem, String> {
        let item = match wanted.trim().parse() {
            Ok(id) => self.item_by_id(id).await?,
            Err(_) => {
                let parts = parts(wanted);
                let (name, folders) = parts.split_last().ok_or("an inventory path is missing")?;
                let contents = self.walk(folders).await?;
                let item = contents.items.into_iter().find(|i| i.name.trim() == *name);
                item.ok_or_else(|| format!("there is no inventory item {wanted:?}"))?
            }
        };
        // A link has its target where others have their asset.
        match item.asset_type {
            TYPE_LINK => self.item_by_id(item.asset_id).await,
            _ => Ok(item),
        }
    }

    async fn item_by_id(&self, id: Uuid) -> Result<InvItem, String> {
        let owner = self.world().me;
        self.wait_for(
            ANSWER,
            || self.send(NetCommand::FetchItems { items: vec![id], owner }),
            move |event| match event {
                NetEvent::InventoryItems(items) => items.iter().find(|i| i.id == id).cloned().map(Some),
                NetEvent::InventoryItemsMissing { items, .. } if items.contains(&id) => Some(None),
                _ => None,
            },
        )
        .await
        .flatten()
        .ok_or_else(|| format!("there is no inventory item {id}"))
    }
}

#[cfg(test)]
mod tests {
    use super::parts;

    #[test]
    fn the_root_may_be_named() {
        for path in ["/My Inventory/Objects/Red Hat", "Objects/Red Hat", "/Objects//Red Hat/"] {
            assert_eq!(parts(path), ["Objects", "Red Hat"]);
        }
        assert!(parts("/").is_empty());
    }
}
