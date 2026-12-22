//! Exercise native AMF pacing without the Windows vendor runtime.
#[path = "../src/amf/pipeline.rs"]
mod pipeline;

#[path = "../src/amf/policy.rs"]
mod policy;

#[path = "../src/amf/pump_policy.rs"]
mod pump_policy;

#[path = "../src/amf/pump_queue.rs"]
mod pump_queue;

#[path = "../src/amf_gate/state.rs"]
mod amf_gate_state;
