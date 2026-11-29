use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use axo_ai::testing::{http_header_values, serve_http};
use axo_ai::{
    AssistantEvent, AssistantMessage, Credential, CredentialStore, Error, FileCredentialStore,
    InputKind, Message, Model, Models, ModelsConfig, ModelsOptions, ModelsRequest, ProviderModels,
    ProviderRequest, ProviderResponse, ProviderTransport, RequestContext, SimpleStreamOptions,
    StopReason, Streamer, SystemMessage, TextBlock, ThinkingLevel, ToolChoice, ToolResultMessage,
    ToolSpec, Transcript, UserBlock, UserMessage, now_ms,
};
use futures::StreamExt;
use reqwest::header::{ACCEPT_ENCODING, AUTHORIZATION, CONTENT_TYPE, USER_AGENT};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

use crate::catalog::parse_roster;
use crate::cloud_code::{CLOUD_CODE_ORIGIN, CloudCodeClient};
use crate::models::list_request;
use crate::transport::{prepare_request, stream_response};
use crate::{CliClientIdentity, DesktopOAuthClient, PROJECT_ID, PROVIDER, http_client, provider};

const OWNER: &str = "contract-test";
const ACCESS: &str = "synthetic-access";
const WIRE_ID: &str = "acct/wire-xhigh";
const GROUP_ID: &str = "acct/group";
const LOW_SKU: &str = "acct/group-low";
const HIGH_SKU: &str = "acct/group-high";
const WITH_OFF_GROUP_ID: &str = "acct/group-with-off";
const OFF_SKU: &str = "acct/group-with-off-off";

fn roster() -> Value {
    json!({"models": {
        WIRE_ID: { "displayName": "Account SKU", "model": "MODEL_OPAQUE", "maxTokens": 41000,
            "maxOutputTokens": 24000, "thinkingLevel": 100, "supportsImages": true },
        "acct/wire-budget": { "model": "MODEL_OPAQUE", "maxTokens": 41000,
            "maxOutputTokens": 800, "thinkingBudget": 320 },
        "disabled": { "disabled": true },
        "internal": { "isInternal": true },
        "image-only": null,
        "bad": { "maxTokens": 100, "maxOutputTokens": 0 },
    }, "imageGenerationModelIds": ["image-only"],
       "agentModelSorts": [{"groups": [{"modelIds": [WIRE_ID, "acct/wire-budget", "disabled", "internal", "image-only", "bad"]}]}]})
}

fn grouped_roster() -> Value {
    json!({
        "models": {
            LOW_SKU: {"model": "MODEL_LOW", "maxTokens": 40000,
                "maxOutputTokens": 800, "thinkingBudget": 7777},
            HIGH_SKU: {"model": "MODEL_HIGH", "maxTokens": 41000,
                "maxOutputTokens": 24000, "thinkingLevel": 3},
            OFF_SKU: {"model": "MODEL_OFF", "maxTokens": 41000,
                "maxOutputTokens": 800, "thinkingBudget": 0},
        },
        "groupedModels": {
            GROUP_ID: {
                "displayName": "Account Group",
                "defaultThinkingSuffix": "low",
                "supportedThinkingLevels": [
                    {"thinkingSuffix": "low", "thinkingDisplayName": "Low"},
                    {"thinkingSuffix": "high", "thinkingDisplayName": "High"},
                ],
            },
            WITH_OFF_GROUP_ID: {"supportedThinkingLevels": [{"thinkingSuffix": "off"}]},
        },
        "agentModelSorts": [{"groups": [{"modelIds": [GROUP_ID, WITH_OFF_GROUP_ID]}]}],
    })
}

fn registration() -> DesktopOAuthClient {
    DesktopOAuthClient::new(
        "synthetic-client".into(),
        Some("synthetic-secret".into()),
        vec!["scope".into()],
    )
    .unwrap()
}

pub(crate) fn identity() -> CliClientIdentity {
    CliClientIdentity::new("2.3.4-rc.1+test".into(), 98765).unwrap()
}

pub(crate) fn cloud_code() -> CloudCodeClient {
    CloudCodeClient::new(http_client(reqwest::Client::builder()).unwrap(), identity())
}

pub(crate) fn assert_cloud_code_headers(request: &reqwest::Request, access: &str) {
    // gdd 0.3.0 constants.ts and protocol.ts define the shared Cloud Code identity.
    let os = if cfg!(target_os = "macos") {
        "darwin"
    } else {
        std::env::consts::OS
    };
    let arch = if cfg!(target_arch = "x86_64") {
        "amd64"
    } else {
        "arm64"
    };
    let headers = request.headers();
    assert_eq!(
        headers[USER_AGENT],
        format!(
            "antigravity/cli/2.3.4-rc.1+test (aidev_client; os_type={os}; arch={arch}; cl=98765; auth_method=consumer)"
        )
    );
    assert_eq!(headers[AUTHORIZATION], format!("Bearer {access}"));
    assert!(headers[AUTHORIZATION].is_sensitive());
    assert_eq!(headers[ACCEPT_ENCODING], "gzip");
    if request.method() == reqwest::Method::POST {
        assert_eq!(headers[CONTENT_TYPE], "application/json");
    }
}

