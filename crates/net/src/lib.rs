//! The guest's side of the network, with no I/O of its own.
//!
//! Ethernet frames from the guest's NIC go in, frames for it come out, and
//! everything that has to leave the sandbox is expressed as relay-protocol
//! frames ([`proto`]) that the host carries out however it likes.

mod gateway;
mod packet;
pub mod policy;
pub mod proto;

pub use gateway::{Gateway, NetConfig, NetStats};
pub use packet::{GATEWAY_IP, GUEST_IP};
pub use policy::Policy;
