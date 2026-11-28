//! Wire types shared by the tma host, relay, and guests.
//!
//! See `docs/design.md` for the session model these types describe.

mod access;
pub mod guest;
mod keys;
pub mod wire;

pub use access::{Action, Decision, Input, Mode, UnknownMode, is_invisible};
pub use keys::{Key, UnknownKey};
