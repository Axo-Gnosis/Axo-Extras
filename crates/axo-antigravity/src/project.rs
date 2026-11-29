//! Account eligibility, optional project discovery and one bounded onboarding operation.

use std::{collections::BTreeMap, time::Duration};

use axo_ai::Error;
use percent_encoding::percent_decode_str;
use reqwest::Method;
use serde::{Deserialize, Deserializer};
use serde_json::{Value, json};
use url::Url;

use crate::cloud_code::CloudCodeClient;
use crate::json::{MAX_RESPONSE_BYTES, null_default, read_json};
use crate::{ACCOUNT_TIMEOUT, PROJECT_ID};

const ONBOARD_TIMEOUT: Duration = Duration::from_secs(30);
const POLL_INTERVAL: Duration = Duration::from_secs(1);

/// `None` means the account has no project context, not that the stored field is invalid.
pub(crate) fn request_project(metadata: &BTreeMap<String, String>) -> Result<Option<&str>, Error> {
    match metadata.get(PROJECT_ID).map(String::as_str) {
        None => Ok(None),
        Some(id) if valid_project_id(id) => Ok(Some(id)),
        Some(_) => Err(Error::Auth(
            "Invalid Antigravity project in OAuth credentials; log in again".into(),
        )),
    }
}

fn valid_project_id(id: &str) -> bool {
    !id.is_empty() && !id.chars().any(|ch| ch.is_whitespace() || ch.is_control())
}

pub(crate) async fn resolve(
    cloud_code: &CloudCodeClient,
    token: &str,
) -> Result<Option<String>, Error> {
    resolve_with(token, |request| request.send(cloud_code, token)).await
}

/// The request vocabulary lets the project decision sequence run offline without overriding origins.
pub(crate) enum Request {
    Discover,
    Onboard(String),
    Poll(String),
}

impl Request {
    fn build(
        &self,
        cloud_code: &CloudCodeClient,
        token: &str,
    ) -> Result<(&'static str, reqwest::RequestBuilder), Error> {
        let metadata = || json!({"ideType": "ANTIGRAVITY"});
        Ok(match self {
            Self::Discover => (
                "loadCodeAssist",
                cloud_code
                    .request(Method::POST, "v1internal:loadCodeAssist", token)?
                    .json(&json!({"metadata": metadata()})),
            ),
            Self::Onboard(tier) => (
                "onboardUser",
                cloud_code
                    .request(Method::POST, "v1internal:onboardUser", token)?
                    .json(&json!({"tierId": tier, "metadata": metadata()})),
            ),
            Self::Poll(path) => (
                "onboarding operation",
                cloud_code.request(Method::GET, path, token)?,
            ),
        })
    }

    async fn send(self, cloud_code: &CloudCodeClient, token: &str) -> Result<Value, Error> {
        let (operation, request) = self.build(cloud_code, token)?;
        let response = request
            .timeout(ACCOUNT_TIMEOUT)
            .send()
            .await
            .map_err(|error| {
                let reason = if error.is_timeout() {
                    "timed out"
                } else {
                    "request failed"
                };
                failure(&format!("{operation}: {reason}"))
            })?;
        let status = response.status();
        let body: Option<Value> = read_json(response, MAX_RESPONSE_BYTES).await.ok();
        if !status.is_success() {
            return Err(rpc_failure(
                &format!("{operation} rejected (HTTP {})", status.as_u16()),
                body.as_ref().and_then(|body| body.get("error")),
                token,
            ));
        }
        body.ok_or_else(|| failure(&format!("{operation}: invalid response or timed out")))
    }
}

pub(crate) async fn resolve_with<Fut>(
    token: &str,
    mut fetch: impl FnMut(Request) -> Fut,
) -> Result<Option<String>, Error>
where
    Fut: Future<Output = Result<Value, Error>>,
{
    let initial = discover(fetch(Request::Discover).await?, token)?;
    if initial.project.is_some() || initial.current_tier.is_some() || initial.paid_tier.is_some() {
        initial.check_entitlement(token, None)?;
        return Ok(initial.project);
    }
    let tier = initial.onboard_tier(token)?;
    let completed = tokio::time::timeout(ONBOARD_TIMEOUT, async {
        let mut result = operation(fetch(Request::Onboard(tier.to_owned())).await?, token)?;
        if !result.done {
            let path = operation_path(result.name.as_deref())?;
            while !result.done {
                tokio::time::sleep(POLL_INTERVAL).await;
                result = operation(fetch(Request::Poll(path.clone())).await?, token)?;
            }
        }
        Ok::<_, Error>(result)
    })
    .await
    .map_err(|_| failure("onboarding timed out after 30 seconds"))??;
    if let Some(project) = completed.response.and_then(|response| response.project) {
        return Ok(Some(project));
    }
    // Completion established eligibility. Rediscovery may supply context or report a new refusal.
    let discovered = discover(fetch(Request::Discover).await?, token)?;
    discovered.check_entitlement(token, Some(tier))?;
    Ok(discovered.project)
}

