use serde::{Deserialize, Serialize};

use crate::cli::dispatch::bindings;
use crate::cli::projection::{cli_params, Field};

cli_params! {
    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
    pub struct DispatchSendParams => DispatchSendProjection {
        /// Agent name or pane ID that receives the prompt.
        pub target: String => Field::new(String::new()).input(bindings::target()),
        /// Plain text. Newlines and tabs are kept; any other control character is rejected.
        pub text: String => Field::new(String::new()).input(bindings::text()),
        /// Pane ID of the sender. A dispatch to the sender's own pane is rejected.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub origin: Option<String> => Field::new(None).input(bindings::origin()),
    }
}

cli_params! {
    #[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
    pub struct DispatchListParams => DispatchListProjection {
        /// Include recently delivered, cancelled, expired, and failed dispatches.
        #[serde(default, skip_serializing_if = "super::is_false")]
        pub all: bool => Field::new(false).input(bindings::all()),
    }
}

cli_params! {
    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
    pub struct DispatchCancelParams => DispatchCancelProjection {
        /// Dispatch ID such as `d3`.
        pub dispatch_id: String => Field::new(String::new()).input(bindings::dispatch_id()),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum DispatchStatus {
    /// Waiting for the agent to become ready.
    Queued,
    /// Submitted to the agent terminal as text followed by Enter.
    Delivered,
    Cancelled,
    /// Not delivered before the queue time limit.
    Expired,
    Failed,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct DispatchInfo {
    pub dispatch_id: String,
    pub status: DispatchStatus,
    /// The target as the sender wrote it.
    pub target: String,
    pub terminal_id: String,
    /// The pane currently hosting the target terminal, when it still exists.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pane_id: Option<String>,
    pub agent: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_name: Option<String>,
    pub text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin: Option<String>,
    /// One-based position among prompts waiting for the same terminal.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub queue_position: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    pub created_unix_ms: u64,
    pub updated_unix_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_unix_ms: Option<u64>,
}
