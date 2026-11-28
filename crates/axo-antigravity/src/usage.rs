//! Account quota from Cloud Code, with a model roster fallback for older deployments.

use std::collections::BTreeMap;

use async_trait::async_trait;
use axo_ai::{AccountUsage, Error, ModelAuth, ProviderUsage, UsageLimit};
use jiff::{Span, SpanRelativeTo, Timestamp};
use reqwest::{Request, Response, StatusCode};
use serde_json::Value;

use crate::cloud_code::CloudCodeClient;
use crate::json::{MAX_RESPONSE_BYTES, read_json};
use crate::models::known_rpc_status;

#[async_trait]
impl ProviderUsage for CloudCodeClient {
    async fn fetch(&self, auth: ModelAuth) -> Result<AccountUsage, Error> {
        let response = self
            .execute(summary_request(self, &auth)?)
            .await
            .map_err(|error| {
                let reason = if error.is_timeout() {
                    "request timed out"
                } else {
                    "request failed"
                };
                Error::Auth(format!("Antigravity usage: {reason}"))
            })?;
        // Unsupported or bucketless summaries reprobe on every due refresh rather than being
        // cached as absent: a deployment can start reporting buckets at any time.
        if summary_supported(response.status())? {
            let body = usage_json(response).await?;
            if let Some(report) = summary_report(&body)? {
                return Ok(report);
            }
        }
        roster_report(&self.fetch_available_models(&auth).await?)
    }
}

fn summary_request(client: &CloudCodeClient, auth: &ModelAuth) -> Result<Request, Error> {
    client
        .account_request("v1internal:retrieveUserQuotaSummary", auth)?
        .build()
        .map_err(|_| Error::Auth("Antigravity usage request could not be built".into()))
}

fn summary_supported(status: StatusCode) -> Result<bool, Error> {
    match status {
        StatusCode::NOT_FOUND | StatusCode::NOT_IMPLEMENTED => Ok(false),
        status => usage_status(status).map(|()| true),
    }
}

fn usage_status(status: StatusCode) -> Result<(), Error> {
    if status.is_success() {
        Ok(())
    } else {
        Err(Error::Auth(format!(
            "Antigravity usage request rejected (HTTP {})",
            status.as_u16()
        )))
    }
}

async fn usage_json(response: Response) -> Result<Value, Error> {
    let status = response.status();
    usage_status(status)?;
    read_json(response, MAX_RESPONSE_BYTES)
        .await
        .ok_or_else(|| {
            Error::Config(format!(
                "Antigravity usage: could not read a bounded JSON response (HTTP {})",
                status.as_u16()
            ))
        })
}

#[derive(Default)]
struct SummaryBucket {
    limit: UsageLimit,
    first_group: Option<usize>,
    disabled: bool,
}

/// None is reserved for a valid summary with no buckets, even before filtering.
fn summary_report(body: &Value) -> Result<Option<AccountUsage>, Error> {
    if let Some(error) = body.get("error").filter(|error| !error.is_null()) {
        let status = known_rpc_status(error)
            .map_or_else(String::new, |status| format!(" (status={status})"));
        return Err(Error::Auth(format!(
            "Antigravity usage: quota summary reported an error{status}"
        )));
    }
    let mut buckets = BTreeMap::new();
    for (index, group) in rows(body, "groups")?.iter().enumerate() {
        let scope = nonempty(&group["displayName"]);
        for bucket in rows(group, "buckets")? {
            add_bucket(&mut buckets, bucket, Some((index, scope)))?;
        }
    }
    for bucket in rows(body, "buckets")? {
        add_bucket(&mut buckets, bucket, None)?;
    }
    if buckets.is_empty() {
        return Ok(None);
    }
    let limits = buckets
        .into_values()
        .filter(|bucket| !bucket.disabled)
        .map(|bucket| {
            let mut limit = bucket.limit;
            if limit.label.is_empty() {
                limit.label = limit.id.clone();
            }
            limit
        })
        .collect();
    Ok(Some(AccountUsage {
        limits,
        ..Default::default()
    }))
}

