//! STDIO Model Context Protocol binding for Waldo's controller authority.
//!
//! # Whose private desktop a request means
//!
//! The controller gives each of its callers a private desktop of its own:
//! `{"type":"private"}`, or a request naming no desktop, is the caller's
//! private desktop, stood up by the first request that asks for it. What
//! the binding presents to the controller as one caller is decided by the
//! MCP revision a request is under, because the revisions differ on whether
//! a process is a session.
//!
//! - **The revisions opened by `initialize`** make the process one session,
//!   so the process is one caller: every request naming `private` reaches
//!   the one private desktop the session has.
//! - **2026-07-28** has no session. A process may carry unrelated
//!   conversations, and state that outlasts a request is named by an
//!   identifier the client passes. So each request is a caller of its own:
//!   `private`, or no desktop, stands up a new private desktop every time,
//!   and the `desktop_id` in the result is the identifier later requests
//!   pass as `{"type":"existing","desktop_id":"ID"}`. Nothing a request means
//!   is read from an earlier request.
//!
//! The rest is the same under every revision, and already explicit. Act
//! names no desktop: it cites an observation, and runs on the desktop that
//! observation was taken on. The driving lease of a desktop is held by the
//! process's connection to the controller, taken by the first Act on that
//! desktop and lapsing when the process goes, as every lease lapses with its
//! holder. Stop takes no argument and means the whole server: it cancels
//! every batch and releases every lease the process holds, on every desktop,
//! so it never depends on a request naming the right one.
//!
//! What an agent may use of the person's own is decided here too, since every
//! agent comes through this binding: the `permission` module, with the
//! `question` module putting its question to the person.
//!
//! The guidance a model is given, in the `guidance` module and the skill, is
//! one text for every revision, since a model cannot tell which its client
//! speaks. It has the model send `private` once and name the desktop by its
//! identifier from then on, which is right under each.

mod act;
mod arguments;
mod error;
mod guidance;
mod jsonrpc;
mod parts;
mod permission;
mod picture_size;
mod question;
mod resources;
mod result;
mod revision;
mod server;
mod tools;
mod webp_image;

pub use error::McpError;
pub use result::ImagePresentation;
pub use server::McpServer;
