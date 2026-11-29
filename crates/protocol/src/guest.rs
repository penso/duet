//! Who a guest is: the identity the relay gives each MCP connection.
//!
//! Names come from guests, so they are untrusted labels: the relay cleans
//! them when they are set, and the host cleans them again before showing
//! or forwarding them, because the relay is untrusted too.

use serde::{Deserialize, Serialize};

/// The longest guest name, in bytes: it fits Sheprd's guest labels.
pub const MAX_NAME_BYTES: usize = 32;

/// Shown when a guest gives no usable name.
pub const UNNAMED: &str = "guest";

/// What a guest joined as. Picked by the link it used, never by the guest.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    /// Reads, and sends input as the share's mode allows.
    #[default]
    Guest,
    /// Reads and posts review notes; never sends input or asks for a mode,
    /// whatever the mode.
    Reviewer,
}

impl Role {
    #[must_use]
    pub fn is_guest(&self) -> bool {
        *self == Self::Guest
    }

    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::Guest => "guest",
            Self::Reviewer => "reviewer",
        }
    }
}

/// A guest as the host sees it on each request.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Guest {
    /// Relay-assigned, unique within a session, such as `g2`. Not a secret.
    pub id: String,
    /// The name the guest set, or else its MCP client's name.
    pub name: String,
    /// The MCP client the guest connected with, such as `claude-code`.
    #[serde(default)]
    pub client: String,
    /// Absent from relays that predate roles, and left out for guests.
    #[serde(default, skip_serializing_if = "Role::is_guest")]
    pub role: Role,
}

/// A guest in the host's guest list.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct GuestStatus {
    #[serde(flatten)]
    pub guest: Guest,
    /// Seconds since the guest joined.
    pub joined_secs: u64,
    /// Seconds since the guest's last request.
    pub idle_secs: u64,
}

impl Guest {
    /// The guest, cleaned for display: the relay could have sent anything.
    #[must_use]
    pub fn cleaned(&self) -> Self {
        Self {
            id: clean_name(&self.id),
            name: clean_guest_name(&self.name),
            client: clean_guest_name(&self.client),
            role: self.role,
        }
    }
}

/// A short, single-line name: letters, digits, spaces, and `-_.`, at most
/// [`MAX_NAME_BYTES`], or [`UNNAMED`] when nothing usable is left. No
/// quotes, markup, control, or invisible characters survive, so a name can
/// be shown to the supervisor, quoted to an agent, or passed to Sheprd.
#[must_use]
pub fn clean_name(name: &str) -> String {
    let mut out = String::new();
    let kept = name
        .chars()
        .filter(|c| c.is_alphanumeric() || matches!(c, ' ' | '-' | '_' | '.'));
    for c in kept {
        if out.len() + c.len_utf8() > MAX_NAME_BYTES {
            break;
        }
        out.push(c);
    }
    let out = out.trim();
    if out.is_empty() {
        UNNAMED.to_owned()
    } else {
        out.to_owned()
    }
}

/// A guest's name or client name: [`clean_name`], and never shaped like a
/// relay id (`g` and digits), so no name can pass for another guest's id
/// when the host kicks by id or name. `g1` becomes `guest-g1`.
#[must_use]
pub fn clean_guest_name(name: &str) -> String {
    let name = clean_name(name);
    if looks_like_id(&name) {
        format!("guest-{name}")
    } else {
        name
    }
}

/// Whether `text` has the shape of a relay-assigned guest id.
#[must_use]
pub fn looks_like_id(text: &str) -> bool {
    text.strip_prefix(['g', 'G'])
        .is_some_and(|digits| !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_are_short_and_plain() {
        assert_eq!(clean_name("Alex"), "Alex");
        assert_eq!(clean_name("  Zoë Ünal "), "Zoë Ünal");
        assert_eq!(clean_name("x\"<b>`\n\u{202e}y"), "xby");
        assert_eq!(clean_name("\u{200b}"), UNNAMED);
        assert_eq!(clean_name(""), UNNAMED);
        let long = clean_name(&"é".repeat(40));
        assert!(long.len() <= MAX_NAME_BYTES, "{long}");
        assert_eq!(long.chars().count(), 16);
    }

    #[test]
    fn names_never_pass_for_ids() {
        assert_eq!(clean_guest_name("g1"), "guest-g1");
        assert_eq!(clean_guest_name(" G42 "), "guest-G42");
        assert_eq!(clean_guest_name("g"), "g");
        assert_eq!(clean_guest_name("greg"), "greg");
        assert_eq!(clean_guest_name("g1x"), "g1x");
        let relayed = Guest {
            id: "g1".into(),
            name: "g2".into(),
            client: "g3".into(),
            role: Role::Guest,
        };
        let cleaned = relayed.cleaned();
        assert_eq!(cleaned.id, "g1", "ids themselves are kept");
        assert_eq!(
            (cleaned.name.as_str(), cleaned.client.as_str()),
            ("guest-g2", "guest-g3")
        );
    }

    #[test]
    fn guests_from_older_relays_are_plain_guests() -> Result<(), serde_json::Error> {
        let old: Guest = serde_json::from_str(r#"{"id":"g1","name":"Alex","client":"codex"}"#)?;
        assert_eq!(old.role, Role::Guest);
        let json = serde_json::to_string(&old)?;
        assert!(
            !json.contains("role"),
            "older hosts see what they know: {json}"
        );
        Ok(())
    }

    #[test]
    fn status_flattens_the_guest() -> Result<(), serde_json::Error> {
        let status = GuestStatus {
            guest: Guest {
                id: "g1".into(),
                name: "Alex".into(),
                client: "codex".into(),
                role: Role::Reviewer,
            },
            joined_secs: 5,
            idle_secs: 1,
        };
        let json = serde_json::to_value(&status)?;
        assert_eq!(json["name"], "Alex");
        assert_eq!(json["role"], "reviewer");
        assert_eq!(serde_json::from_value::<GuestStatus>(json)?, status);
        Ok(())
    }
}
