//! MQTT 3.1.1 transport for the edgeHub connection.

pub(crate) mod codec;
#[allow(
    dead_code,
    reason = "the inbound topics serve inputs, twin and methods, which come next"
)]
pub(crate) mod topic;
