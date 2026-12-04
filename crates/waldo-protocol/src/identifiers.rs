use std::{borrow::Cow, error::Error, fmt, str::FromStr};

use schemars::JsonSchema;
use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::desktop_code_words::{ADJECTIVES, NOUNS};

/// Reserved client-supplied value retained for wire compatibility.
///
/// The controller does not read this value; driving authority belongs to
/// the independently assigned [`ConnectionId`].
#[derive(Clone, Debug, Eq, Hash, JsonSchema, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(transparent)]
#[schemars(transparent)]
pub struct ClientId(
    /// At least one non-whitespace character, the rule [`ClientId::new`]
    /// enforces on every decoded value.
    #[schemars(regex(pattern = r"\S"))]
    String,
);

impl ClientId {
    /// Creates a client identity after rejecting an empty or whitespace-only
    /// value.
    pub fn new(value: impl Into<String>) -> Result<Self, InvalidClientId> {
        let value = value.into();
        if value.trim().is_empty() {
            return Err(InvalidClientId);
        }

        Ok(Self(value))
    }

    /// Returns the client-supplied identity.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl<'de> Deserialize<'de> for ClientId {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let value = String::deserialize(deserializer)?;
        Self::new(value).map_err(serde::de::Error::custom)
    }
}

/// A client identity was empty or contained only whitespace.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct InvalidClientId;

impl fmt::Display for InvalidClientId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("a client identifier cannot be empty")
    }
}

impl Error for InvalidClientId {}

macro_rules! numeric_identifier {
    ($(#[$meta:meta])* $name:ident) => {
        $(#[$meta])*
        #[derive(
            Clone, Copy, Debug, Deserialize, Eq, Hash, JsonSchema, Ord, PartialEq, PartialOrd,
            Serialize,
        )]
        #[serde(transparent)]
        #[schemars(transparent)]
        pub struct $name(u64);

        impl $name {
            /// Constructs an identifier from its wire value.
            pub const fn new(value: u64) -> Self {
                Self(value)
            }

            /// Returns the wire value used by machine-readable bindings.
            pub const fn get(self) -> u64 {
                self.0
            }
        }
    };
}

numeric_identifier!(
    /// Identity for one request on a controller connection, chosen by the
    /// client that sends it.
    RequestId
);
numeric_identifier!(
    /// Session-local identity for one controller connection, assigned by the
    /// controller.
    ConnectionId
);
numeric_identifier!(
    /// Session-local identity for one period of driving authority, assigned
    /// by the controller.
    DrivingSessionId
);
numeric_identifier!(
    /// Session-local identity for one captured desktop observation, assigned
    /// by the controller.
    ObservationId
);
numeric_identifier!(
    /// Opaque identity for one driving-session clipboard preservation guard,
    /// assigned by the controller.
    ClipboardPreservationId
);
numeric_identifier!(
    /// Stable Niri identity for one workspace during the compositor session.
    WorkspaceId
);

/// Identity for one desktop the controller serves — the live desktop or a
/// private one — assigned by the controller and never reused while it runs.
///
/// On the wire it is a code of two words joined by a hyphen, an adjective
/// then a noun, such as `rampant-badger`: short enough for an agent to give
/// back exactly and for an operator to type from sight. A code is read in
/// any letter case and always written in lower case. Which desktop is the
/// live one is a fact Query reports, never a property of the code.
#[derive(Clone, Copy, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct DesktopId(u32);

impl DesktopId {
    /// How many distinct desktop codes there are.
    pub const CODES: u32 = (ADJECTIVES.len() * NOUNS.len()) as u32;

    /// The code numbered `index`, counting from zero below [`Self::CODES`];
    /// `None` past the last.
    pub const fn from_index(index: u32) -> Option<Self> {
        if index < Self::CODES {
            Some(Self(index))
        } else {
            None
        }
    }

    /// This code's number, below [`Self::CODES`].
    pub const fn index(self) -> u32 {
        self.0
    }

    fn words(self) -> (&'static str, &'static str) {
        let nouns = NOUNS.len() as u32;
        (
            ADJECTIVES[(self.0 / nouns) as usize],
            NOUNS[(self.0 % nouns) as usize],
        )
    }
}

