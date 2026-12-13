// SPDX-License-Identifier: MIT

//! Display forwarding policy and control socket request/reply types.

use std::error::Error;
use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Serialize};

/// Policy controlling whether a VM may present windows on the host display.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DisplayPolicy {
    /// Display forwarding is disabled and new connections are rejected.
    Off,
    /// First window presentation requires explicit user approval.
    Ask,
    /// Display forwarding is allowed without prompting.
    On,
    /// Display connections stay alive but surfaces are hidden from the host display.
    Hide,
}

impl DisplayPolicy {
    /// Returns the canonical lowercase string form of the policy.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Ask => "ask",
            Self::On => "on",
            Self::Hide => "hide",
        }
    }
}

impl fmt::Display for DisplayPolicy {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Returned when parsing an unrecognized [`DisplayPolicy`] string.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ParseDisplayPolicyError;

impl fmt::Display for ParseDisplayPolicyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("invalid display policy; expected one of: off, ask, on, hide")
    }
}

impl Error for ParseDisplayPolicyError {}

impl FromStr for DisplayPolicy {
    type Err = ParseDisplayPolicyError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "off" => Ok(Self::Off),
            "ask" => Ok(Self::Ask),
            "on" => Ok(Self::On),
            "hide" => Ok(Self::Hide),
            _ => Err(ParseDisplayPolicyError),
        }
    }
}

/// Request sent to the display proxy's local control socket.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", from = "ControlRequestWire")]
pub enum ControlRequest {
    /// Query current display proxy state.
    Status,
    /// Update the active display policy.
    Set {
        /// New display policy to apply.
        policy: DisplayPolicy,
    },
}

#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
enum ControlRequestWire {
    // Empty struct variant ensures serde enforces `deny_unknown_fields` on `status`.
    Status {},
    Set { policy: DisplayPolicy },
}

impl From<ControlRequestWire> for ControlRequest {
    fn from(wire: ControlRequestWire) -> Self {
        match wire {
            ControlRequestWire::Status {} => Self::Status,
            ControlRequestWire::Set { policy } => Self::Set { policy },
        }
    }
}

/// Snapshot of the display proxy's runtime state.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ControlStatus {
    /// Current display policy.
    pub policy: DisplayPolicy,
    /// Number of currently connected guest Wayland clients.
    pub active_clients: usize,
    /// Whether the host `ftlproxy-display-redeem` GPU bridge is connected.
    pub has_gpu_redeem: bool,
    /// Whether upstream Wayland connections are isolated with `wp_security_context_v1`.
    pub security_context: bool,
}

/// Reply returned by the display proxy's local control socket.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum ControlReply {
    /// Current runtime status of the display proxy.
    Status(ControlStatus),
    /// The control request could not be completed.
    Error {
        /// Human-readable description of the failure.
        message: String,
    },
}

#[cfg(test)]
mod tests {
    use std::error::Error;
    use std::str::FromStr;

    use super::{
        ControlReply, ControlRequest, ControlStatus, DisplayPolicy, ParseDisplayPolicyError,
    };

    #[test]
    fn policy_round_trip_str_and_json() -> Result<(), Box<dyn Error>> {
        let cases = [
            (DisplayPolicy::Off, "off", "\"off\""),
            (DisplayPolicy::Ask, "ask", "\"ask\""),
            (DisplayPolicy::On, "on", "\"on\""),
            (DisplayPolicy::Hide, "hide", "\"hide\""),
        ];

        for (policy, text, json) in cases {
            assert_eq!(policy.to_string(), text);
            assert_eq!(DisplayPolicy::from_str(text)?, policy);
            assert_eq!(serde_json::to_string(&policy)?, json);
            let decoded: DisplayPolicy = serde_json::from_str(json)?;
            assert_eq!(decoded, policy);
        }

        assert_eq!(
            DisplayPolicy::from_str("allow"),
            Err(ParseDisplayPolicyError)
        );
        assert_eq!(DisplayPolicy::from_str("ON"), Err(ParseDisplayPolicyError));
        assert_eq!(DisplayPolicy::from_str(""), Err(ParseDisplayPolicyError));
        Ok(())
    }

    #[test]
    fn control_request_serialization_and_unknown_field_rejection() -> Result<(), Box<dyn Error>> {
        let status_req = ControlRequest::Status;
        let json = serde_json::to_string(&status_req)?;
        assert_eq!(json, r#"{"action":"status"}"#);
        let parsed: ControlRequest = serde_json::from_str(&json)?;
        assert_eq!(parsed, status_req);

        let set_req = ControlRequest::Set {
            policy: DisplayPolicy::Hide,
        };
        let json = serde_json::to_string(&set_req)?;
        assert_eq!(json, r#"{"action":"set","policy":"hide"}"#);
        let parsed: ControlRequest = serde_json::from_str(&json)?;
        assert_eq!(parsed, set_req);

        let extra: Result<ControlRequest, _> =
            serde_json::from_str(r#"{"action":"status","extra":1}"#);
        assert!(extra.is_err());

        let bad_set: Result<ControlRequest, _> =
            serde_json::from_str(r#"{"action":"set","policy":"on","extra":true}"#);
        assert!(bad_set.is_err());
        Ok(())
    }

    #[test]
    fn control_reply_serialization_and_unknown_field_rejection() -> Result<(), Box<dyn Error>> {
        let status_reply = ControlReply::Status(ControlStatus {
            policy: DisplayPolicy::Ask,
            active_clients: 2,
            has_gpu_redeem: true,
            security_context: true,
        });
        let json = serde_json::to_string(&status_reply)?;
        let parsed: ControlReply = serde_json::from_str(&json)?;
        assert_eq!(parsed, status_reply);

        let error_reply = ControlReply::Error {
            message: String::from("bad policy"),
        };
        let json = serde_json::to_string(&error_reply)?;
        assert_eq!(json, r#"{"kind":"error","message":"bad policy"}"#);
        let parsed: ControlReply = serde_json::from_str(&json)?;
        assert_eq!(parsed, error_reply);

        let extra_status: Result<ControlReply, _> = serde_json::from_str(
            r#"{"kind":"status","policy":"on","active_clients":0,"has_gpu_redeem":false,"security_context":false,"rogue":1}"#,
        );
        assert!(extra_status.is_err());

        let extra_err: Result<ControlReply, _> =
            serde_json::from_str(r#"{"kind":"error","message":"x","extra":1}"#);
        assert!(extra_err.is_err());
        Ok(())
    }
}