#[test]
fn cli_identity_rejects_unsafe_versions_and_zero_changelist() {
    for version in [
        "",
        "release",
        "1/2",
        "1;2",
        "1 é",
        "1\r\nuser-agent: bad",
        &"1".repeat(65),
    ] {
        assert!(matches!(
            CliClientIdentity::new(version.into(), 1),
            Err(Error::Config(_))
        ));
    }
    assert!(matches!(
        CliClientIdentity::new("1.2.3".into(), 0),
        Err(Error::Config(_))
    ));
}

fn body(request: &reqwest::Request) -> Value {
    serde_json::from_slice(request.body().unwrap().as_bytes().unwrap()).unwrap()
}

#[test]
fn inference_derives_wire_session_id_only_from_the_context() {
    let model = parse_roster(roster()).unwrap().pop().unwrap();
    let request = ProviderRequest {
        url: String::new(),
        headers: Default::default(),
        body: json!({"contents": [], "sessionId": "ignored"}),
    };
    let context = RequestContext {
        session_id: Some("axo-session-one".into()),
        ..Default::default()
    };
    // OMP last direct (5215b23) encodes the first eight SHA-256 bytes as a negative int63.
    for request_id in ["first", "retry"] {
        let envelope = crate::encode_request(&model, &request, &context, request_id).unwrap();
        assert_eq!(envelope["request"]["sessionId"], "-4756546023500790828");
    }
    let envelope =
        crate::encode_request(&model, &request, &RequestContext::default(), "none").unwrap();
    assert!(envelope["request"].get("sessionId").is_none());
}

#[test]
fn roster_preserves_real_skus_and_distinguishes_invalid_from_empty() {
    for invalid in [
        json!({}),
        json!({"models": [], "agentModelSorts": []}),
        json!({"models": {"broken": {}},
            "agentModelSorts": [{"groups": [{"modelIds": ["broken"]}]}]}),
    ] {
        assert!(parse_roster(invalid).is_err());
    }
    assert!(
        parse_roster(json!({"models": {}, "agentModelSorts": []}))
            .unwrap()
            .is_empty()
    );
    let models = parse_roster(roster()).unwrap();
    assert_eq!(
        models
            .iter()
            .map(|model| model.id.as_str())
            .collect::<Vec<_>>(),
        ["acct/wire-budget", WIRE_ID]
    );
    assert_eq!(models[0].name, "acct/wire-budget");
    assert_eq!(models[1].input, [InputKind::Text, InputKind::Image]);
    assert_eq!(
        models[1].provider_options,
        Some(json!({"kind": "single", "variant": {
            "id": WIRE_ID, "modelEnum": "MODEL_OPAQUE", "thinkingLevel": "xhigh",
            "maxOutputTokens": 24000,
        }}))
    );
    assert_eq!(
        axo_ai::thinking::supported_levels(&models[1]),
        [ThinkingLevel::Off, ThinkingLevel::XHigh]
    );
    assert!(!format!("{:?}", registration()).contains("synthetic"));
    let request = ProviderRequest {
        url: String::new(),
        headers: Default::default(),
        body: json!({"contents": [], "generationConfig": {"thinkingConfig": {"thinkingBudget": 0}}}),
    };
    for (model, level, thinking) in [
        (
            &models[0],
            ThinkingLevel::Medium,
            json!({"thinkingBudget": 320, "includeThoughts": true}),
        ),
        (
            &models[1],
            ThinkingLevel::XHigh,
            json!({"thinkingLevel": "xhigh", "includeThoughts": true}),
        ),
        (&models[1], ThinkingLevel::Off, json!({"thinkingBudget": 0})),
    ] {
        let context = RequestContext {
            thinking: level,
            ..Default::default()
        };
        let envelope = crate::encode_request(model, &request, &context, "test-id").unwrap();
        assert_eq!(envelope["model"], model.id);
        assert_eq!(
            envelope["request"]["generationConfig"]["thinkingConfig"],
            thinking
        );
    }
}

