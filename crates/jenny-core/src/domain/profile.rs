//! A principal's stored attributes (ADR-024).

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use super::Aggregate;

/// What a service keeps about a principal that no credential carries, versioned like any
/// aggregate (ADR-012) and loaded and saved through the
/// [`Profiles`](crate::port::Profiles) port.
///
/// Its id is the principal's id. It holds two JSON maps, kept apart because a policy has
/// to be able to tell them apart:
///
/// - [`attributes`](Self::attributes): written by admins and sync jobs, and trusted. An
///   identity attribute with a `{ profile: <name> }` source reads its value from here,
///   and a policy sees it as `principal.<name>`.
/// - [`claimed`](Self::claimed): written by the user, for the attributes the identity
///   schema declares `user_editable`. A policy sees them only as
///   `principal.claimed.<name>`, never as `principal.<name>`.
///
/// ```
/// use jenny_core::domain::Profile;
///
/// let mut profile = Profile::new("u-1");
/// profile.set_attribute("department", "editorial");
/// profile.set_claimed("display_name", "Ada");
/// assert_eq!(profile.attribute("department"), Some(&serde_json::json!("editorial")));
/// assert_eq!(profile.claimed_value("display_name"), Some(&serde_json::json!("Ada")));
/// assert!(profile.attribute("display_name").is_none());
/// ```
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Profile {
    id: String,
    #[serde(default)]
    attributes: Map<String, Value>,
    #[serde(default)]
    claimed: Map<String, Value>,
}

impl Profile {
    /// An empty profile for the principal `id`.
    pub fn new(id: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            attributes: Map::new(),
            claimed: Map::new(),
        }
    }

    /// The principal's id.
    pub fn principal_id(&self) -> &str {
        &self.id
    }

    /// What admins and sync jobs wrote: trusted.
    pub fn attributes(&self) -> &Map<String, Value> {
        &self.attributes
    }

    /// What the user wrote about themselves.
    pub fn claimed(&self) -> &Map<String, Value> {
        &self.claimed
    }

    /// A trusted value; `None` when absent or `null`.
    pub fn attribute(&self, name: &str) -> Option<&Value> {
        self.attributes.get(name).filter(|value| !value.is_null())
    }

    /// A claimed value; `None` when absent or `null`.
    pub fn claimed_value(&self, name: &str) -> Option<&Value> {
        self.claimed.get(name).filter(|value| !value.is_null())
    }

    /// Set a trusted value; `null` removes it.
    pub fn set_attribute(&mut self, name: impl Into<String>, value: impl Into<Value>) {
        set(&mut self.attributes, name.into(), value.into());
    }

    /// Set a claimed value; `null` removes it.
    pub fn set_claimed(&mut self, name: impl Into<String>, value: impl Into<Value>) {
        set(&mut self.claimed, name.into(), value.into());
    }
}

fn set(map: &mut Map<String, Value>, name: String, value: Value) {
    if value.is_null() {
        map.remove(&name);
    } else {
        map.insert(name, value);
    }
}

impl Aggregate for Profile {
    type Id = String;
    const KIND: &'static str = "profile";

    fn id(&self) -> String {
        self.id.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn null_removes_and_the_two_maps_stay_apart() {
        let mut profile = Profile::new("u-1");
        profile.set_attribute("department", "editorial");
        profile.set_claimed("department", "mine");
        assert_eq!(profile.attribute("department"), Some(&json!("editorial")));
        assert_eq!(profile.claimed_value("department"), Some(&json!("mine")));
        profile.set_claimed("department", Value::Null);
        assert!(profile.claimed().is_empty());
        assert_eq!(profile.attributes().len(), 1);
        assert_eq!(profile.id(), "u-1");
    }

    #[test]
    fn it_round_trips_and_older_documents_load() {
        let mut profile = Profile::new("u-1");
        profile.set_attribute("level", 3);
        profile.set_claimed("display_name", "Ada");
        let document = serde_json::to_value(&profile).unwrap();
        assert_eq!(
            document,
            json!({ "id": "u-1", "attributes": { "level": 3 }, "claimed": { "display_name": "Ada" } })
        );
        assert_eq!(
            serde_json::from_value::<Profile>(document).unwrap(),
            profile
        );
        let bare: Profile = serde_json::from_value(json!({ "id": "u-2" })).unwrap();
        assert_eq!(bare, Profile::new("u-2"));
    }
}
