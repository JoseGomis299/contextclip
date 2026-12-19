//! Data-only annotations for an approved capture.

use std::fmt;

use serde::de::{MapAccess, Visitor, value::MapAccessDeserializer};
use serde::{Deserialize, Deserializer, Serialize, Serializer};

#[derive(Clone, Copy, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CaptureKind {
    Screenshot,
    Video,
}

/// Points are normalized to the captured frame, not the desktop: `[0, 0]`
/// is the top-left and `[1000, 1000]` is the bottom-right. The `kind`
/// field selects `stroke`, `arrow`, or `text` on the wire.
#[derive(Clone, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(remote = "Self", tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum Annotation {
    Stroke { points: Vec<[i32; 2]> },
    Arrow { from: [i32; 2], to: [i32; 2] },
    Text { at: [i32; 2], text: String },
}

impl Serialize for Annotation {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        Annotation::serialize(self, serializer)
    }
}

impl<'de> Deserialize<'de> for Annotation {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Object;
        impl<'de> Visitor<'de> for Object {
            type Value = Annotation;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("an annotation object tagged by kind")
            }

            fn visit_map<M: MapAccess<'de>>(self, map: M) -> Result<Annotation, M::Error> {
                Annotation::deserialize(MapAccessDeserializer::new(map))
            }
        }
        // Serde's internally tagged derive also accepts positional sequences.
        // Require an object before delegating tag and field handling to it.
        deserializer.deserialize_map(Object)
    }
}

impl Annotation {
    /// Checks the geometry and text limits after decoding or before rendering.
    pub fn validate(&self) -> Result<(), &'static str> {
        fn point([x, y]: [i32; 2]) -> Result<(), &'static str> {
            if (0..=1000).contains(&x) && (0..=1000).contains(&y) {
                Ok(())
            } else {
                Err("annotation coordinates must be between 0 and 1000")
            }
        }

        match self {
            Self::Stroke { points } => {
                if !(2..=128).contains(&points.len()) {
                    return Err("a stroke must have 2 to 128 points");
                }
                points.iter().copied().try_for_each(point)
            }
            Self::Arrow { from, to } => {
                point(*from)?;
                point(*to)?;
                if from == to {
                    return Err("an arrow must have distinct endpoints");
                }
                Ok(())
            }
            Self::Text { at, text } => {
                point(*at)?;
                let mut visible = false;
                for (i, ch) in text.chars().enumerate() {
                    if i >= 120 || ch.is_control() || matches!(ch, '\u{2028}' | '\u{2029}') {
                        return Err(TEXT_ERROR);
                    }
                    visible |= !ch.is_whitespace() && !default_ignorable(ch);
                }
                if !visible {
                    return Err(TEXT_ERROR);
                }
                Ok(())
            }
        }
    }
}

const TEXT_ERROR: &str = "annotation text must be 1 to 120 characters of visible single-line text without controls";

// Unicode default-ignorable code points (e.g. joiners and variation selectors)
// can accompany visible text but don't make an otherwise blank label visible.
fn default_ignorable(ch: char) -> bool {
    matches!(ch as u32,
        0x00ad | 0x034f | 0x061c | 0x115f..=0x1160 | 0x17b4..=0x17b5 | 0x180b..=0x180f |
        0x200b..=0x200f | 0x202a..=0x202e | 0x2060..=0x206f | 0x3164 | 0xfe00..=0xfe0f |
        0xfeff | 0xffa0 | 0xfff0..=0xfff8 | 0x1bca0..=0x1bca3 | 0x1d173..=0x1d17a |
        0xe0000..=0xe0fff
    )
}