fn operation_path(name: Option<&str>) -> Result<String, Error> {
    let name = name
        .filter(|name| !name.is_empty())
        .ok_or_else(|| failure("onboarding returned a pending operation without a name"))?;
    if name.len() > 1024
        || name.split('/').any(|segment| {
            segment.is_empty()
                || matches!(segment, "." | "..")
                || !segment
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || b"_-.~".contains(&byte))
        })
    {
        return Err(failure("onboarding returned an invalid operation name"));
    }
    Ok(format!("v1internal/{name}"))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Discovery {
    #[serde(
        rename = "cloudaicompanionProject",
        default,
        deserialize_with = "deserialize_project"
    )]
    project: Option<String>,
    current_tier: Option<Tier>,
    paid_tier: Option<Tier>,
    #[serde(default, deserialize_with = "null_default")]
    allowed_tiers: Vec<Tier>,
    #[serde(default, deserialize_with = "null_default")]
    ineligible_tiers: Vec<IneligibleTier>,
}

fn deserialize_project<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<String>, D::Error> {
    let id = match Value::deserialize(deserializer)? {
        Value::Object(mut fields) => fields.remove("id").unwrap_or(Value::Null),
        id => id,
    };
    match id {
        // Project.id is a proto3 string: an unset or null field has the empty default.
        Value::Null => Ok(None),
        Value::String(id) if id.is_empty() => Ok(None),
        Value::String(id) if valid_project_id(&id) => Ok(Some(id)),
        _ => Err(serde::de::Error::custom("invalid project ID")),
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Tier {
    id: Option<String>,
    // An unset or null flag is false, never proof of eligibility.
    #[serde(default, deserialize_with = "null_default")]
    is_default: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct IneligibleTier {
    tier_id: Option<String>,
    reason_code: Option<String>,
    validation_url: Option<String>,
}

impl IneligibleTier {
    fn error(&self, token: &str) -> Error {
        let reason = self.reason_code.as_deref().and_then(known_reason);
        refusal(
            "account tier is ineligible",
            reason,
            self.validation_url.as_deref(),
            token,
        )
    }

    fn rules_out(&self, tiers: &[&str]) -> bool {
        // A refusal for a different tier does not make a known eligible tier ineligible.
        tiers.is_empty()
            || self
                .tier_id
                .as_deref()
                .filter(|id| valid_tier_id(id))
                .is_none_or(|id| tiers.contains(&id))
    }
}

impl Tier {
    fn id(&self) -> Option<&str> {
        self.id.as_deref().filter(|id| valid_tier_id(id))
    }
}

fn valid_tier_id(id: &str) -> bool {
    !id.is_empty() && id.bytes().all(|byte| byte.is_ascii_graphic())
}

impl Discovery {
    fn check_entitlement(&self, token: &str, onboarded_tier: Option<&str>) -> Result<(), Error> {
        let tiers = [self.current_tier.as_ref(), self.paid_tier.as_ref()]
            .into_iter()
            .flatten()
            .filter_map(Tier::id)
            .chain(onboarded_tier)
            .collect::<Vec<_>>();
        if let Some(denial) = self
            .ineligible_tiers
            .iter()
            .find(|entry| entry.rules_out(&tiers))
        {
            return Err(denial.error(token));
        }
        Ok(())
    }

    fn onboard_tier(&self, token: &str) -> Result<&str, Error> {
        let mut defaults = self.allowed_tiers.iter().filter(|tier| tier.is_default);
        let tier = defaults.next().and_then(Tier::id);
        if let Some(tier) = tier.filter(|_| defaults.next().is_none()) {
            self.check_entitlement(token, Some(tier))?;
            return Ok(tier);
        }
        Err(self.ineligible_tiers.first().map_or_else(
            || failure("discovery did not explicitly offer a single eligible default tier"),
            |denial| denial.error(token),
        ))
    }
}

fn discover(value: Value, token: &str) -> Result<Discovery, Error> {
    if let Some(error) = value.get("error").filter(|error| !error.is_null()) {
        return Err(rpc_failure("loadCodeAssist rejected", Some(error), token));
    }
    if let Some(status) = value
        .get("projectValidationError")
        .filter(|status| !status.is_null())
    {
        // google.rpc.Status omits its code when it is OK (zero).
        let code = status
            .as_object()
            .and_then(|fields| fields.get("code").map_or(Some(0), Value::as_i64))
            .ok_or_else(|| {
                invalid_response("invalid project validation status", &value, Some(&value))
            })?;
        if code != 0 {
            return Err(rpc_failure(
                "Google rejected project validation",
                Some(status),
                token,
            ));
        }
    }
    let invalid = || invalid_response("invalid loadCodeAssist response", &value, Some(&value));
    if !value.is_object()
        || ["currentTier", "paidTier"].into_iter().any(|key| {
            value
                .get(key)
                .is_some_and(|tier| !tier.is_null() && !tier.is_object())
        })
        || ["allowedTiers", "ineligibleTiers"].into_iter().any(|key| {
            // An omitted, null and empty repeated field are all the protobuf default.
            value
                .get(key)
                .filter(|tiers| !tiers.is_null())
                .is_some_and(|tiers| {
                    tiers
                        .as_array()
                        .is_none_or(|tiers| tiers.iter().any(|tier| !tier.is_object()))
                })
        })
    {
        return Err(invalid());
    }
    let discovery = Discovery::deserialize(&value).map_err(|_| invalid())?;
    if [&discovery.current_tier, &discovery.paid_tier]
        .into_iter()
        .flatten()
        .any(|tier| tier.id().is_none())
    {
        return Err(invalid());
    }
    Ok(discovery)
}

#[derive(Deserialize)]
struct Operation {
    name: Option<String>,
    #[serde(default)]
    done: bool,
    response: Option<OnboardingResponse>,
}

#[derive(Deserialize)]
struct OnboardingResponse {
    #[serde(
        rename = "cloudaicompanionProject",
        default,
        deserialize_with = "deserialize_project"
    )]
    project: Option<String>,
}

fn operation(value: Value, token: &str) -> Result<Operation, Error> {
    if let Some(error) = value.get("error").filter(|error| !error.is_null()) {
        return Err(rpc_failure(
            "onboarding operation failed",
            Some(error),
            token,
        ));
    }
    let response = value.get("response");
    let invalid = || invalid_response("invalid onboarding operation response", &value, response);
    if !value.is_object()
        || response.is_some_and(|response| !response.is_null() && !response.is_object())
    {
        return Err(invalid());
    }
    Operation::deserialize(&value).map_err(|_| invalid())
}

// Report only fixed keys and type labels; serde errors and wire values may contain secrets.
fn invalid_response(reason: &str, root: &Value, project_parent: Option<&Value>) -> Error {
    let project = project_parent.and_then(|parent| parent.get("cloudaicompanionProject"));
    let project_field = |value: Option<&Value>| match value {
        Some(Value::String(value)) if value.trim().is_empty() => "string(blank)",
        Some(Value::String(_)) => "string(nonblank)",
        _ => json_type(value),
    };
    failure(&format!(
        "{reason} (root={}, name={}, done={}, error={}, response={}, cloudaicompanionProject={}, id={})",
        json_type(Some(root)),
        json_type(root.get("name")),
        json_type(root.get("done")),
        json_type(root.get("error")),
        json_type(root.get("response")),
        project_field(project),
        project_field(project.and_then(|project| project.get("id"))),
    ))
}

fn json_type(value: Option<&Value>) -> &'static str {
    match value {
        None => "missing",
        Some(Value::Null) => "null",
        Some(Value::Bool(_)) => "boolean",
        Some(Value::Number(_)) => "number",
        Some(Value::String(_)) => "string",
        Some(Value::Array(_)) => "array",
        Some(Value::Object(_)) => "object",
    }
}