impl fmt::Display for DesktopId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let (adjective, noun) = self.words();
        write!(formatter, "{adjective}-{noun}")
    }
}

impl fmt::Debug for DesktopId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "DesktopId({self})")
    }
}

impl FromStr for DesktopId {
    type Err = InvalidDesktopId;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        let invalid = |reason| InvalidDesktopId {
            value: value.to_owned(),
            reason,
        };
        let (adjective, noun) = value
            .split_once('-')
            .filter(|(adjective, noun)| is_code_word(adjective) && is_code_word(noun))
            .ok_or_else(|| invalid(InvalidDesktopIdReason::Malformed))?;
        let position = |list: &[&str], word: &str| {
            list.iter()
                .position(|candidate| candidate.eq_ignore_ascii_case(word))
        };
        let unknown = || invalid(InvalidDesktopIdReason::UnknownWords);
        let adjective = position(&ADJECTIVES, adjective).ok_or_else(unknown)?;
        let noun = position(&NOUNS, noun).ok_or_else(unknown)?;
        Ok(Self((adjective * NOUNS.len() + noun) as u32))
    }
}

impl Serialize for DesktopId {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for DesktopId {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let value = Cow::<str>::deserialize(deserializer)?;
        value.parse().map_err(serde::de::Error::custom)
    }
}

impl JsonSchema for DesktopId {
    fn schema_name() -> Cow<'static, str> {
        "DesktopId".into()
    }

    fn inline_schema() -> bool {
        true
    }

    fn json_schema(_: &mut schemars::SchemaGenerator) -> schemars::Schema {
        schemars::json_schema!({
            "type": "string",
            "pattern": DESKTOP_CODE_PATTERN,
            "examples": ["rampant-badger"],
        })
    }
}

/// The shape every desktop code has; the words themselves are checked
/// against the controller's lists when the code is read.
const DESKTOP_CODE_PATTERN: &str = "^[A-Za-z]+-[A-Za-z]+$";

/// Whether `word` could be one word of a desktop code, as
/// [`DESKTOP_CODE_PATTERN`] has it.
fn is_code_word(word: &str) -> bool {
    !word.is_empty() && word.bytes().all(|byte| byte.is_ascii_alphabetic())
}

/// A desktop identifier was not two words of the desktop code lists joined
/// by a hyphen.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct InvalidDesktopId {
    value: String,
    reason: InvalidDesktopIdReason,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum InvalidDesktopIdReason {
    /// Not two words of letters joined by a hyphen.
    Malformed,
    /// Two words of the right shape, where the first is not on the
    /// controller's list of adjectives or the second not on its list of
    /// nouns.
    UnknownWords,
}

impl fmt::Display for InvalidDesktopId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.reason {
            InvalidDesktopIdReason::Malformed => write!(
                formatter,
                "{:?} is not a desktop identifier, which is two words joined by a hyphen, such as rampant-badger",
                self.value
            )?,
            InvalidDesktopIdReason::UnknownWords => write!(
                formatter,
                "{:?} is not a desktop identifier: it has the shape of one, but its words are not Waldo's",
                self.value
            )?,
        }
        formatter.write_str(
            "; copy a desktop's code from a result's desktop_id or from what `waldo desktops` lists",
        )
    }
}

impl Error for InvalidDesktopId {}

macro_rules! text_identifier {
    ($(#[$meta:meta])* $name:ident) => {
        $(#[$meta])*
        #[derive(
            Clone, Debug, Deserialize, Eq, Hash, JsonSchema, Ord, PartialEq, PartialOrd, Serialize,
        )]
        #[serde(transparent)]
        #[schemars(transparent)]
        pub struct $name(pub String);
    };
}

text_identifier!(
    /// Stable identifier for a compositor output within the active session.
    OutputId
);
text_identifier!(
    /// Stable identifier for a positively identified Niri window.
    WindowId
);
text_identifier!(
    /// Session-local opaque handle for an accessibility element.
    ElementHandle
);

#[cfg(test)]
mod tests {
    use super::{ClientId, DesktopId};

