//! Keys a guest can press, named so every terminal backend can map them.

use std::str::FromStr;

use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Key {
    Enter,
    Escape,
    Tab,
    Backspace,
    Up,
    Down,
    Left,
    Right,
    CtrlC,
    CtrlD,
    /// One printable character, such as `1` or `y` to answer a menu.
    #[serde(untagged)]
    Char(char),
}

#[derive(Debug, thiserror::Error)]
#[error(
    "unknown key `{0}`: use enter, escape, tab, backspace, up, down, left, right, ctrl-c, ctrl-d, or one printable character"
)]
pub struct UnknownKey(String);

impl FromStr for Key {
    type Err = UnknownKey;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        let named = match value.to_ascii_lowercase().as_str() {
            "enter" | "return" => Some(Self::Enter),
            "escape" | "esc" => Some(Self::Escape),
            "tab" => Some(Self::Tab),
            "backspace" => Some(Self::Backspace),
            "up" => Some(Self::Up),
            "down" => Some(Self::Down),
            "left" => Some(Self::Left),
            "right" => Some(Self::Right),
            "ctrl-c" | "ctrl+c" => Some(Self::CtrlC),
            "ctrl-d" | "ctrl+d" => Some(Self::CtrlD),
            _ => None,
        };
        if let Some(key) = named {
            return Ok(key);
        }
        let mut chars = value.chars();
        match (chars.next(), chars.next()) {
            (Some(c), None) if !c.is_control() => Ok(Self::Char(c)),
            _ => Err(UnknownKey(value.to_owned())),
        }
    }
}

impl Key {
    /// The bytes a terminal sends for this key.
    #[must_use]
    pub fn bytes(self) -> Vec<u8> {
        match self {
            Self::Enter => b"\r".to_vec(),
            Self::Escape => b"\x1b".to_vec(),
            Self::Tab => b"\t".to_vec(),
            Self::Backspace => b"\x7f".to_vec(),
            Self::Up => b"\x1b[A".to_vec(),
            Self::Down => b"\x1b[B".to_vec(),
            Self::Right => b"\x1b[C".to_vec(),
            Self::Left => b"\x1b[D".to_vec(),
            Self::CtrlC => b"\x03".to_vec(),
            Self::CtrlD => b"\x04".to_vec(),
            Self::Char(c) => c.to_string().into_bytes(),
        }
    }
}

impl std::fmt::Display for Key {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Enter => f.write_str("enter"),
            Self::Escape => f.write_str("escape"),
            Self::Tab => f.write_str("tab"),
            Self::Backspace => f.write_str("backspace"),
            Self::Up => f.write_str("up"),
            Self::Down => f.write_str("down"),
            Self::Left => f.write_str("left"),
            Self::Right => f.write_str("right"),
            Self::CtrlC => f.write_str("ctrl-c"),
            Self::CtrlD => f.write_str("ctrl-d"),
            Self::Char(c) => write!(f, "{c:?}"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_names_and_single_characters() -> Result<(), UnknownKey> {
        assert_eq!("Esc".parse::<Key>()?, Key::Escape);
        assert_eq!("ctrl+c".parse::<Key>()?, Key::CtrlC);
        assert_eq!("1".parse::<Key>()?, Key::Char('1'));
        assert!("hello".parse::<Key>().is_err());
        assert!("\u{1b}".parse::<Key>().is_err());
        Ok(())
    }

    #[test]
    fn serializes_names_and_characters() -> Result<(), serde_json::Error> {
        let keys = vec![Key::Down, Key::Char('y'), Key::Enter];
        let json = serde_json::to_string(&keys)?;
        assert_eq!(json, r#"["down","y","enter"]"#);
        assert_eq!(serde_json::from_str::<Vec<Key>>(&json)?, keys);
        Ok(())
    }
}
