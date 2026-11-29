//! Fetch the authenticated account's Cloud Code model roster.

use std::fmt::Write as _;

use async_trait::async_trait;
use axo_ai::{Error, Model, ModelAuth, ModelsRequest, ProviderModels};
use reqwest::StatusCode;
use serde_json::Value;

use crate::catalog::parse_roster;
use crate::cloud_code::CloudCodeClient;
use crate::json::{MAX_RESPONSE_BYTES, read_json};
use crate::project::rpc_detail_reason;

// The full roster carries metadata for every SKU, not just the curated chat rows.
const MAX_ROSTER_BYTES: usize = 8 * 1024 * 1024;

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
    /// The account roster as bounded JSON, for model listing and the usage fallback alike.
    /// Any failure is an error, so axo keeps the previous good result.
    pub(crate) async fn fetch_available_models(&self, auth: &ModelAuth) -> Result<Value, Error> {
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
        // The request's ACCOUNT_TIMEOUT also covers reading the response body.
        if !status.is_success() {
            let body = if status == StatusCode::FORBIDDEN {
                read_json(response, MAX_RESPONSE_BYTES).await.ok()
            } else {
                None
            };
            return Err(listing_rejection(status, body.as_ref()));
        }
        read_roster(response).await
    }
}

pub(crate) async fn read_roster(response: reqwest::Response) -> Result<Value, Error> {
    let status = response.status().as_u16();
    read_json(response, MAX_ROSTER_BYTES).await.map_err(|reason| {
        Error::Config(format!(
            "Antigravity model listing: {reason} (HTTP {status}, decoded byte limit {MAX_ROSTER_BYTES})"
        ))
    })
}

/// Only the status, fixed RPC vocabulary and field shapes: upstream messages can carry
/// account identifiers, links with tokens, or request data.
fn listing_rejection(status: StatusCode, body: Option<&Value>) -> Error {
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
    }
    Error::Auth(message)
}

pub(crate) fn known_rpc_status(error: &Value) -> Option<&'static str> {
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
            let error = listing_rejection(StatusCode::FORBIDDEN, Some(&body)).to_string();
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
        let error = listing_rejection(StatusCode::FORBIDDEN, Some(&body)).to_string();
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
    fn rejection_never_reflects_the_upstream_message() {
        let body = json!({"error": {
            "code": 403,
            "status": "PERMISSION_DENIED",
            "message": "person@example.test: see https://accounts.google.com/verify?token=CANARY_TOKEN CANARY_UNRELATED",
            "details": [{"reason": "SERVICE_DISABLED"}],
        }});
        let error = listing_rejection(StatusCode::FORBIDDEN, Some(&body)).to_string();
        assert_eq!(
            error,
            "Antigravity model listing rejected (HTTP 403) status=PERMISSION_DENIED reason=SERVICE_DISABLED"
        );
        for leak in ["person@example.test", "https://", "CANARY_"] {
            assert!(!error.contains(leak), "{error}");
        }
    }
}
