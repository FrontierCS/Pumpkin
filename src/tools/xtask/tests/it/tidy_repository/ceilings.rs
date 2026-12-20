//! Source files longer than the line limit, each with its ceiling, the most lines it may hold,
//! which only goes down. `limits.rs` gives the limit, its reason and the ratchet's precedent.

use super::limits::Ceilings;

pub(super) const CEILINGS: Ceilings<'static> = &[("src/app/gateway/src/lib.rs", 1144)];
