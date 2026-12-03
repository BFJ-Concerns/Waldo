//! Where the saved request corpus lives.
//!
//! The corpus is a set of request documents kept under one schema major of
//! the protocol, with a manifest whose `schema_major` says which. It sits in
//! a directory named for that major, and nothing else about it carries the
//! number: the text a document types and the names of its files stay as they
//! are from one major to the next.

use waldo_protocol::SCHEMA_MAJOR_VERSION;

/// The name of the directory under `corpus/` that holds the documents saved
/// under the protocol's schema major: `v` followed by the number.
///
/// The binding-parity test reads the corpus from there and the final
/// campaign files the document it replays under the same name, so a schema
/// major that changes without the corpus moving fails both.
pub fn saved_corpus_directory_name() -> String {
    format!("v{SCHEMA_MAJOR_VERSION}")
}
