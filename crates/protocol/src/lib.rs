//! Wire types shared by the tma host, relay, and guests.
//!
//! See `docs/design.md` for the session model these types describe.

mod access;
mod keys;
pub mod wire;

pub use access::{Action, Decision, Input, Mode, UnknownMode};
pub use keys::{Key, UnknownKey};
