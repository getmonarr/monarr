//! Keep the old bulk import separate from reviewing and choosing friends.
//! A selection is resolved against a fresh Plex response, never against account
//! details provided by the browser.
use monarr_arr::ops::seerr::auth::PlexUserLinkInput;
use monarr_core::{MonarrError, Result};
use serde_json::Value;
use std::collections::HashMap;

pub(super) enum Import {
    Review,
    Selected(HashMap<String, String>),
    All,
}

impl Import {
    pub(super) fn parse(req: &Value) -> Result<Self> {
        match req.get("__action").and_then(Value::as_str) {
            Some("preview_plex_friends") => Ok(Self::Review),
            Some("import_selected_plex_friends") => {
                let invalid =
                    || MonarrError::Parse("Choose 1 to 500 different Plex friends.".into());
                let rows = req
                    .get("friends")
                    .and_then(Value::as_array)
                    .ok_or_else(invalid)?;
                if !(1..=500).contains(&rows.len()) {
                    return Err(invalid());
                }
                let mut selected = HashMap::with_capacity(rows.len());
                for row in rows {
                    let id = nonempty(&row["id"]).ok_or_else(invalid)?;
                    let name = nonempty(&row["username"]).ok_or_else(invalid)?;
                    if selected.insert(id.to_owned(), name.to_owned()).is_some() {
                        return Err(invalid());
                    }
                }
                Ok(Self::Selected(selected))
            }
            Some("import_plex_friends") if req.get("friends").is_none() => Ok(Self::All),
            _ => Err(MonarrError::Parse(
                "Unsupported Plex import request.".into(),
            )),
        }
    }

    pub(super) fn select(&self, eligible: &mut Vec<PlexUserLinkInput>) -> Result<()> {
        if let Self::Selected(selected) = self {
            eligible
                .retain(|person| selected.get(&person.plex_user_id) == Some(&person.plex_username));
            // Check every selection before creating the first account.
            if eligible.len() != selected.len() {
                return Err(MonarrError::Policy(
                    "Plex friends changed. Review the list again.".into(),
                ));
            }
        }
        Ok(())
    }
}

fn nonempty(v: &Value) -> Option<&str> {
    v.as_str().map(str::trim).filter(|s| !s.is_empty())
}

fn friend(v: &Value) -> Option<PlexUserLinkInput> {
    let id = v["id"].as_u64().map(|n| n.to_string()).or_else(|| {
        nonempty(&v["id"])
            .or_else(|| nonempty(&v["uuid"]))
            .map(str::to_owned)
    })?;
    let name = nonempty(&v["username"]).or_else(|| nonempty(&v["title"]))?;
    Some(PlexUserLinkInput {
        plex_user_id: id,
        plex_username: name.to_owned(),
        email: nonempty(&v["email"]).map(str::to_owned),
        thumb_url: nonempty(&v["thumb"]).map(str::to_owned),
        plex_token: None,
    })
}

pub(super) fn candidates(response: &Value) -> Result<(Vec<PlexUserLinkInput>, usize)> {
    let rows = response
        .as_array()
        .or_else(|| response["friends"].as_array())
        .ok_or_else(|| MonarrError::Parse("Plex did not return a friends list.".into()))?;
    let mut friends = rows.iter().filter_map(friend).collect::<Vec<_>>();
    // Discard both sides of any ambiguous pairing. Ordering must not decide
    // who receives a login, even if a friend changes names between requests.
    let mut ids = HashMap::new();
    let mut logins = HashMap::new();
    for person in &friends {
        *ids.entry(person.plex_user_id.clone()).or_insert(0usize) += 1;
        let name = person.plex_username.to_ascii_lowercase();
        if let Some(email) = person.email.as_deref().map(str::to_ascii_lowercase) {
            if email != name {
                *logins.entry(email).or_insert(0usize) += 1;
            }
        }
        *logins.entry(name).or_insert(0usize) += 1;
    }
    let unique = |value: &str| logins[&value.to_ascii_lowercase()] == 1;
    friends.retain(|person| {
        ids[&person.plex_user_id] == 1
            && unique(&person.plex_username)
            && person.email.as_deref().is_none_or(unique)
    });
    Ok((friends, rows.len()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn plex_selection_requires_unique_unchanged_identities() {
        let row = json!({"id":"1","username":"River"});
        let select = |friends: Value| {
            Import::parse(&json!({"__action":"import_selected_plex_friends","friends":friends}))
        };
        assert!(select(json!([])).is_err());
        assert!(select(json!([row, row])).is_err());
        let chosen = select(json!([row])).unwrap();
        for response in [
            json!([]),
            json!([{"id":"1","username":"Changed"}]),
            json!([{"id":"2","username":"River"}]),
            json!([row,{"id":1,"username":"Other"}]),
            json!([row,{"id":2,"username":"river"}]),
        ] {
            let (mut friends, _) = candidates(&response).unwrap();
            assert!(chosen.select(&mut friends).is_err());
        }
        assert!(candidates(&json!({"error":"unavailable"})).is_err());
        let (mut friends, total) = candidates(&json!({"friends":[
            {"id":2,"username":"other"},row,{"id":3,"username":"same@example.org"},
            {"id":4,"username":"collision","email":"SAME@example.org"}
        ]}))
        .unwrap();
        assert_eq!((total, friends.len()), (4, 2));
        chosen.select(&mut friends).unwrap();
        assert_eq!(friends.len(), 1);
        assert_eq!(friends[0].plex_user_id, "1");
    }
}
