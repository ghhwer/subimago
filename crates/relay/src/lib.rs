//! Subimago relay: carries multiplexed TCP streams over plain HTTP so a
//! sandboxed page can reach the network with nothing but `fetch()`.
//!
//! Protocol v0 (see docs/RELAY.md):
//!
//! * `POST   /v1/session`                      -> `{"id": ...}`
//! * `POST   /v1/session/{id}/exchange?wait=ms` body: client frames,
//!   response: server frames + `X-Seq` header (long-polls up to `wait` ms)
//! * `DELETE /v1/session/{id}`
//!
//! Frame: `kind:u8, stream:u32 BE, len:u32 BE, payload`.

mod server;

pub use subimago_net::{policy, proto};

pub use policy::Policy;
pub use server::{router, Config, Relay};
