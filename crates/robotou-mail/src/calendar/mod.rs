//! Inert iMIP invitations. Only an explicitly bound and reviewed response can
//! enter the ordinary durable outbox. No timers, URL loading or calendar writes.
mod model;
mod parse;
mod reply;
mod time;
pub use model::*;
pub use reply::Response;

#[cfg(test)]
mod tests;