#[test]
fn encoder_accepts_an_ordinary_model_but_rejects_invalid_persisted_profiles() {
    let mut model = parse_roster(roster()).unwrap().pop().unwrap();
    model.id = "ordinary-model".into();
    model.provider_options = None;
    let request = ProviderRequest {
        url: String::new(),
        headers: Default::default(),
        body: json!({"contents": [], "generationConfig": {"maxOutputTokens": 99999,
            "thinkingConfig": {"includeThoughts": false, "thinkingBudget": 456}}}),
    };
    let context = RequestContext {
        thinking: ThinkingLevel::Low,
        ..Default::default()
    };
    let envelope = crate::encode_request(&model, &request, &context, "test-id").unwrap();
    assert_eq!(envelope["model"], model.id);
    assert!(envelope["request"].get("labels").is_none());
    assert_eq!(
        envelope["request"]["generationConfig"],
        json!({"maxOutputTokens": model.max_tokens,
        "thinkingConfig": {"includeThoughts": false, "thinkingBudget": 456}})
    );

    for invalid in [
        Model {
            id: " ".into(),
            ..model.clone()
        },
        Model {
            max_tokens: 0,
            ..model.clone()
        },
        Model {
            provider_options: Some(json!({"modelEnum": "MODEL_OLD"})),
            ..model.clone()
        },
        Model {
            provider_options: Some(
                json!({"kind": "single", "variant": {"id": "model", "maxOutputTokens": 0}}),
            ),
            ..model
        },
    ] {
        let error = crate::encode_request(&invalid, &request, &context, "test-id").unwrap_err();
        assert!(
            matches!(error, Error::Config(message) if message.contains("refresh the model list"))
        );
    }
}

#[test]
fn grouped_routing_uses_context_and_caps_output_without_guessing_a_sku() {
    let mut raw = grouped_roster();
    raw["models"][LOW_SKU]
        .as_object_mut()
        .unwrap()
        .remove("model");
    let mut model = parse_roster(raw)
        .unwrap()
        .into_iter()
        .find(|model| model.id == GROUP_ID)
        .unwrap();
    // Simulate a host raising the group-wide ceiling: the selected SKU still sets its own cap.
    model.max_tokens = 1000;
    let request = ProviderRequest {
        url: String::new(),
        headers: Default::default(),
        body: json!({"contents": [], "labels": {"model_enum": "STALE", "other": "keep"},
            "generationConfig": {
                "maxOutputTokens": 20000,
                "thinkingConfig": {"includeThoughts": false, "thinkingLevel": "HIGH"},
            },
        }),
    };
    for (level, sku, cap, labels, thinking) in [
        (
            ThinkingLevel::Low,
            LOW_SKU,
            800,
            json!({"other": "keep"}),
            json!({"includeThoughts": false, "thinkingBudget": 7777}),
        ),
        (
            ThinkingLevel::High,
            HIGH_SKU,
            1000,
            json!({"model_enum": "MODEL_HIGH", "other": "keep"}),
            json!({"includeThoughts": false, "thinkingLevel": "HIGH"}),
        ),
    ] {
        let context = RequestContext {
            thinking: level,
            ..Default::default()
        };
        let envelope = crate::encode_request(&model, &request, &context, "test-id").unwrap();
        assert_eq!(envelope["model"], sku);
        assert_eq!(envelope["request"]["labels"], labels);
        assert_eq!(
            envelope["request"]["generationConfig"],
            json!({
                "maxOutputTokens": cap, "thinkingConfig": thinking,
            })
        );
    }
    let context = RequestContext {
        thinking: ThinkingLevel::Medium,
        ..Default::default()
    };
    let Err(Error::Config(error)) = crate::encode_request(&model, &request, &context, "test-id")
    else {
        panic!("expected a missing SKU configuration error");
    };
    assert!(
        error.contains("no advertised SKU for thinking level medium"),
        "{error}"
    );

    // An Off SKU runs with a zero budget even when a rewrite asked for thinking.
    let with_off = parse_roster(grouped_roster())
        .unwrap()
        .into_iter()
        .find(|model| model.id == WITH_OFF_GROUP_ID)
        .unwrap();
    let context = RequestContext {
        thinking: ThinkingLevel::Off,
        ..Default::default()
    };
    for (rewritten, expected) in [
        (
            json!({"includeThoughts": false, "thinkingBudget": 4096}),
            json!({"includeThoughts": false, "thinkingBudget": 0}),
        ),
        (
            json!({"thinkingLevel": "HIGH"}),
            json!({"thinkingBudget": 0}),
        ),
    ] {
        let request = ProviderRequest {
            url: String::new(),
            headers: Default::default(),
            body: json!({"contents": [], "generationConfig": {"thinkingConfig": rewritten}}),
        };
        let envelope = crate::encode_request(&with_off, &request, &context, "test-id").unwrap();
        assert_eq!(envelope["model"], OFF_SKU);
        assert_eq!(
            envelope["request"]["generationConfig"]["thinkingConfig"],
            expected
        );
    }
}