fn rpc_failure(context: &str, error: Option<&Value>, token: &str) -> Error {
    let detail = error.and_then(|error| rpc_detail_reason(error, known_reason));
    let reason = detail.map(|(reason, _)| reason).or_else(|| {
        error
            .and_then(|error| error.get("status")?.as_str())
            .and_then(known_reason)
    });
    let link = detail
        .filter(|(_, detail)| detail["reason"] == "VALIDATION_REQUIRED")
        .and_then(|(_, detail)| detail["metadata"]["validation_url"].as_str());
    refusal(context, reason, link, token)
}

/// Select a recognized detail, giving account validation priority over other reasons.
pub(crate) fn rpc_detail_reason(
    error: &Value,
    known_reason: impl Fn(&str) -> Option<&'static str>,
) -> Option<(&'static str, &Value)> {
    let mut result = None;
    for detail in error.get("details")?.as_array()? {
        if let Some(code) = detail["reason"].as_str()
            && let Some(reason) = known_reason(code)
        {
            result = Some((reason, detail));
            if code == "VALIDATION_REQUIRED" {
                break;
            }
        }
    }
    result
}

// Do not display arbitrary RPC reason strings, descriptions, or payloads.
fn known_reason(code: &str) -> Option<&'static str> {
    Some(match code {
        "VALIDATION_REQUIRED" => "Google account validation required",
        "TOS_VIOLATION" => "Google denied access under its terms of service",
        "INELIGIBLE" | "INELIGIBLE_ACCOUNT" | "ENTITLEMENT_REQUIRED" => {
            "account is not entitled to Antigravity"
        }
        "UNSUPPORTED_LOCATION" => "Antigravity is not supported in this location",
        "RESTRICTED_AGE" => "account does not meet Antigravity's age requirements",
        "PERMISSION_DENIED" => "permission denied",
        "UNAUTHENTICATED" => "authentication rejected",
        "RESOURCE_EXHAUSTED" => "quota or rate limit reached",
        _ => return None,
    })
}

