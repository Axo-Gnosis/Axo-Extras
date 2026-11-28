//! Fetch the authenticated account's Cloud Code model roster.

use std::fmt::Write as _;

use async_trait::async_trait;
use axo_ai::{Error, Model, ModelAuth, ModelsRequest, ProviderModels};
use percent_encoding::percent_decode_str;
use reqwest::StatusCode;
use serde_json::Value;

use crate::PROJECT_ID;
use crate::catalog::parse_roster;
use crate::cloud_code::CloudCodeClient;
use crate::project::{MAX_RESPONSE_BYTES, read_json, rpc_detail_reason};

#[async_trait]
impl ProviderModels for CloudCodeClient {
    async fn list(&self, request: ModelsRequest) -> Result<Vec<Model>, Error> {
        let Some(auth) = request.auth else {
            tracing::debug!("Antigravity model listing skipped without auth");
            return Ok(Vec::new());
        };
        parse_roster(self.fetch_available_models(&auth).await?)
    }
}

impl CloudCodeClient {
    async fn fetch_available_models(&self, auth: &ModelAuth) -> Result<Value, Error> {
        let request = list_request(self, auth)?;
        let response = self.execute(request).await.map_err(|error| {
            let reason = if error.is_timeout() {
                "request timed out"
            } else {
                "request failed"
            };
            Error::Auth(format!("Antigravity model listing: {reason}"))
        })?;
        let status = response.status();
        if !status.is_success() {
            let error = if status == StatusCode::FORBIDDEN {
                // The request's ACCOUNT_TIMEOUT also covers reading the response body.
                let body = read_json(response, MAX_RESPONSE_BYTES).await;
                let project = auth.credential_metadata.get(PROJECT_ID).map(String::as_str);
                listing_rejection(status, body.as_ref(), [auth.api_key.as_deref(), project])
            } else {
                listing_rejection(status, None, [None; 2])
            };
            return Err(error);
        }
        response.json().await.map_err(|error| {
            let reason = if error.is_decode() {
                "invalid JSON"
            } else if error.is_timeout() {
                "response body timed out"
            } else {
                "response body read failed"
            };
            Error::Config(format!(
                "Antigravity model listing: {reason} (HTTP {})",
                status.as_u16()
            ))
        })
    }
}

fn listing_rejection(
    status: StatusCode,
    body: Option<&Value>,
    secrets: [Option<&str>; 2],
) -> Error {
    let mut message = format!(
        "Antigravity model listing rejected (HTTP {})",
        status.as_u16()
    );
    if let Some(body) = body {
        let error = body.get("error");
        let rpc_status = error.and_then(known_rpc_status);
        let reason = error
            .and_then(|error| rpc_detail_reason(error, known_rejection_reason))
            .map(|(reason, _)| reason);
        if rpc_status.is_none() && reason.is_none() {
            write!(
                message,
                ": unclassified error body (error={}, status={}, details={})",
                field_shape(error),
                field_shape(error.and_then(|error| error.get("status"))),
                field_shape(error.and_then(|error| error.get("details"))),
            )
            .expect("writing to a String cannot fail");
        }
        for (label, value) in [("status", rpc_status), ("reason", reason)] {
            if let Some(value) = value {
                write!(message, " {label}={value}").expect("writing to a String cannot fail");
            }
        }
        if let Some(upstream) = error.and_then(|error| error["message"].as_str()) {
            let upstream = sanitize_upstream_message(upstream, secrets);
            if !upstream.is_empty() {
                write!(message, "; upstream message (untrusted): {upstream}")
                    .expect("writing to a String cannot fail");
            }
        }
    }
    Error::Auth(message)
}

fn sanitize_upstream_message(raw: &str, secrets: [Option<&str>; 2]) -> String {
    let mut message = percent_decode_str(raw).decode_utf8_lossy().into_owned();
    for secret in secrets
        .into_iter()
        .flatten()
        .filter(|secret| !secret.is_empty())
    {
        message = message.replace(secret, "[redacted]");
        // A literal credential can itself contain percent escapes.
        let decoded = percent_decode_str(secret).decode_utf8_lossy();
        if decoded != secret {
            message = message.replace(decoded.as_ref(), "[redacted]");
        }
    }
    message
        .chars()
        .map(|ch| {
            // Also neutralize bidi formatting controls that can reorder diagnostic text.
            if ch.is_control()
                || matches!(ch, '\u{061c}' | '\u{200e}'..='\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
            {
                ' '
            } else {
                ch
            }
        })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(512)
        .collect()
}

fn known_rpc_status(error: &Value) -> Option<&'static str> {
    // Indexed by canonical google.rpc.Code. REST HTTP codes are not RPC codes.
    const STATUS: [&str; 17] = [
        "OK",
        "CANCELLED",
        "UNKNOWN",
        "INVALID_ARGUMENT",
        "DEADLINE_EXCEEDED",
        "NOT_FOUND",
        "ALREADY_EXISTS",
        "PERMISSION_DENIED",
        "RESOURCE_EXHAUSTED",
        "FAILED_PRECONDITION",
        "ABORTED",
        "OUT_OF_RANGE",
        "UNIMPLEMENTED",
        "INTERNAL",
        "UNAVAILABLE",
        "DATA_LOSS",
        "UNAUTHENTICATED",
    ];
    error["status"]
        .as_str()
        .and_then(|status| STATUS.into_iter().find(|&known| known == status))
        .or_else(|| {
            let code = usize::try_from(error["code"].as_u64()?).ok()?;
            STATUS.get(code).copied()
        })
}

