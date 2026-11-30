//! InMemoryDb: the in-process stand-in for the durable store, as the
//! engine's `Db` port and the forge's `ForgeConnectionStore`.

mod connections;
mod seed;
mod state;
mod store;

pub use seed::seed_log_row;
pub use state::{DbHook, InMemoryDb};
