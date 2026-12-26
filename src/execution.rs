//! Kite execution models and Zerodha commission calculation.

/// Kite brokerage and statutory charge calculation.
pub mod charges;
pub(crate) mod client;
/// Kite order, trade, and request models.
pub mod models;
pub(crate) mod parse;
pub(crate) mod reconcile;