fn known_rejection_reason(reason: &str) -> Option<&'static str> {
    // Published google.api.ErrorReason codes and observed Cloud Code reasons.
    [
        "SERVICE_DISABLED",
        "ACCESS_TOKEN_SCOPE_INSUFFICIENT",
        "CONSUMER_INVALID",
        "CONSUMER_SUSPENDED",
        "USER_PROJECT_DENIED",
        "RESOURCE_PROJECT_INVALID",
        "SECURITY_POLICY_VIOLATED",
        "IAM_PERMISSION_DENIED",
        "VALIDATION_REQUIRED",
        "TOS_VIOLATION",
    ]
    .into_iter()
    .find(|&known| known == reason)
}

pub(crate) fn list_request(
    cloud_code: &CloudCodeClient,
    auth: &ModelAuth,
) -> Result<reqwest::Request, Error> {
    cloud_code
        .account_request("v1internal:fetchAvailableModels", auth)?
        .build()
        .map_err(|_| Error::Auth("Antigravity model listing request could not be built".into()))
}

fn field_shape(value: Option<&Value>) -> &'static str {
    match value {
        None => "missing",
        Some(Value::Null) => "null",
        Some(Value::Bool(_)) => "boolean",
        Some(Value::Number(n)) => match (n.as_u64(), n.as_i64()) {
            (Some(0), _) => "integer(zero)",
            (Some(_), None) => "integer(positive-u64-only)",
            (Some(_), Some(_)) => "integer(positive)",
            (None, Some(_)) => "integer(negative)",
            (None, None) => "number(non-integer-or-out-of-range)",
        },
        Some(Value::String(_)) => "string",
        Some(Value::Array(_)) => "array",
        Some(Value::Object(_)) => "object",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn forbidden_rejection_reports_only_known_google_codes() {
        for (code, status, reason) in [
            (403, "PERMISSION_DENIED", "ACCESS_TOKEN_SCOPE_INSUFFICIENT"),
            (7, "CANARY_UNKNOWN_STATUS", "VALIDATION_REQUIRED"),
        ] {
            let body = json!({"error": {
                "code": code,
                "status": status,
                "details": [{
                    "message": "CANARY_PRIVATE_DETAIL_MESSAGE",
                    "reason": reason,
                    "metadata": {
                        "validation_url": "https://accounts.google.com/?flow=CANARY_PRIVATE_TOKEN",
                        "consumer": "projects/CANARY_PRIVATE_PROJECT",
                        "account": "CANARY_PRIVATE_ACCOUNT",
                    },
                }, {
                    "reason": "CANARY_UNKNOWN_REASON",
                    "links": [{"url": "https://example.test/CANARY_PRIVATE_LINK"}],
                }],
            }});
            let error =
                listing_rejection(StatusCode::FORBIDDEN, Some(&body), [None; 2]).to_string();
            assert!(
                error.contains("(HTTP 403) status=PERMISSION_DENIED"),
                "{error}"
            );
            assert!(error.contains(&format!("reason={reason}")), "{error}");
            assert!(
                !error.contains("CANARY_") && !error.contains("https://"),
                "{error}"
            );
        }
    }

    #[test]
    fn unclassified_forbidden_rejection_does_not_reflect_body_values() {
        let body = json!({"error": {
            "code": 98765432,
            "status": "CANARY_UNKNOWN_STATUS",
            "message": " \r\n%00\t",
            "details": [{
                "message": "VALIDATION_REQUIRED CANARY_PRIVATE_DETAIL_MESSAGE",
                "reason": "CANARY_UNKNOWN_REASON",
                "metadata": {"reason": "SERVICE_DISABLED", "CANARY_KEY": "CANARY_VALUE"},
            }],
        }});
        let error = listing_rejection(StatusCode::FORBIDDEN, Some(&body), [None; 2]).to_string();
        assert!(
            error.ends_with(
                "(HTTP 403): unclassified error body (error=object, status=string, details=array)"
            ),
            "{error}"
        );
        for canary in [
            "98765432",
            "CANARY_",
            "VALIDATION_REQUIRED",
            "SERVICE_DISABLED",
        ] {
            assert!(!error.contains(canary), "{error}");
        }
    }

    #[test]
    fn upstream_message_redacts_request_secrets_before_truncating_to_one_line() {
        let token = "CANARY_token+secret";
        let project = "CANARY-project%2Fsecret";
        let prefix = "Bearer [redacted] Bearer [redacted] projects/[redacted] [redacted] ";
        // The final token straddles the cutoff in the untruncated diagnostic.
        let padding = "é".repeat(508 - prefix.chars().count());
        let body = json!({"error": {"message": format!(
            "  Bearer {token}\r\n%42earer%20CANARY_token%2bsecret%1b\u{202e}projects/{project}\tCANARY%2dproject%252Fsecret %00{padding}{token}",
        )}});
        let error = listing_rejection(
            StatusCode::FORBIDDEN,
            Some(&body),
            [Some(token), Some(project)],
        )
        .to_string();
        let (_, upstream) = error
            .split_once("; upstream message (untrusted): ")
            .unwrap();
        assert_eq!(upstream, format!("{prefix}{padding}[red"));
        assert_eq!(upstream.chars().count(), 512);
    }
}
