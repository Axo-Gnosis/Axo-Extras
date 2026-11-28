//! One fixed-origin Cloud Code exchange per attempt. axo owns retries and SSE decoding.

use async_trait::async_trait;
use axo_ai::{
    Error, Model, ProviderRequest, ProviderResponse, ProviderTransport, RequestContext,
    ThinkingLevel,
};
use reqwest::Method;
use reqwest::header::{ACCEPT, HeaderMap};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::cloud_code::CloudCodeClient;
use crate::project::request_project;
use crate::wire::WireProfile;
use crate::{login_required, tools};

#[async_trait]
impl ProviderTransport for CloudCodeClient {
    async fn send(
        &self,
        model: &Model,
        request: &ProviderRequest,
        context: &RequestContext,
    ) -> Result<ProviderResponse, Error> {
        let request = prepare_request(self, model, request, context)?;
        Ok(stream_response(self.execute(request).await?))
    }
}

pub(crate) fn prepare_request(
    cloud_code: &CloudCodeClient,
    model: &Model,
    request: &ProviderRequest,
    context: &RequestContext,
) -> Result<reqwest::Request, Error> {
    // The Gemini adapter carries its resolved token as x-goog-api-key. Use it only
    // to build the bearer; no adapter URL or arbitrary header survives this boundary.
    let token = request
        .headers
        .get("x-goog-api-key")
        .ok_or_else(login_required)?;
    let token = token
        .to_str()
        .map_err(|_| Error::Auth("Invalid Antigravity access token".into()))?;
    let request_id = format!("agent-{:032x}", rand::random::<u128>());
    Ok(cloud_code
        .request(
            Method::POST,
            "v1internal:streamGenerateContent?alt=sse",
            token,
        )?
        .header(ACCEPT, "text/event-stream")
        .json(&encode_request(model, request, context, &request_id)?)
        .build()?)
}

/// Encode a Google adapter request as a Cloud Code inference envelope.
///
/// Pass the request built by axo's Google adapter, which pairs tool responses by
/// local ID and emits them in call order. The caller supplies the correlation ID.
/// The context supplies the normalized thinking selection, optional project, and
/// session. A model without a provider profile uses its own ID and output limit.
/// This function does not read authentication headers or perform I/O.
pub fn encode_request(
    model: &Model,
    request: &ProviderRequest,
    context: &RequestContext,
    request_id: &str,
) -> Result<Value, Error> {
    let project = request_project(&context.credential_metadata)?;
    let profile = WireProfile::from_model(model)?;
    let variant = profile.select(context.thinking)?;
    let mut body = request.body.clone();
    let invalid = || Error::Config("Invalid Google adapter request for Antigravity".into());
    let inner = body.as_object_mut().ok_or_else(invalid)?;
    if let Some(session_id) = &context.session_id {
        // Cloud Code uses a negative decimal string; derive it from the real axo session.
        let hash = Sha256::digest(session_id.as_bytes());
        let prefix = u64::from_be_bytes(hash[..8].try_into().expect("eight digest bytes"));
        inner.insert(
            "sessionId".into(),
            json!(format!("-{}", prefix & (i64::MAX as u64))),
        );
    } else {
        inner.remove("sessionId");
    }
    if let Some(system) = inner.get_mut("systemInstruction") {
        system
            .as_object_mut()
            .ok_or_else(invalid)?
            .insert("role".into(), json!("user"));
    }
    tools::strip_call_ids(
        inner
            .get_mut("contents")
            .and_then(Value::as_array_mut)
            .ok_or_else(invalid)?,
    )?;
    tools::prepare(inner)?;
    if variant.model_enum.is_some() || inner.contains_key("labels") {
        let labels = inner
            .entry("labels")
            .or_insert_with(|| json!({}))
            .as_object_mut()
            .ok_or_else(invalid)?;
        if let Some(model_enum) = &variant.model_enum {
            labels.insert("model_enum".into(), json!(model_enum));
        } else {
            labels.remove("model_enum");
        }
    }
    let config = inner
        .entry("generationConfig")
        .or_insert_with(|| json!({}))
        .as_object_mut()
        .ok_or_else(invalid)?;
    let output_cap = model.max_tokens.min(variant.max_output_tokens);
    let max_output = match config.get("maxOutputTokens") {
        Some(value) => value.as_u64().ok_or_else(invalid)?.min(output_cap),
        None => output_cap,
    };
    config.insert("maxOutputTokens".into(), json!(max_output));
    if context.thinking != ThinkingLevel::Off {
        let include_thoughts = config
            .get("thinkingConfig")
            .and_then(|thinking| thinking.get("includeThoughts"))
            .and_then(Value::as_bool)
            .unwrap_or(true);
        let thinking = if let Some(level) = variant.thinking_level {
            Some(json!({ "includeThoughts": include_thoughts, "thinkingLevel": level }))
        } else {
            variant.thinking_budget.map(
                |budget| json!({ "includeThoughts": include_thoughts, "thinkingBudget": budget }),
            )
        };
        if let Some(thinking) = thinking {
            config.insert("thinkingConfig".into(), thinking);
        }
    }
    let mut envelope = json!({
        "model": variant.id,
        "request": body,
        "userAgent": "antigravity",
        "requestType": "agent",
        "requestId": request_id,
    });
    if let Some(project) = project {
        envelope["project"] = json!(project);
    }
    Ok(envelope)
}

pub(crate) fn stream_response(response: reqwest::Response) -> ProviderResponse {
    let status = response.status().as_u16();
    let mut headers = HeaderMap::new();
    for name in ["x-should-retry", "retry-after-ms", "retry-after"] {
        if let Some(value) = response.headers().get(name) {
            headers.insert(name, value.clone());
        }
    }
    // Core would buffer the entire unsuccessful body and may echo it. The status and
    // retry headers are enough for dispatch; successful SSE stays unbuffered.
    let body = if response.status().is_success() {
        ProviderResponse::from(response).body
    } else {
        Box::pin(futures::stream::empty())
    };
    ProviderResponse {
        status,
        headers,
        body,
    }
}