fn refusal(context: &str, reason: Option<&str>, link: Option<&str>, token: &str) -> Error {
    let reason = reason.map_or_else(String::new, |reason| format!(": {reason}"));
    let link = link
        .and_then(|link| validation_url(link, token))
        .map_or_else(String::new, |url| format!(". Verify your account at {url}"));
    failure(&format!("{context}{reason}{link}"))
}

fn validation_url(input: &str, token: &str) -> Option<Url> {
    if input.len() > 2048 || !input.bytes().all(|byte| byte.is_ascii_graphic()) {
        return None;
    }
    let url = Url::parse(input).ok()?;
    (url.scheme() == "https"
        && url.port().is_none()
        && url.username().is_empty()
        && url.password().is_none()
        && url.fragment().is_none()
        && !url.as_str().contains(token)
        && !percent_decode_str(url.as_str())
            .decode_utf8_lossy()
            .contains(token)
        && !url
            .query_pairs()
            .any(|(key, value)| key.contains(token) || value.contains(token))
        && matches!(
            url.host_str(),
            Some(
                "accounts.google.com"
                    | "myaccount.google.com"
                    | "antigravity.google"
                    | "support.google.com"
                    | "cloud.google.com"
                    | "console.cloud.google.com"
            )
        ))
    .then_some(url)
}