    #[test]
    fn the_published_client_identifier_schema_states_the_decoding_rule() {
        let schema = serde_json::to_value(schemars::schema_for!(ClientId)).unwrap();

        assert_eq!(schema["type"], "string");
        assert_eq!(schema["pattern"], r"\S");
    }

    #[test]
    fn client_identifiers_must_contain_visible_content() {
        assert!(ClientId::new("").is_err());
        assert!(ClientId::new("  \n").is_err());
        assert_eq!(ClientId::new("mcp").unwrap().as_str(), "mcp");
    }

    #[test]
    fn deserialisation_applies_client_identifier_validation() {
        assert!(serde_json::from_str::<ClientId>(r#"" ""#).is_err());
    }

    #[test]
    fn every_desktop_code_reads_back_as_itself() {
        for index in 0..DesktopId::CODES {
            let code = DesktopId::from_index(index).unwrap();
            assert_eq!(code.to_string().parse::<DesktopId>(), Ok(code));
        }
        assert_eq!(DesktopId::from_index(DesktopId::CODES), None);
    }

    #[test]
    fn a_desktop_code_is_the_same_code_in_any_letter_case() {
        let code: DesktopId = "rampant-badger".parse().unwrap();

        assert_eq!("Rampant-BADGER".parse(), Ok(code));
        assert_eq!(code.to_string(), "rampant-badger");
        assert_eq!(serde_json::to_value(code).unwrap(), "rampant-badger");
        assert_eq!(
            serde_json::from_str::<DesktopId>(r#""RAMPANT-badger""#).unwrap(),
            code
        );
    }

    #[test]
    fn anything_but_two_listed_words_is_no_desktop_code() {
        for value in [
            "",
            "rampant",
            "rampant-badger-hill",
            "rampant badger",
            "rampant_badger",
            " rampant-badger",
            "badger-rampant",
            "rampant-badgr",
            "5397876606190503",
        ] {
            assert!(value.parse::<DesktopId>().is_err(), "{value:?}");
        }
        assert!(serde_json::from_str::<DesktopId>("4").is_err());
    }

    #[test]
    fn a_malformed_code_is_refused_with_the_shape_a_code_takes() {
        for value in [
            "5397876606190503",
            "rampant_badger",
            "rampant-badger-hill",
            "rampant-",
            "-badger",
            "rampant1-badger",
            "rampant-badger1",
        ] {
            let message = value.parse::<DesktopId>().unwrap_err().to_string();
            assert!(
                message.contains("two words joined by a hyphen, such as rampant-badger"),
                "{message}"
            );
            assert!(!message.contains("not Waldo's"), "{message}");
            assert!(message.contains("desktop_id"), "{message}");
            assert!(message.contains("waldo desktops"), "{message}");
        }
    }

    #[test]
    fn a_code_of_the_right_shape_with_unlisted_words_is_refused_as_not_waldos() {
        for value in ["rampant-badgr", "badger-rampant", "Florp-Quux"] {
            let message = value.parse::<DesktopId>().unwrap_err().to_string();
            assert!(message.contains("its words are not Waldo's"), "{message}");
            assert!(!message.contains("joined by a hyphen"), "{message}");
            assert!(message.contains("desktop_id"), "{message}");
            assert!(message.contains("waldo desktops"), "{message}");
        }
    }

    #[test]
    fn the_desktop_code_lists_hold_distinct_lower_case_words() {
        use crate::desktop_code_words::{ADJECTIVES, NOUNS};

        let mut seen = std::collections::BTreeSet::new();
        for word in ADJECTIVES.iter().chain(NOUNS.iter()) {
            assert!(
                !word.is_empty() && word.bytes().all(|byte| byte.is_ascii_lowercase()),
                "{word:?}"
            );
            assert!(seen.insert(*word), "{word:?} appears twice");
        }
    }

    #[test]
    fn the_published_desktop_identifier_schema_states_its_shape() {
        let schema = serde_json::to_value(schemars::schema_for!(DesktopId)).unwrap();

        assert_eq!(schema["type"], "string");
        let pattern = schema["pattern"].as_str().unwrap();
        assert_eq!(pattern, super::DESKTOP_CODE_PATTERN);
    }
}
