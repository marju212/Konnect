#[allow(clippy::all, warnings)]
pub mod gen;

pub mod builders;
pub mod client;
mod endpoint;
pub mod footprint_pad;
pub mod footprint_text;
pub mod socket;
pub mod transform;
pub mod types;
pub mod via_protection;

pub use client::{
    is_transport_unreachable, unreachable_reason, ApiStatusError, BoardTargetError,
    IpcDocumentObservationError, IpcFailure, KiCadIpcClient, PingOutcome, TransportUnreachable,
    UnreachableReason,
};
pub use endpoint::redact_endpoint;
pub use socket::{
    candidate_socket_paths, detect_ipc_address, effective_ipc_address, enable_late_detection,
};
pub use types::*;