fn failure(reason: &str) -> Error {
    Error::Auth(format!("Antigravity project: {reason}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cloud_code::CLOUD_CODE_ORIGIN;
    use crate::tests::{assert_cloud_code_headers, cloud_code};
    use std::future::ready;

    #[tokio::test]
    async fn discovery_does_not_fabricate_project_or_change_tier() {
        for (project, expected) in [
            (Some(json!("real-project")), Some("real-project")),
            (Some(json!({"id": "real-project"})), Some("real-project")),
            (Some(json!("")), None),
            (Some(json!(null)), None),
            (Some(json!({})), None),
            (Some(json!({"id": null})), None),
            (Some(json!({"id": ""})), None),
            (None, None),
        ] {
            let mut calls = 0;
            let resolved = resolve_with("token", |request| {
                assert!(matches!(request, Request::Discover));
                calls += 1;
                let mut payload = json!({
                    "paidTier": {"id": "paid"},
                    "projectValidationError": {"code": 0},
                    "allowedTiers": [{"id": "must-not-onboard", "isDefault": true}],
                    "ineligibleTiers": [{"tierId": "different-tier"}]
                });
                if let Some(project) = &project {
                    payload["cloudaicompanionProject"] = project.clone();
                }
                ready(Ok(payload))
            })
            .await
            .unwrap();
            assert_eq!(resolved.as_deref(), expected);
            assert_eq!(calls, 1);
        }
        for (payload, expected) in [
            (
                json!({"currentTier": {}, "allowedTiers": [{"id": "fake-fallback", "isDefault": true}]}),
                "invalid loadCodeAssist response",
            ),
            (
                json!({"currentTier": {"id": "provisioned"}, "ineligibleTiers": [{"tierId": "provisioned"}]}),
                "ineligible",
            ),
            (
                json!({"paidTier": {"id": "paid"}, "ineligibleTiers": [{"tierId": " "}]}),
                "ineligible",
            ),
            (
                json!({"currentTier": {"id": "provisioned"}, "cloudaicompanionProject": {"id": 17}}),
                "invalid loadCodeAssist response",
            ),
            (
                json!({"allowedTiers": [["not-a-tier-object", true]]}),
                "invalid loadCodeAssist response",
            ),
            (
                json!({"projectId": "noncanonical-project", "allowedTiers": [{"id": "implicit"}]}),
                "explicitly offer",
            ),
            (
                json!({"allowedTiers": [{"id": "chosen", "isDefault": true}], "ineligibleTiers": [{"tierId": "chosen", "reasonMessage": "private reason"}]}),
                "ineligible",
            ),
        ] {
            let error = resolve_with("token", |request| {
                assert!(matches!(request, Request::Discover));
                ready(Ok(payload.clone()))
            })
            .await
            .unwrap_err()
            .to_string();
            assert!(error.contains(expected), "{error}");
            assert!(!error.contains("private reason"));
        }
    }

    #[tokio::test]
    async fn omitted_null_and_empty_tier_lists_mean_the_same_and_never_onboard() {
        async fn discover_only(payload: Value) -> Result<Option<String>, Error> {
            resolve_with("token", |request| {
                assert!(matches!(request, Request::Discover), "must not onboard");
                ready(Ok(payload.clone()))
            })
            .await
        }
        let with_lists = |mut payload: Value, lists: &Option<Value>| {
            if let Some(lists) = lists {
                payload["allowedTiers"] = lists.clone();
                payload["ineligibleTiers"] = lists.clone();
            }
            payload
        };
        for lists in [None, Some(json!(null)), Some(json!([]))] {
            let provisioned =
                json!({"currentTier": {"id": "provisioned"}, "cloudaicompanionProject": "project"});
            let resolved = discover_only(with_lists(provisioned, &lists))
                .await
                .unwrap();
            assert_eq!(resolved.as_deref(), Some("project"));
            let error = discover_only(with_lists(json!({}), &lists))
                .await
                .unwrap_err()
                .to_string();
            assert!(error.contains("explicitly offer"), "{error}");
        }
        for (payload, expected) in [
            (
                json!({"allowedTiers": [{"id": "offered", "isDefault": null}]}),
                "explicitly offer",
            ),
            (
                json!({"allowedTiers": null, "ineligibleTiers": [{"tierId": "offered", "reasonCode": "INELIGIBLE_ACCOUNT"}]}),
                "not entitled",
            ),
            (
                json!({"allowedTiers": [{"id": "offered", "isDefault": "true"}]}),
                "invalid loadCodeAssist response",
            ),
            (
                json!({"allowedTiers": {}}),
                "invalid loadCodeAssist response",
            ),
            (
                json!({"ineligibleTiers": "none"}),
                "invalid loadCodeAssist response",
            ),
            (
                json!({"allowedTiers": [null]}),
                "invalid loadCodeAssist response",
            ),
            (
                json!({"paidTier": {"id": null}, "allowedTiers": null}),
                "invalid loadCodeAssist response",
            ),
        ] {
            let error = discover_only(payload).await.unwrap_err().to_string();
            assert!(error.contains(expected), "{error}");
        }
    }

    #[tokio::test]
    async fn project_validation_refusal_stops_before_using_a_project_or_onboarding() {
        for project in [json!(null), json!("denied-project")] {
            let mut calls = 0;
            let error = resolve_with("token", |request| {
                assert!(matches!(request, Request::Discover));
                calls += 1;
                let mut payload = default_tier();
                payload["cloudaicompanionProject"] = project.clone();
                payload["projectValidationError"] = json!({
                    "code": 7,
                    "message": "private details: token",
                    "details": [{"reason": "VALIDATION_REQUIRED"}]
                });
                ready(Ok(payload))
            })
            .await
            .unwrap_err()
            .to_string();
            assert!(error.contains("account validation required"), "{error}");
            assert!(!error.contains("private details") && !error.contains("token"));
            assert_eq!(calls, 1);
        }
    }

    #[tokio::test]
    async fn onboarding_accepts_the_completed_project_without_rediscovery() {
        for (poll, project) in [
            (false, json!("onboarded")),
            (true, json!({"id": "onboarded"})),
        ] {
            let completed = json!({"done": true, "response": {"cloudaicompanionProject": project}});
            let mut calls = 0;
            let result = resolve_with("token", |request| {
                calls += 1;
                ready(Ok(match (calls, request) {
                    (1, Request::Discover) => default_tier(),
                    (2, Request::Onboard(tier)) if tier == "offered" => {
                        if poll {
                            json!({"name": "operations/onboard-1", "response": {"cloudaicompanionProject": "not-completed"}})
                        } else {
                            completed.clone()
                        }
                    }
                    (3, Request::Poll(_)) if poll => completed.clone(),
                    (_, Request::Discover) => json!({"currentTier": {"id": "offered"}}),
                    _ => panic!("unexpected extra request"),
                }))
            })
            .await
            .unwrap();
            assert_eq!(result.as_deref(), Some("onboarded"));
            assert_eq!(calls, if poll { 3 } else { 2 });
        }
    }

    #[tokio::test]
    async fn onboarding_uses_one_explicit_default_polls_and_rediscovers_if_no_project() {
        let cloud_code = cloud_code();
        let mut calls = 0;
        let result = resolve_with("token", |request| {
            let (_, built) = request.build(&cloud_code, "token").unwrap();
            let built = built.build().unwrap();
            assert_cloud_code_headers(&built, "token");
            calls += 1;
            ready(Ok(match calls - 1 {
                call @ (0 | 3) => {
                    assert_eq!(built.method(), reqwest::Method::POST);
                    assert_eq!(
                        built.url().as_str(),
                        format!("{CLOUD_CODE_ORIGIN}/v1internal:loadCodeAssist")
                    );
                    if call == 0 {
                        default_tier()
                    } else {
                        json!({"cloudaicompanionProject": {"id": "rediscovered"}})
                    }
                }
                1 => {
                    assert_eq!(built.method(), reqwest::Method::POST);
                    assert_eq!(
                        built.url().as_str(),
                        format!("{CLOUD_CODE_ORIGIN}/v1internal:onboardUser")
                    );
                    let body: Value =
                        serde_json::from_slice(built.body().unwrap().as_bytes().unwrap()).unwrap();
                    assert_eq!(
                        body,
                        json!({"tierId": "offered", "metadata": {"ideType": "ANTIGRAVITY"}})
                    );
                    json!({"name": "operations/onboard-1"})
                }
                2 => {
                    assert_eq!(built.method(), reqwest::Method::GET);
                    assert_eq!(
                        built.url().as_str(),
                        format!("{CLOUD_CODE_ORIGIN}/v1internal/operations/onboard-1")
                    );
                    json!({"done": true, "response": {"cloudaicompanionProject": {}}})
                }
                _ => panic!("unexpected extra request"),
            }))
        })
        .await
        .unwrap();
        assert_eq!(result.as_deref(), Some("rediscovered"));
        assert_eq!(calls, 4);
    }

    #[test]
    fn omitted_and_default_protobuf_project_ids_mean_no_onboarding_project() {
        for response in [
            json!({}),
            json!({"cloudaicompanionProject": null}),
            json!({"cloudaicompanionProject": {}}),
            json!({"cloudaicompanionProject": {"id": null}}),
            json!({"cloudaicompanionProject": {"id": ""}}),
        ] {
            let result = operation(json!({"done": true, "response": response}), "token").unwrap();
            assert!(result.done);
            assert!(result.response.unwrap().project.is_none());
        }
    }

    #[test]
    fn malformed_project_responses_only_report_fixed_structure() {
        let error = operation(
            json!({
                "name": "operations/private-op",
                "done": true,
                "response": {
                    "cloudaicompanionProject": {"id": ["private-project"]},
                    "private-key": "https://example.test/private-token"
                }
            }),
            "private-token",
        )
        .err()
        .unwrap()
        .to_string();
        assert!(error.ends_with("invalid onboarding operation response (root=object, name=string, done=boolean, error=missing, response=object, cloudaicompanionProject=object, id=array)"), "{error}");
        assert!(!error.contains("private-"), "{error}");

        let error = discover(
            json!({"cloudaicompanionProject": {"id": "private project"}}),
            "private-token",
        )
        .err()
        .unwrap()
        .to_string();
        assert!(error.ends_with("invalid loadCodeAssist response (root=object, name=missing, done=missing, error=missing, response=missing, cloudaicompanionProject=object, id=string(nonblank))"), "{error}");
        assert!(!error.contains("private"), "{error}");
    }

    #[tokio::test]
    async fn refused_or_unpollable_onboarding_stops_after_the_post() {
        for (payload, reason) in [
            (
                json!({"name": "operations/would-poll", "done": true, "error": {"status": "PERMISSION_DENIED", "message": "private details"}, "response": {}}),
                "permission denied",
            ),
            (json!({"done": false}), "without a name"),
            (
                json!({"done": true, "response": {"cloudaicompanionProject": {"id": []}}}),
                "invalid onboarding operation response",
            ),
            (
                json!({"done": true, "response": []}),
                "invalid onboarding operation response",
            ),
            (
                json!({"name": "//bad.test/leak-token"}),
                "invalid operation name",
            ),
            (
                json!({"name": "operations/../other"}),
                "invalid operation name",
            ),
            (
                json!({"name": "operations/%2E%2E/other"}),
                "invalid operation name",
            ),
        ] {
            let mut calls = 0;
            let error = resolve_with("token", |request| {
                calls += 1;
                ready(match (calls - 1, request) {
                    (0, Request::Discover) => Ok(default_tier()),
                    (1, Request::Onboard(tier)) if tier == "offered" => Ok(payload.clone()),
                    _ => panic!("refused attempt tried to poll or change tiers"),
                })
            })
            .await
            .unwrap_err()
            .to_string();
            assert!(error.contains(reason), "{error}");
            assert!(!error.contains("private details") && !error.contains("leak-token"));
            assert_eq!(calls, 2);
        }
    }

    #[tokio::test]
    async fn projectless_rediscovery_keeps_validation_and_entitlement_failures() {
        for (rediscovered, reason) in [
            (
                json!({"projectValidationError": {"code": 7}}),
                "rejected project validation",
            ),
            (
                json!({"ineligibleTiers": [{"tierId": "offered"}]}),
                "ineligible",
            ),
            (
                json!({"currentTier": {"id": "other-tier"}, "ineligibleTiers": [{"tierId": "offered"}]}),
                "ineligible",
            ),
            (json!([]), "invalid loadCodeAssist response"),
        ] {
            let mut calls = 0;
            let error = resolve_with("token", |request| {
                calls += 1;
                ready(Ok(match (calls, request) {
                    (1, Request::Discover) => default_tier(),
                    (2, Request::Onboard(tier)) if tier == "offered" => json!({"done": true}),
                    (3, Request::Discover) => rediscovered.clone(),
                    _ => panic!("unexpected request"),
                }))
            })
            .await
            .unwrap_err()
            .to_string();
            assert_eq!(calls, 3);
            assert!(error.contains(reason), "{error}");
        }
    }

    #[test]
    fn validation_refusals_only_offer_safe_google_links() {
        for (link, accepted) in [
            (
                "https://accounts.google.com/signin/continue?flow=verify",
                true,
            ),
            (
                "https://accounts.google.com/signin/continue?flow=%73ecret",
                false,
            ),
            (
                "https://accounts.google.com/signin/%73ecret?flow=verify",
                false,
            ),
            (
                "https://accounts.google.com/signin/continue#%73ecret",
                false,
            ),
            ("https://accounts.google.com.evil.test/continue", false),
            ("https://accounts.google.com@evil.test/continue", false),
            ("https://user:pass@accounts.google.com/continue", false),
            ("http://accounts.google.com/continue", false),
        ] {
            let error = rpc_failure(
                "loadCodeAssist rejected (HTTP 403)",
                Some(&json!({
                    "message": "private details", "details": [{
                        "reason": "VALIDATION_REQUIRED", "metadata": {"validation_url": link}
                    }]
                })),
                "secret",
            )
            .to_string();
            assert!(error.contains("HTTP 403") && error.contains("account validation required"));
            assert_eq!(error.contains("https://"), accepted);
            assert!(!error.contains("private details") && !error.contains("secret"));
        }
    }

    fn default_tier() -> Value {
        json!({"allowedTiers": [{"id": "other-tier"}, {"id": "offered", "isDefault": true}]})
    }
}
