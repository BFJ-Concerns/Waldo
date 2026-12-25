//! Waldo's versioned, transport-independent wire contract.
//!
//! The CLI, controller socket, and MCP binding all serialise these exact types.
//! Desktop backends implement them; they do not define transport-specific
//! alternatives.

mod action;
mod capability;
mod desktop;
mod desktop_code_words;
mod diagnostic;
mod error;
mod geometry;
mod identifiers;
mod message;
mod observation;
mod schema;
mod selector;

pub use action::*;
pub use capability::*;
pub use desktop::*;
pub use diagnostic::*;
pub use error::*;
pub use geometry::*;
pub use identifiers::*;
pub use message::*;
pub use observation::*;
pub use schema::*;
pub use selector::*;

/// The major version of Waldo's transport-independent protocol.
///
/// A binding says this number in its `hello`, and the controller serves only
/// a binding that says its own, refusing any other with
/// `incompatible_schema`. Nothing else tells apart a controller and a binding
/// built from different revisions, so the number changes with every change
/// to the wire types that such a pair could not work across while both said
/// the old one:
///
/// - a request document that was valid is refused or means something else:
///   a request field removed, renamed, retyped or made required, or an
///   omitted field given a new meaning;
/// - a binding built after the change writes, for a request that uses
///   nothing new, something the earlier controller refuses: a new request
///   field written even when unset, since requests refuse unknown fields;
/// - one end cannot decode the other's answer to a request both understand:
///   a result field removed, renamed or retyped, or a new one the reader
///   requires.
///
/// Within a major a request gains only new operations and optional fields
/// that are left off the wire when unset, and a result gains only fields its
/// reader can do without; `cleanup_limitation` in `StopResult` shows the
/// attributes for both. A reader ignores a result field it does not know.
///
/// The number names one wire contract. Changes that each need a new major
/// and reach the main branch apart take a number each, even when they were
/// written side by side: a tree holding only the first would otherwise say
/// the same number as a tree holding both.
///
/// Two other things carry the number and move with it. The saved request
/// corpus sits in `crates/waldo-verification/corpus/v<major>` with
/// `schema_major` in its manifest, and every document in it that the new
/// major would refuse or read differently is rewritten. One of them,
/// `every-request.json`, holds every operation and field a request can have,
/// and this crate's tests fail where a change under the same number breaks
/// one or a new one is missing. The entry for the
/// major under *Schema majors* in `docs/usage.md` tells an operator what to
/// change in a request document they kept. Everything else reads this
/// constant.
pub const SCHEMA_MAJOR_VERSION: u16 = 5;
