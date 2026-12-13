//! The `sdbd` HTTP server as a library: the router, error mapping and telemetry, so tests and
//! embedders can build the same service the binary runs.

pub mod api;
pub mod error;
pub mod telemetry;
