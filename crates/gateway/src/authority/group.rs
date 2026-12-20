//! Frozen identity for one member of an admitted group round.
use anyhow::{Result, ensure};
use mercury_library::{Group, Library, RegisteredBot};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct GroupMember {
    pub(crate) round: String,
    pub(crate) name: String,
    pub(crate) display: String,
    pub(crate) title: String,
    pub(crate) first: bool,
    // Old receipts retain their original label. Looking up a registration by the
    // current profile name could attribute an earlier turn to its replacement.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) registration_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    group_id: Option<String>,
}

impl GroupMember {
    /// Take one consistent roster snapshot for the entire batch, in speaking order.
    pub(crate) fn capture(
        group: &Group,
        bots: &[RegisteredBot],
        round: &str,
        title: &str,
    ) -> Option<Vec<Self>> {
        group
            .members
            .iter()
            .enumerate()
            .map(|(index, name)| {
                let bot = bots.iter().find(|bot| &bot.bot.name == name)?;
                Some(Self {
                    round: round.into(),
                    name: name.clone(),
                    display: bot.bot.display_name.clone(),
                    title: title.into(),
                    first: index == 0,
                    registration_id: Some(bot.id.clone()),
                    group_id: Some(group.id.clone()),
                })
            })
            .collect()
    }

    /// Membership and account existence are live permissions. The recorded
    /// display name remains historical, including across a harmless rename.
    pub(crate) fn check_owner(&self, library: &Library, owner: Option<&str>) -> Result<()> {
        let Some(id) = self.group_id.as_deref() else {
            anyhow::bail!("This saved round has no registration history. Start a new round");
        };
        ensure!(
            owner.and_then(|key| key.strip_prefix("group:")) == Some(id),
            "The group no longer owns this chat"
        );
        ensure!(
            library
                .groups()?
                .iter()
                .any(|group| group.id == id && group.members.contains(&self.name)),
            "The bot is no longer a member of this group"
        );
        let live = library.bot_registration(&self.name)?;
        ensure!(
            self.registration_id.as_ref() == Some(&live),
            "The original bot registration is no longer active"
        );
        Ok(())
    }

    /// Only expose the public roster fields. Profile names stay with the worker.
    pub(crate) fn attribute(&self, value: &mut Value) {
        value["group_round_id"] = json!(self.round);
        value["group_member"] = json!({
            "id":self.registration_id,
            "display_name":self.display,
            "first":self.first,
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_legacy_display_label_does_not_authorize_a_new_registration() {
        let root = tempfile::tempdir().unwrap();
        let library = Library::open(root.path()).unwrap();
        let bot = library.create_bot("Ada", "", "", "").unwrap();
        let legacy: GroupMember = serde_json::from_value(json!({
            "round":"previous","name":bot.name,"display":"Former reviewer","title":"Team","first":true
        })).unwrap();
        let mut row = json!({});
        legacy.attribute(&mut row);
        assert_eq!(row["group_member"]["id"], Value::Null);
        assert_eq!(row["group_member"]["display_name"], "Former reviewer");
        assert!(legacy.check_owner(&library, Some("group:team")).is_err());
        let saved = serde_json::to_value(&legacy).unwrap();
        assert!(saved.get("registration_id").is_none());
        assert!(saved.get("group_id").is_none());
    }

    #[test]
    fn removing_one_registration_revokes_only_that_member_without_rewriting_the_round() {
        let root = tempfile::tempdir().unwrap();
        let library = Library::open(root.path()).unwrap();
        let create = |display| {
            let bot = library.create_bot(display, "", "", "").unwrap();
            library.bot_registration(&bot.name).unwrap()
        };
        let ids = [create("First"), create("Second"), create("Third")];
        let group = library.create_registered_group("Room", &ids).unwrap();
        let owner = format!("group:{}", group.id);
        let bots = library.registered_bots().unwrap();
        let members = GroupMember::capture(&group, &bots, "round", "Room").unwrap();
        assert!(GroupMember::capture(&group, &bots[1..], "round", "Room").is_none());
        library
            .update_registered_group(&group.id, "Renamed", &ids[1..])
            .unwrap();
        assert!(members[0].check_owner(&library, Some(&owner)).is_err());
        assert!(members[1].check_owner(&library, Some(&owner)).is_ok());
        assert!(members[2].check_owner(&library, Some(&owner)).is_ok());
        assert!(members[1].check_owner(&library, None).is_err());
        assert!(members[0].first);
        assert!(!members[1].first);
        assert_eq!(members[0].title, "Room");
        let mut old = serde_json::to_value(&members[1]).unwrap();
        old.as_object_mut().unwrap().remove("registration_id");
        let unknown = serde_json::from_value::<GroupMember>(old).unwrap();
        assert!(unknown.check_owner(&library, Some(&owner)).is_err());
    }
}
