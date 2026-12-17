//! Anarchia core. Everything here is platform-neutral so desktop, iOS and Android
//! frontends can share it. Networking (Tor) and media live in other crates.
pub mod attachments;
pub mod call;
pub mod error;
pub mod friend;
pub mod games;
pub mod history;
pub mod identity;
pub mod linkpreview;
pub mod media;
pub mod mailbox;
pub mod presence;
pub mod protocol;
pub mod session;
pub mod server;
pub mod sync;
pub mod settings;

pub use error::{Error, Result};
