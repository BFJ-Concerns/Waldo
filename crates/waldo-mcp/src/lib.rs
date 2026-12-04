//! STDIO Model Context Protocol binding for Waldo's controller authority.

mod error;
mod guidance;
mod result;
mod server;
mod tools;

pub use error::McpError;
pub use server::McpServer;
