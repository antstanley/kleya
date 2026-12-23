//! Choosing the source of a cold chunk: how good each source has been, which one a flight asks
//! next, and when it asks a second one.
//!
//! Nothing here waits or reads a clock. Every time is given by the caller, as the time since a
//! moment that it has chosen, so the same decisions can be repeated.

mod flight;
mod hedge;
mod outcomes;
mod selector;

pub use flight::{Answer, FlightPlan, Located, Step};
pub use selector::Selector;

#[cfg(test)]
mod tests;