fn add_bucket(
    buckets: &mut BTreeMap<String, SummaryBucket>,
    bucket: &Value,
    group: Option<(usize, Option<&str>)>,
) -> Result<(), Error> {
    let id = bucket["bucketId"]
        .as_str()
        .filter(|id| !id.trim().is_empty())
        .ok_or_else(malformed_summary)?;
    let disabled = match &bucket["disabled"] {
        Value::Null => false,
        Value::Bool(disabled) => *disabled,
        _ => return Err(malformed_summary()),
    };
    let entry = buckets
        .entry(id.to_owned())
        .or_insert_with(|| SummaryBucket {
            limit: UsageLimit {
                id: id.to_owned(),
                model: group.and_then(|(_, scope)| scope.map(str::to_owned)),
                ..Default::default()
            },
            first_group: group.map(|(index, _)| index),
            disabled: false,
        });
    entry.disabled |= disabled;
    if group.is_some_and(|(index, _)| entry.first_group != Some(index)) {
        entry.limit.model = None;
    }
    // Grouped rows come first; duplicate rows can fill in metadata they omit.
    if entry.limit.label.is_empty()
        && let Some(label) = nonempty(&bucket["displayName"])
    {
        entry.limit.label = label.to_owned();
    }
    let limit = &mut entry.limit;
    limit.used = limit
        .used
        .or_else(|| fraction_used(&bucket["remainingFraction"]));
    limit.remaining = limit
        .remaining
        .or_else(|| remaining_amount(&bucket["remainingAmount"]));
    limit.resets_at = limit.resets_at.or_else(|| reset_time(&bucket["resetTime"]));
    limit.window_ms = limit.window_ms.or_else(|| window_millis(&bucket["window"]));
    Ok(())
}

fn rows<'a>(body: &'a Value, key: &str) -> Result<&'a [Value], Error> {
    match body.as_object().ok_or_else(malformed_summary)?.get(key) {
        None | Some(Value::Null) => Ok(&[]),
        Some(Value::Array(rows)) => Ok(rows),
        _ => Err(malformed_summary()),
    }
}

fn malformed_summary() -> Error {
    Error::Config("Antigravity returned a malformed quota summary".into())
}

fn nonempty(value: &Value) -> Option<&str> {
    value
        .as_str()
        .map(str::trim)
        .filter(|text| !text.is_empty())
}

fn fraction_used(value: &Value) -> Option<f64> {
    value
        .as_f64()
        .filter(|value| (0.0..=1.0).contains(value))
        .map(|remaining| 1.0 - remaining)
}

fn remaining_amount(value: &Value) -> Option<u64> {
    let amount = value.as_i64().or_else(|| value.as_str()?.parse().ok())?;
    u64::try_from(amount).ok()
}

fn reset_time(value: &Value) -> Option<i64> {
    Some(value.as_str()?.parse::<Timestamp>().ok()?.as_millisecond())
}

fn window_millis(value: &Value) -> Option<u64> {
    let window = nonempty(value)?;
    let span: Span = match window {
        "weekly" => Span::new().days(7),
        window => window.parse().ok()?,
    };
    let duration = span.to_duration(SpanRelativeTo::days_are_24_hours()).ok()?;
    u64::try_from(duration.as_millis())
        .ok()
        .filter(|&ms| ms > 0)
}

