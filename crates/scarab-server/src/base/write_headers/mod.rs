//! The request headers that make a write safe to send again after its answer
//! was lost: the condition it carries, and the key that names it.

pub(crate) mod etag;
/// The `Idempotency-Key` header of the routes that take one.
pub(crate) mod idempotency;
