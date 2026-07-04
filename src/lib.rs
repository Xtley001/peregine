// src/lib.rs — Peregrine library crate
//
// Exposes every module as part of the `peregrine` library so that both the
// binary (`src/main.rs`) and the integration tests (`tests/integration.rs`)
// compile against a single shared crate. Previously the modules were declared
// only inside the binary, which made `use peregrine::…` in the tests impossible
// to link (Finding #C4).

pub mod config;
pub mod indexers;
pub mod metrics;
pub mod monitor;
pub mod price_graph;
pub mod simulation;
pub mod sizing;
pub mod strategies;
pub mod submit;
pub mod types;
pub mod venue_router;