#[test]
fn malformed_roster_diagnostics_only_report_fixed_shapes_and_counts() {
    let root_error = parse_roster(json!({
        "models": ["canary-model-id"],
        "agentModelSorts": [],
        "imageGenerationModelIds": {"canary-key": "canary-value"},
        "canary-root-key": "canary-root-value"
    }))
    .unwrap_err()
    .to_string();
    assert_eq!(
        root_error,
        "Antigravity returned a malformed model list (invalid models)"
    );

    let row_error = parse_roster(json!({
        "models": {
            "canary-a": {
                "maxTokens": -13, "maxOutputTokens": 0,
                "thinkingLevel": "canary-level", "thinkingBudget": 9.5,
                "model": "canary-model", "displayName": "canary-name",
                "supportsImages": null, "supportsThinking": true,
                "canary-row-key": "canary-row-value"
            },
            "canary-b": {"disabled": "canary-invalid-flag"},
            "canary-c": {"disabled": true, "isInternal": true},
            "canary-d": {"isInternal": true},
            "canary-e": "canary-image-row"
        },
        "imageGenerationModelIds": ["canary-e"],
        "agentModelSorts": [{"groups": [{"modelIds": ["canary-a", "canary-b", "canary-c", "canary-d", "canary-e"]}]}],
    }))
    .unwrap_err()
    .to_string();
    assert!(row_error.contains("no usable chat models"), "{row_error}");
    assert!(row_error.contains("invalid rows=2"), "{row_error}");
    assert!(!row_error.contains("canary"), "{row_error}");
}

struct FixtureLister(Arc<CloudCodeClient>, Option<&'static str>);

#[async_trait]
impl ProviderModels for FixtureLister {
    async fn list(&self, request: ModelsRequest) -> Result<Vec<Model>, Error> {
        let request = list_request(&self.0, &request.auth.expect("signed in"))?;
        assert_eq!(
            request.url().as_str(),
            format!("{CLOUD_CODE_ORIGIN}/v1internal:fetchAvailableModels")
        );
        assert_cloud_code_headers(&request, ACCESS);
        assert_eq!(
            body(&request),
            match self.1 {
                Some(project) => json!({"project": project}),
                None => json!({}),
            }
        );
        assert!(!request.headers().contains_key("x-ignored"));
        parse_roster(grouped_roster())
    }
}

struct FixtureTransport {
    cloud_code: Arc<CloudCodeClient>,
    local: reqwest::Url,
}

#[async_trait]
impl ProviderTransport for FixtureTransport {
    async fn send(
        &self,
        model: &Model,
        request: &ProviderRequest,
        context: &RequestContext,
    ) -> Result<ProviderResponse, Error> {
        assert!(context.credential_metadata.is_empty());
        let mut request = prepare_request(&self.cloud_code, model, request, context)?;
        assert_eq!(
            request.url().as_str(),
            format!("{CLOUD_CODE_ORIGIN}/v1internal:streamGenerateContent?alt=sse")
        );
        assert_cloud_code_headers(&request, ACCESS);
        assert_eq!(
            request.headers()[reqwest::header::ACCEPT],
            "text/event-stream"
        );
        assert!(!request.headers().contains_key("x-ignored"));
        assert!(!request.headers().contains_key("x-goog-api-key"));
        *request.url_mut() = self.local.clone();
        Ok(stream_response(self.cloud_code.execute(request).await?))
    }
}

fn sse(frame: Value) -> String {
    let payload = format!("data: {}\n\n", json!({"response": frame}));
    format!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
        payload.len()
    )
}

async fn turn(
    models: &Models,
    model: &Model,
    messages: Vec<Message>,
    options: SimpleStreamOptions,
) -> AssistantMessage {
    let events = models.stream(
        model,
        Transcript::new(messages),
        options,
        CancellationToken::new(),
    );
    match events.collect::<Vec<_>>().await.pop().unwrap() {
        AssistantEvent::Done { message, .. } | AssistantEvent::Error { message, .. } => message,
        other => panic!("not terminal: {other:?}"),
    }
}

