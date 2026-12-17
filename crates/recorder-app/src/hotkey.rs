//! Global shortcut chords such as `Ctrl+Alt+R`.

use std::fmt;
use std::str::FromStr;

/// One modifier set plus one key, comparable regardless of how it was written.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Chord {
    ctrl: bool,
    alt: bool,
    shift: bool,
    win: bool,
    key: u16,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ChordError {
    Empty,
    NoModifier,
    NoKey,
    SecondKey(String),
    RepeatedModifier(String),
    UnknownKey(String),
}

impl fmt::Display for ChordError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Empty => write!(f, "empty part in shortcut"),
            Self::NoModifier => write!(f, "needs at least one of Ctrl, Alt, Shift or Win"),
            Self::NoKey => write!(f, "no key after the modifiers"),
            Self::SecondKey(key) => write!(f, "only one key allowed, found another: {key}"),
            Self::RepeatedModifier(name) => write!(f, "{name} appears twice"),
            Self::UnknownKey(key) => write!(f, "unknown key `{key}`"),
        }
    }
}

impl std::error::Error for ChordError {}

impl Chord {
    /// `MOD_ALT | MOD_CONTROL | MOD_SHIFT | MOD_WIN` bits for `RegisterHotKey`.
    pub fn win32_modifiers(&self) -> u32 {
        u32::from(self.alt) | u32::from(self.ctrl) << 1 | u32::from(self.shift) << 2 | u32::from(self.win) << 3
    }

    /// The Win32 virtual-key code.
    pub fn virtual_key(&self) -> u32 {
        u32::from(self.key)
    }
}

const NAMED_KEYS: [(&str, u16); 10] = [
    ("Space", 0x20),
    ("PageUp", 0x21),
    ("PageDown", 0x22),
    ("End", 0x23),
    ("Home", 0x24),
    ("PrintScreen", 0x2C),
    ("Insert", 0x2D),
    ("Delete", 0x2E),
    ("Pause", 0x13),
    ("Escape", 0x1B),
];

fn parse_key(text: &str) -> Option<u16> {
    let upper = text.to_ascii_uppercase();
    match upper.as_bytes() {
        [c] if c.is_ascii_uppercase() || c.is_ascii_digit() => return Some(u16::from(*c)),
        [b'F', digits @ ..] if !digits.is_empty() => {
            if let Ok(n @ 1..=24) = upper[1..].parse::<u16>() {
                return Some(0x6F + n);
            }
        }
        _ => {}
    }
    NAMED_KEYS.iter().find(|(name, _)| name.eq_ignore_ascii_case(text)).map(|&(_, vk)| vk)
}

fn key_name(vk: u16) -> String {
    match vk {
        0x30..=0x39 | 0x41..=0x5A => char::from(vk as u8).to_string(),
        0x70..=0x87 => format!("F{}", vk - 0x6F),
        _ => NAMED_KEYS.iter().find(|&&(_, code)| code == vk).map_or_else(|| format!("VK{vk:#04X}"), |(name, _)| name.to_string()),
    }
}

impl FromStr for Chord {
    type Err = ChordError;

    fn from_str(text: &str) -> Result<Self, ChordError> {
        let mut chord = Chord { ctrl: false, alt: false, shift: false, win: false, key: 0 };
        let mut key = None;
        for part in text.split('+').map(str::trim) {
            if part.is_empty() {
                return Err(ChordError::Empty);
            }
            let (flag, name) = match part.to_ascii_lowercase().as_str() {
                "ctrl" | "control" => (&mut chord.ctrl, "Ctrl"),
                "alt" => (&mut chord.alt, "Alt"),
                "shift" => (&mut chord.shift, "Shift"),
                "win" | "super" => (&mut chord.win, "Win"),
                _ => {
                    if key.is_some() {
                        return Err(ChordError::SecondKey(part.into()));
                    }
                    key = Some(parse_key(part).ok_or_else(|| ChordError::UnknownKey(part.into()))?);
                    continue;
                }
            };
            if std::mem::replace(flag, true) {
                return Err(ChordError::RepeatedModifier(name.into()));
            }
        }
        chord.key = key.ok_or(ChordError::NoKey)?;
        if chord.win32_modifiers() == 0 {
            return Err(ChordError::NoModifier);
        }
        Ok(chord)
    }
}

impl fmt::Display for Chord {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let modifiers = [(self.ctrl, "Ctrl+"), (self.alt, "Alt+"), (self.shift, "Shift+"), (self.win, "Win+")];
        for (on, name) in modifiers {
            if on {
                f.write_str(name)?;
            }
        }
        f.write_str(&key_name(self.key))
    }
}