fn roster_report(body: &Value) -> Result<AccountUsage, Error> {
    let models = body
        .get("models")
        .and_then(Value::as_object)
        .ok_or_else(|| {
            Error::Config("Antigravity returned a malformed model roster (invalid models)".into())
        })?;
    let mut limits: Vec<_> = models
        .iter()
        .filter_map(|(id, model)| {
            let quota = model.get("quotaInfo")?;
            let used = fraction_used(&quota["remainingFraction"]);
            let resets_at = reset_time(&quota["resetTime"]);
            if id.trim().is_empty() || (used.is_none() && resets_at.is_none()) {
                return None;
            }
            Some(UsageLimit {
                id: id.clone(),
                label: nonempty(&model["displayName"]).unwrap_or(id).to_owned(),
                model: Some(id.clone()),
                used,
                resets_at,
                ..Default::default()
            })
        })
        .collect();
    limits.sort_unstable_by(|a, b| a.id.cmp(&b.id));
    Ok(AccountUsage {
        limits,
        ..Default::default()
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cloud_code::CLOUD_CODE_ORIGIN;
    use crate::tests::{assert_cloud_code_headers, cloud_code};
    use reqwest::Method;
    use serde_json::json;

    #[test]
    fn summary_merges_buckets_without_guessing_amounts_or_scope() {
        let report = summary_report(&json!({
            "plan": "not-a-plan",
            "buckets": [
                {"bucketId": "count", "displayName": "Prompt credits", "remainingAmount": 0},
                {"bucketId": "fraction", "remainingFraction": 0, "resetTime": "2026-11-28T12:00:00.123Z"},
                {"bucketId": "hidden", "remainingFraction": 0.5},
                {"bucketId": "unknown", "remainingFraction": 1.01, "remainingAmount": "-1", "window": "unspecified", "resetTime": "bad"}
            ],
            "groups": [
                {"displayName": "Gemini", "buckets": [
                    {"bucketId": "fraction", "displayName": " Recent quota ", "remainingFraction": 0.75, "window": "5h"},
                    {"bucketId": "fraction"},
                    {"bucketId": "hidden", "disabled": true},
                    {"bucketId": "shared", "remainingAmount": "9007199254740993", "window": "weekly"}
                ]},
                {"displayName": "Claude", "buckets": [{"bucketId": "shared"}]}
            ]
        }))
        .unwrap()
        .unwrap();
        assert_eq!(
            report,
            AccountUsage {
                limits: vec![
                    UsageLimit {
                        id: "count".into(),
                        label: "Prompt credits".into(),
                        remaining: Some(0),
                        ..Default::default()
                    },
                    UsageLimit {
                        id: "fraction".into(),
                        label: "Recent quota".into(),
                        used: Some(0.25),
                        resets_at: Some(1_795_867_200_123),
                        window_ms: Some(18_000_000),
                        model: Some("Gemini".into()),
                        ..Default::default()
                    },
                    UsageLimit {
                        id: "shared".into(),
                        label: "shared".into(),
                        remaining: Some(9_007_199_254_740_993),
                        window_ms: Some(604_800_000),
                        ..Default::default()
                    },
                    UsageLimit {
                        id: "unknown".into(),
                        label: "unknown".into(),
                        ..Default::default()
                    },
                ],
                ..Default::default()
            }
        );
        for amount in [json!(0.25), json!(0.0), json!("9223372036854775808")] {
            assert_eq!(remaining_amount(&amount), None);
        }
    }

    #[test]
    fn only_unsupported_or_valid_empty_summaries_allow_roster_fallback() {
        for code in 100..=599 {
            let status = StatusCode::from_u16(code).unwrap();
            match code {
                404 | 501 => assert!(!summary_supported(status).unwrap()),
                200..=299 => assert!(summary_supported(status).unwrap()),
                _ => assert_eq!(
                    summary_supported(status).unwrap_err().to_string(),
                    format!("Antigravity usage request rejected (HTTP {code})")
                ),
            }
        }
        assert!(summary_report(&json!({})).unwrap().is_none());
        assert!(summary_report(&json!({"error": null})).unwrap().is_none());
        // An in-band error is a failed refresh, never an empty summary to fall back from.
        for rejected in [
            json!({"error": {"code": 7, "message": "CANARY person@example.test"}}),
            json!({"error": "CANARY", "buckets": [{"bucketId": "count", "remainingAmount": 3}]}),
        ] {
            let error = summary_report(&rejected).unwrap_err().to_string();
            assert!(error.contains("quota summary reported an error"), "{error}");
            assert!(!error.contains("CANARY") && !error.contains('@'), "{error}");
        }
        assert!(
            summary_report(&json!({"error": {"status": "PERMISSION_DENIED"}}))
                .unwrap_err()
                .to_string()
                .ends_with("(status=PERMISSION_DENIED)")
        );
        assert!(
            summary_report(&json!({"buckets": [], "groups": [{"buckets": []}]}))
                .unwrap()
                .is_none()
        );
        // Disabled-only and a real zero balance are known, unlike a bucketless summary.
        assert_eq!(
            summary_report(&json!({"buckets": [{"bucketId": "disabled", "disabled": true}]}))
                .unwrap(),
            Some(AccountUsage::default())
        );
        assert_eq!(
            summary_report(&json!({"buckets": [{"bucketId": "zero", "remainingAmount": 0}]}))
                .unwrap()
                .unwrap()
                .limits[0]
                .remaining,
            Some(0)
        );
        for malformed in [
            json!([]),
            json!({"buckets": {}}),
            json!({"groups": [{"buckets": [42]}]}),
            json!({"buckets": [{"bucketId": "x", "disabled": "true"}]}),
        ] {
            assert!(summary_report(&malformed).is_err());
        }
    }

    #[test]
    fn summary_uses_the_projectless_cloud_code_account_request() {
        let auth = ModelAuth {
            api_key: Some("synthetic-token".into()),
            base_url: Some("https://not-cloud-code.example".into()),
            ..Default::default()
        };
        let request = summary_request(&cloud_code(), &auth).unwrap();
        assert_eq!(request.method(), Method::POST);
        assert_eq!(
            request.url().as_str(),
            format!("{CLOUD_CODE_ORIGIN}/v1internal:retrieveUserQuotaSummary")
        );
        assert_cloud_code_headers(&request, "synthetic-token");
        let body: Value =
            serde_json::from_slice(request.body().unwrap().as_bytes().unwrap()).unwrap();
        assert_eq!(body, json!({}));
    }

    #[test]
    fn native_roster_reports_only_present_valid_per_model_quota() {
        // Wire shape: oh-my-pi's Antigravity usage parser and the native response
        // described in router-for-me/CLIProxyAPI#7669 (including reset-only quotaInfo).
        let roster = json!({
            "currentTier": {"id": "not-a-usage-plan"},
            "models": {
                "gemini-3.5-flash": {"displayName": "Gemini Flash"},
                "gemini-3.8-flash-medium": {"quotaInfo": {"remainingFraction": 0, "resetTime": "invalid"}},
                "gemini-3.8-flash-high": {"displayName": "Gemini Flash (High)", "quotaInfo": {"remainingFraction": 0.75, "resetTime": "2026-11-28T12:00:00.123Z"}},
                "claude-sonnet-4-6": {"displayName": "Claude Sonnet", "quotaInfo": {"resetTime": "2026-11-28T12:00:00Z"}},
                "bogus": {"quotaInfo": {"remainingFraction": -0.25, "resetTime": 1795867200}},
                "missing": {"quotaInfo": {}},
                "null": {"quotaInfo": null}
            }
        });
        let limit = |id: &str, label: &str, used, resets_at| UsageLimit {
            id: id.into(),
            label: label.into(),
            model: Some(id.into()),
            used,
            resets_at,
            ..Default::default()
        };
        assert_eq!(
            roster_report(&roster).unwrap(),
            AccountUsage {
                limits: vec![
                    limit(
                        "claude-sonnet-4-6",
                        "Claude Sonnet",
                        None,
                        Some(1_795_867_200_000)
                    ),
                    limit(
                        "gemini-3.8-flash-high",
                        "Gemini Flash (High)",
                        Some(0.25),
                        Some(1_795_867_200_123)
                    ),
                    limit(
                        "gemini-3.8-flash-medium",
                        "gemini-3.8-flash-medium",
                        Some(1.0),
                        None
                    ),
                ],
                ..Default::default()
            }
        );
        assert_eq!(
            roster_report(&json!({"models": {}})).unwrap(),
            AccountUsage::default()
        );
        assert!(roster_report(&json!({"models": []})).is_err());
    }
}