#[tokio::test]
async fn cached_native_group_and_signed_same_name_calls_round_trip_through_google_adapter() {
    let dir = tempfile::tempdir().unwrap();
    // A present empty catalog is enough to prevent fetching or background refresh.
    std::fs::write(dir.path().join("models.dev.v2.json"), "{}").unwrap();
    let store = Arc::new(FileCredentialStore::new(
        dir.path().join("credentials.json"),
    ));
    store
        .set(
            &format!("registered/{OWNER}/{PROVIDER}"),
            Credential::Oauth {
                access: ACCESS.into(),
                refresh: "refresh-not-on-wire".into(),
                expires: now_ms() + 3_600_000,
                headers: BTreeMap::from([
                    ("x-ignored".into(), "ignore-credential-header".into()),
                    ("x-goog-api-key".into(), "ignore-credential-override".into()),
                ]),
                base_url: Some("https://ignored.invalid".into()),
                extra: [
                    (PROJECT_ID.into(), json!("fixture-project")),
                    ("private".into(), json!("ignored")),
                ]
                .into_iter()
                .collect(),
            },
        )
        .await
        .unwrap();
    let load = || {
        Models::load(ModelsOptions {
            cache_dir: Some(dir.path().to_owned()),
            extended_context: false,
            config: ModelsConfig {
                refresh_interval: Some(0),
                ..Default::default()
            },
            credentials: store.clone(),
            http_client: None,
        })
    };
    let cloud_code = Arc::new(cloud_code());
    let models = load().await.unwrap();
    let mut registered = provider(reqwest::Client::builder(), registration(), identity()).unwrap();
    assert!(
        registered
            .list_models
            .as_ref()
            .unwrap()
            .list(ModelsRequest {
                auth: None,
                catalog: Arc::new([]),
                extended_context: false
            })
            .await
            .unwrap()
            .is_empty()
    );
    registered.list_models = Some(Arc::new(FixtureLister(
        cloud_code.clone(),
        Some("fixture-project"),
    )));
    let mut changes = models.subscribe();
    models.register(OWNER, registered.clone()).unwrap();
    changes.borrow_and_update();
    tokio::time::timeout(Duration::from_secs(5), changes.changed())
        .await
        .unwrap()
        .unwrap();
    let cache = dir.path().join("provider-models.json");
    for _ in 0..200 {
        if cache.exists() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    let data = std::fs::read_to_string(cache).unwrap();
    assert!(data.contains("providerOptions"));
    for secret in [ACCESS, "refresh-not-on-wire", "fixture-project"] {
        assert!(!data.contains(secret));
    }
    drop(models);

    // Restore the cached descriptor synchronously before background listing can run,
    // under a credential with no project.
    let slot = format!("registered/{OWNER}/{PROVIDER}");
    let mut credential = store.get(&slot).await.unwrap().unwrap();
    let Credential::Oauth { extra, .. } = &mut credential else {
        unreachable!()
    };
    extra.remove(PROJECT_ID);
    store.set(&slot, credential).await.unwrap();
    registered.list_models = Some(Arc::new(FixtureLister(cloud_code.clone(), None)));

    let call_frame = json!({"candidates": [{"content": {"parts": [
        {"text": "thinking1", "thought": true, "thoughtSignature": "VDE="},
        {"text": "thinking2", "thought": true, "thoughtSignature": "VDI="},
        {"functionCall": {"name": "read", "args": {"path": "a"}}, "thoughtSignature": "U0E="},
        {"functionCall": {"name": "read", "args": {"path": ["b"]}}, "thoughtSignature": "U0I="},
    ]},"finishReason": "STOP"}]});
    let throttle = |delay| {
        let body = "untrusted upstream response xyz!";
        format!(
            "HTTP/1.1 429 Too Many Requests\r\nretry-after-ms: {delay}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )
    };
    let (local, server) = serve_http([
        throttle(1),
        sse(call_frame),
        sse(json!({"candidates": [{"content": {"parts": [{"text": "finished"}]}, "finishReason": "CONTINUATION"}]})),
        sse(json!({"error": {"message": "fixture failure", "code": 403}})),
        throttle(100_000),
        sse(json!({"candidates": [{"content": {"parts": [{"text": "off"}]}, "finishReason": "STOP"}]})),
        sse(json!({"candidates": [{"content": {"parts": [{"text": "routed"}]}, "finishReason": "STOP"}]})),
    ].into_iter());
    let models = load().await.unwrap();
    registered.transport = Some(Arc::new(FixtureTransport {
        cloud_code: cloud_code.clone(),
        local: local.parse().unwrap(),
    }));
    models.register(OWNER, registered).unwrap();
    let model = models
        .lookup(PROVIDER, GROUP_ID)
        .expect("discovered group restored from disk");
    let mut auth = models.auth(&model).await.unwrap();
    assert!(auth.credential_metadata.is_empty());
    let mut roster = grouped_roster();
    // The full roster includes metadata that isn't published in the chat picker.
    roster["unusedMetadata"] = json!("x".repeat(crate::json::MAX_RESPONSE_BYTES));
    let listing_payload = roster.to_string();
    let (listing_url, listing_server) = serve_http(std::iter::once(format!(
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{listing_payload}",
        listing_payload.len()
    )));
    let mut listing = list_request(&cloud_code, &auth).unwrap();
    *listing.url_mut() = listing_url.parse().unwrap();
    let received = crate::models::read_roster(cloud_code.execute(listing).await.unwrap())
        .await
        .unwrap();
    assert_eq!(parse_roster(received).unwrap()[0].id, GROUP_ID);
    let exchanges = listing_server.join().unwrap();
    assert_eq!(exchanges[0].1, json!({}));
    assert_eq!(
        http_header_values(&exchanges[0].0, "authorization").collect::<Vec<_>>(),
        [format!("Bearer {ACCESS}")]
    );
    assert_eq!(
        http_header_values(&exchanges[0].0, "accept-encoding").collect::<Vec<_>>(),
        ["gzip"]
    );

    let request = ProviderRequest {
        url: String::new(),
        headers: Default::default(),
        body: json!({"contents": []}),
    };
    for (project, valid) in [
        ("fixture-project", true),
        ("", false),
        (" \t", false),
        ("bad id", false),
    ] {
        auth.credential_metadata
            .insert(PROJECT_ID.into(), project.into());
        let context = RequestContext {
            credential_metadata: auth.credential_metadata.clone(),
            thinking: ThinkingLevel::High,
            ..Default::default()
        };
        let inference = crate::encode_request(&model, &request, &context, "test-id");
        if valid {
            assert_eq!(inference.unwrap()["project"], project);
        } else {
            assert!(matches!(inference, Err(Error::Auth(_))));
            assert!(matches!(
                list_request(&cloud_code, &auth),
                Err(Error::Auth(_))
            ));
        }
    }
    let tool = ToolSpec {
        name: "read".into(),
        description: "Read paths".into(),
        raw_input: None,
        parameters: json!({"type": "object", "required": ["path"], "additionalProperties": false,
            "properties": {"path": {"anyOf": [{"type": "string"}, {"type": "array", "items": {"type": "string"}, "minItems": 1}]}}}),
    };
    let mut history = vec![
        Message::System(SystemMessage {
            content: vec![TextBlock {
                text: "fixture system".into(),
            }],
            tools_added: vec![tool],
            ..Default::default()
        }),
        Message::User(UserMessage {
            content: vec![UserBlock::Text {
                text: "read a then b".into(),
            }],
            timestamp: 0,
        }),
    ];
    let options = SimpleStreamOptions {
        thinking: ThinkingLevel::High,
        max_tokens: Some(700),
        headers: BTreeMap::from([
            ("X-Goog-Api-Key".into(), Some("ignore-host-override".into())),
            ("authorization".into(), Some("ignore-host-header".into())),
        ]),
        ..Default::default()
    };
    let calls = turn(&models, &model, history.clone(), options.clone()).await;
    assert_eq!(
        calls.stop_reason,
        StopReason::ToolUse,
        "{:?}",
        calls.error_message
    );
    // The transport chose the wire setting, so the history claims no native level for it.
    assert_eq!(calls.provider_thinking_level, None);
    let ids: Vec<_> = calls.tool_calls().map(|call| call.id.clone()).collect();
    assert_eq!(ids.len(), 2);
    assert_ne!(ids[0], ids[1]);
    history.push(Message::Assistant(calls));
    for index in [1, 0] {
        history.push(Message::ToolResult(ToolResultMessage {
            tool_call_id: ids[index].clone(),
            tool_name: "read".into(),
            content: vec![UserBlock::Text {
                text: format!("result-{index}"),
            }],
            is_error: false,
            details: None,
            timestamp: 0,
            duration_ms: None,
        }));
    }
    let disabled = SimpleStreamOptions {
        tool_choice: Some(ToolChoice::None),
        thinking: ThinkingLevel::Low,
        max_tokens: Some(2000),
        ..options.clone()
    };
    let followup = turn(&models, &model, history.clone(), disabled).await;
    assert_eq!(
        followup.stop_reason,
        StopReason::Length,
        "{:?}",
        followup.error_message
    );
    assert_eq!(followup.raw_stop_reason.as_deref(), Some("CONTINUATION"));
    assert!(
        matches!(&followup.content[..], [axo_ai::AssistantBlock::Text { text, .. }] if text == "finished")
    );
    let off = SimpleStreamOptions {
        thinking: ThinkingLevel::Off,
        max_tokens: Some(2000),
        ..options.clone()
    };
    let error = turn(&models, &model, history.clone(), off).await;
    assert_eq!(error.stop_reason, StopReason::Error);
    assert_eq!(error.failure.unwrap().code.as_deref(), Some("403"));
    let limited = turn(&models, &model, history.clone(), options.clone()).await;
    let failure = limited.failure.unwrap();
    assert_eq!(failure.status, Some(429));
    assert_eq!(failure.retry_after_ms, Some(100_000));
    assert!(
        !limited
            .error_message
            .unwrap()
            .contains("untrusted upstream")
    );

    let with_off = models
        .lookup(PROVIDER, WITH_OFF_GROUP_ID)
        .expect("Off-enabled group restored from disk");
    let off = turn(
        &models,
        &with_off,
        history.clone(),
        SimpleStreamOptions {
            thinking: ThinkingLevel::Off,
            ..options.clone()
        },
    )
    .await;
    assert_eq!(off.stop_reason, StopReason::Stop, "{:?}", off.error_message);

    // Results pair with calls by ID: a routed result recorded under the inner tool's name
    // still replays under the model's call name.
    let Some(Message::ToolResult(result)) = history.last_mut() else {
        unreachable!()
    };
    result.tool_name = "inner-tool".into();
    let routed = turn(&models, &model, history, options).await;
    assert_eq!(
        routed.stop_reason,
        StopReason::Stop,
        "{:?}",
        routed.error_message
    );
    let exchanges = server.join().unwrap();
    let [retry, first, second, _, _, _, routed] = exchanges.as_slice() else {
        panic!("expected seven exchanges")
    };
    // The renamed result answers the first call, so it replays first.
    assert_eq!(
        routed.1["request"]["contents"][2]["parts"][0]["functionResponse"],
        json!({"name": "read", "response": {"output": "result-0"}})
    );
    for (index, (headers, envelope)) in exchanges.iter().enumerate() {
        assert_eq!(
            http_header_values(headers, "authorization").collect::<Vec<_>>(),
            [format!("Bearer {ACCESS}")]
        );
        let (sku, label, limit, thinking) = match index {
            // The third turn requests Off, which is not advertised and clamps to Low.
            2 | 3 => (
                LOW_SKU,
                "MODEL_LOW",
                800,
                json!({"thinkingBudget": 7777, "includeThoughts": true}),
            ),
            5 => (OFF_SKU, "MODEL_OFF", 700, json!({"thinkingBudget": 0})),
            _ => (
                HIGH_SKU,
                "MODEL_HIGH",
                700,
                json!({"thinkingLevel": "HIGH", "includeThoughts": true}),
            ),
        };
        assert_eq!(envelope["model"], sku);
        assert!(envelope.get("project").is_none());
        assert_eq!(envelope["requestType"], "agent");
        assert_eq!(envelope["userAgent"], "antigravity");
        assert_eq!(envelope["request"]["labels"], json!({"model_enum": label}));
        assert_eq!(
            envelope["request"]["generationConfig"],
            json!({"maxOutputTokens": limit, "thinkingConfig": thinking})
        );
        assert_eq!(
            envelope["request"]["systemInstruction"],
            json!({"role": "user", "parts": [{"text": "fixture system"}]})
        );
    }
    assert_ne!(retry.1["requestId"], first.1["requestId"]);
    assert_eq!(retry.1["request"], first.1["request"]);
    assert_ne!(first.1["requestId"], second.1["requestId"]);
    assert_eq!(
        first.1["request"]["toolConfig"]["functionCallingConfig"]["mode"],
        "VALIDATED"
    );
    let declaration = &first.1["request"]["tools"][0]["functionDeclarations"][0];
    assert!(declaration.get("parametersJsonSchema").is_none());
    assert_eq!(
        declaration["parameters"]["properties"]["path"]["anyOf"][1]["minItems"],
        1
    );
    assert!(second.1["request"].get("tools").is_none());
    assert_eq!(
        second.1["request"]["toolConfig"]["functionCallingConfig"]["mode"],
        "NONE"
    );
    let contents = &second.1["request"]["contents"];
    assert_eq!(contents[1]["parts"], call_frame_parts());
    assert_eq!(
        contents[2]["parts"],
        json!([
            {"functionResponse": {"name": "read", "response": {"output": "result-0"}}},
            {"functionResponse": {"name": "read", "response": {"output": "result-1"}}},
        ])
    );
}

fn call_frame_parts() -> Value {
    json!([
        {"text": "thinking1", "thought": true, "thoughtSignature": "VDE="},
        {"text": "thinking2", "thought": true, "thoughtSignature": "VDI="},
        {"functionCall": {"name": "read", "args": {"path": "a"}}, "thoughtSignature": "U0E="},
        {"functionCall": {"name": "read", "args": {"path": ["b"]}}, "thoughtSignature": "U0I="},
    ])
}

#[test]
fn unsupported_schema_reports_the_tool_without_weakening_it() {
    let mut request = json!({"tools": [{"functionDeclarations": [{"name": "unsupported", "parametersJsonSchema": {
        "type": "object", "properties": {"arg": {"not": {"type": "string"}}}
    }}]}]});
    let error = crate::tools::prepare(request.as_object_mut().unwrap()).unwrap_err();
    assert!(error.to_string().contains("tool unsupported"));
    assert!(error.to_string().contains("keyword not"));
}

#[tokio::test]
async fn rejected_inference_reaches_core_only_as_a_fixed_overflow_signal() {
    use axo_ai::{Api, GoogleApi, ModelAuth, StreamOptions};

    const CANARY: &str = "CANARY_UPSTREAM";
    let model = parse_roster(roster()).unwrap().pop().unwrap();
    let response = |status: &str, headers: &str, body: Value| {
        let body = body.to_string();
        format!(
            "HTTP/1.1 {status}\r\n{headers}Content-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )
    };
    let rejected = |message: String| {
        response(
            "400 Bad Request",
            "",
            json!({"error": {"code": 400, "status": "INVALID_ARGUMENT", "message": message}}),
        )
    };
    // (response, classified as overflow, retry delay core must still see)
    let cases = [
        (
            response(
                "400 Bad Request",
                "retry-after-ms: 1234\r\n",
                json!({"error": {"code": 400, "status": "INVALID_ARGUMENT", "message": format!(
                    "The input token count (2000001) exceeds the maximum number of tokens allowed (1048576). {CANARY}"
                )}}),
            ),
            true,
            Some(1234),
        ),
        (rejected(format!("Unknown name \"{CANARY}\"")), false, None),
        (
            rejected(format!(
                "Quota exceeded: input token count exceeds the maximum {CANARY}"
            )),
            false,
            None,
        ),
        (
            response(
                "400 Bad Request",
                "",
                json!({"error": {"status": "RESOURCE_EXHAUSTED", "message": format!("too many tokens {CANARY}")}}),
            ),
            false,
            None,
        ),
        (
            rejected(format!(
                "input token count exceeds the maximum {}",
                "x".repeat(70_000)
            )),
            false,
            None,
        ),
        (
            "HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_owned(),
            false,
            None,
        ),
        (
            response(
                "429 Too Many Requests",
                "retry-after-ms: 100000\r\n",
                json!({"error": {"status": "RESOURCE_EXHAUSTED", "message": format!("input token count exceeds the maximum {CANARY}")}}),
            ),
            false,
            Some(100_000),
        ),
    ];
    let (local, server) = serve_http(
        cases
            .iter()
            .map(|(response, ..)| response.clone())
            .collect::<Vec<_>>()
            .into_iter(),
    );
    let transport = Arc::new(FixtureTransport {
        cloud_code: Arc::new(cloud_code()),
        local: local.parse().unwrap(),
    });
    for (_, overflow, retry_after_ms) in &cases {
        let events = GoogleApi::new(reqwest::Client::new()).stream(
            &model,
            Transcript::new(vec![Message::User(UserMessage {
                content: vec![UserBlock::Text {
                    text: "CANARY_REQUEST prompt".into(),
                }],
                timestamp: 0,
            })]),
            StreamOptions {
                auth: ModelAuth {
                    api_key: Some(ACCESS.into()),
                    ..Default::default()
                },
                transport: Some(transport.clone()),
                ..Default::default()
            },
            CancellationToken::new(),
        );
        let Some(AssistantEvent::Error { message, .. }) = events.collect::<Vec<_>>().await.pop()
        else {
            panic!("a rejection is a terminal error");
        };
        assert_eq!(
            axo_ai::is_context_overflow(&message, model.context_window),
            *overflow,
            "{message:?}"
        );
        let failure = message.failure.as_ref().unwrap();
        assert_eq!(failure.retry_after_ms, *retry_after_ms);
        let recorded = format!("{message:?}");
        assert!(
            !recorded.contains("CANARY") && !recorded.contains("xxxx"),
            "{recorded}"
        );
    }
    assert_eq!(server.join().unwrap().len(), cases.len());
}

#[tokio::test]
async fn host_client_settings_cannot_make_an_authenticated_request_follow_a_redirect() {
    let elsewhere = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    elsewhere.set_nonblocking(true).unwrap();
    let (local, server) = serve_http(std::iter::once(format!(
        "HTTP/1.1 302 Found\r\nLocation: http://{}/stolen\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
        elsewhere.local_addr().unwrap()
    )));
    let permissive = reqwest::Client::builder().redirect(reqwest::redirect::Policy::limited(10));
    let cloud_code = CloudCodeClient::new(http_client(permissive).unwrap(), identity());
    let mut request = list_request(
        &cloud_code,
        &axo_ai::ModelAuth {
            api_key: Some(ACCESS.into()),
            ..Default::default()
        },
    )
    .unwrap();
    *request.url_mut() = local.parse().unwrap();
    let response = cloud_code.execute(request).await.unwrap();
    assert_eq!(response.status(), reqwest::StatusCode::FOUND);
    server.join().unwrap();
    assert_eq!(
        elsewhere.accept().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock
    );
}
