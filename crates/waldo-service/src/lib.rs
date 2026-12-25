//! The single private-socket authority for Waldo controller clients.

mod act;
mod batch;
mod caret;
mod desktop;
mod dispatch;
mod error;
mod executor;
mod focus_trail;
mod observe;
mod server;
mod settle;
mod socket_path;
mod verification;
mod window_place;

pub use desktop::{
    DesktopBackends, NoPrivateDesktops, PrivateDesktopHost, RunningPrivateDesktop, StoodUpDesktop,
};
pub use error::ServiceError;
pub use server::ControllerService;
