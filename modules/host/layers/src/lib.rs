//! Test harness for running built-ins outside the host checkout.
//! The distribution compiles these same sources with its private encoder broker.
pub mod plugin_cleanup;
// Only the broker invokes the private inspection and dispatch hooks.
#[allow(dead_code)]
pub mod stream_layers;
