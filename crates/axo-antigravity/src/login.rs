//! Google desktop OAuth. The verifier and authorization code stay in this login future.

use std::collections::HashSet;
use std::net::SocketAddr;
use std::pin::pin;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use axo_ai::{Credential, Error, LoginInteraction, LoginPrompt, ProviderLogin, now_ms};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use url::Url;

use crate::cloud_code::CloudCodeClient;
use crate::json::read_json;
use crate::{DesktopOAuthClient, PROJECT_ID, login_required, project};

const AUTHORIZE_URL: &str = "https://accounts.google.com/o/oauth2/v2/auth";
const TOKEN_URL: &str = "https://oauth2.googleapis.com/token";
const CALLBACK_ADDR: &str = "127.0.0.1:51121";
const CALLBACK_PATH: &str = "/oauth-callback";
const REDIRECT_URI: &str = "http://127.0.0.1:51121/oauth-callback";
const LOGIN_TIMEOUT: Duration = Duration::from_secs(5 * 60);
const TOKEN_TIMEOUT: Duration = Duration::from_secs(15);
const CALLBACK_TIMEOUT: Duration = Duration::from_secs(3);
const MAX_CALLBACK_BYTES: usize = 16 * 1024;
const MAX_TOKEN_BYTES: usize = 16 * 1024;

pub(crate) struct AntigravityLogin {
    http: reqwest::Client,
    cloud_code: Arc<CloudCodeClient>,
    oauth: DesktopOAuthClient,
}

impl AntigravityLogin {
    pub(crate) fn new(
        http: reqwest::Client,
        cloud_code: Arc<CloudCodeClient>,
        oauth: DesktopOAuthClient,
    ) -> Self {
        Self {
            http,
            cloud_code,
            oauth,
        }
    }

    /// Bind the callback before anything opens the browser. Production always passes the
    /// fixed `CALLBACK_ADDR` that `REDIRECT_URI` names.
    async fn login_at(
        &self,
        addr: SocketAddr,
        interaction: &dyn LoginInteraction,
    ) -> Result<Credential, Error> {
        let listener = TcpListener::bind(addr).await.map_err(|_| {
            Error::Auth(format!(
                "Antigravity login could not bind to {addr}; free the callback port and try again"
            ))
        })?;
        self.authorize(listener, interaction).await
    }

    async fn authorize(
        &self,
        listener: TcpListener,
        interaction: &dyn LoginInteraction,
    ) -> Result<Credential, Error> {
        let verifier = URL_SAFE_NO_PAD.encode(rand::random::<[u8; 32]>());
        let state = URL_SAFE_NO_PAD.encode(rand::random::<[u8; 32]>());
        let url = authorization_url(&self.oauth, &verifier, &state);
        let code = authorization_code(listener, interaction, &url, &state).await?;
        let tokens = self
            .token(&[
                ("grant_type", "authorization_code"),
                ("code", &code),
                ("code_verifier", &verifier),
                ("redirect_uri", REDIRECT_URI),
            ])
            .await?;
        let refresh = tokens
            .refresh
            .ok_or_else(|| token_failure("did not return a renewable grant; log in again"))?;
        interaction
            .progress("Checking Antigravity account eligibility…")
            .await;
        let project = project::resolve(&self.cloud_code, &tokens.access).await?;
        Ok(account_credential(
            tokens.access,
            refresh,
            tokens.expires,
            project,
        ))
    }

    fn token_request(&self, params: &[(&str, &str)]) -> reqwest::RequestBuilder {
        let mut form = params.to_vec();
        form.push(("client_id", &self.oauth.client_id));
        if let Some(secret) = self.oauth.client_secret.as_deref() {
            form.push(("client_secret", secret));
        }
        self.http.post(TOKEN_URL).timeout(TOKEN_TIMEOUT).form(&form)
    }

    async fn token(&self, params: &[(&str, &str)]) -> Result<Tokens, Error> {
        let now = now_ms();
        let response = self
            .token_request(params)
            .send()
            .await
            .map_err(|_| token_failure("request failed or timed out"))?;
        let status = response.status();
        if !status.is_success() {
            #[derive(Deserialize)]
            struct Rejection {
                error: String,
            }
            let body: Option<Rejection> = read_json(response, MAX_TOKEN_BYTES).await;
            return Err(token_rejection(
                status,
                body.as_ref().map(|body| body.error.as_str()),
            ));
        }
        let body = read_json(response, MAX_TOKEN_BYTES)
            .await
            .ok_or_else(|| token_failure("invalid token response or timed out"))?;
        Tokens::parse(body, now)
    }
}

#[async_trait]
impl ProviderLogin for AntigravityLogin {
    async fn login(&self, interaction: &dyn LoginInteraction) -> Result<Credential, Error> {
        let addr = CALLBACK_ADDR.parse().expect("fixed callback address");
        tokio::time::timeout(LOGIN_TIMEOUT, self.login_at(addr, interaction))
            .await
            .map_err(|_| Error::Auth("Antigravity login timed out".into()))?
    }

    async fn refresh(&self, credential: Credential) -> Result<Credential, Error> {
        refresh_credential(credential, |refresh| async move {
            self.token(&[("grant_type", "refresh_token"), ("refresh_token", &refresh)])
                .await
        })
        .await
    }
}

fn account_credential(
    access: String,
    refresh: String,
    expires: i64,
    project: Option<String>,
) -> Credential {
    Credential::Oauth {
        access,
        refresh,
        expires,
        headers: Default::default(),
        base_url: None,
        extra: project
            .into_iter()
            .map(|id| (PROJECT_ID.into(), id.into()))
            .collect(),
    }
}

async fn refresh_credential<Fut>(
    mut credential: Credential,
    exchange: impl FnOnce(String) -> Fut + Send,
) -> Result<Credential, Error>
where
    Fut: Future<Output = Result<Tokens, Error>> + Send,
{
    let Credential::Oauth {
        access,
        refresh,
        expires,
        ..
    } = &mut credential
    else {
        return Err(token_failure("refresh requires an OAuth credential"));
    };
    if !is_token(refresh) {
        return Err(login_required());
    }
    let tokens = exchange(refresh.clone()).await?;
    *access = tokens.access;
    *expires = tokens.expires;
    if let Some(replacement) = tokens.refresh {
        *refresh = replacement;
    }
    Ok(credential)
}

fn authorization_url(oauth: &DesktopOAuthClient, verifier: &str, state: &str) -> Url {
    let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()));
    let mut url = Url::parse(AUTHORIZE_URL).expect("fixed authorization URL");
    url.query_pairs_mut()
        .append_pair("client_id", &oauth.client_id)
        .append_pair("redirect_uri", REDIRECT_URI)
        .append_pair("response_type", "code")
        .append_pair("scope", &oauth.scopes.join(" "))
        .append_pair("access_type", "offline")
        .append_pair("prompt", "consent")
        .append_pair("code_challenge", &challenge)
        .append_pair("code_challenge_method", "S256")
        .append_pair("state", state);
    url
}

async fn authorization_code(
    listener: TcpListener,
    interaction: &dyn LoginInteraction,
    url: &Url,
    state: &str,
) -> Result<String, Error> {
    interaction.open_url(url.as_str(), None).await;
    let mut callback = pin!(wait_for_callback(&listener, state));
    let prompt = LoginPrompt {
        message: "If the browser callback does not complete, paste the entire callback URL".into(),
        placeholder: None,
        secret: true,
    };
    tokio::select! {
        result = &mut callback => result,
        result = interaction.prompt(&prompt) => match result {
            // The paste is optional: without input, the browser callback is the only channel.
            Err(Error::InputUnavailable) => callback.await,
            result => parse_paste(&result?, state),
        },
    }
}

fn parse_paste(input: &str, state: &str) -> Result<String, Error> {
    let invalid =
        || Error::Auth("Antigravity login requires the full matching callback URL".into());
    let query = input
        .trim()
        .strip_prefix(REDIRECT_URI)
        .and_then(|input| input.strip_prefix('?'))
        .ok_or_else(invalid)?;
    parse_callback(query, state).ok_or_else(invalid)?
}

/// `None` is an invalid or unrelated request, not a denial for this attempt.
fn parse_callback(query: &str, state: &str) -> Option<Result<String, Error>> {
    let bytes = query.as_bytes();
    if bytes.len() > MAX_CALLBACK_BYTES
        || query.split('&').any(|pair| !pair.contains('='))
        || bytes.iter().enumerate().any(|(i, byte)| {
            !byte.is_ascii_graphic()
                || *byte == b'#'
                || (*byte == b'%'
                    && !bytes
                        .get(i + 1..i + 3)
                        .is_some_and(|pair| pair.iter().all(u8::is_ascii_hexdigit)))
        })
    {
        return None;
    }
    let mut names = HashSet::new();
    let (mut code, mut returned_state, mut error) = (None, None, None);
    for (name, value) in url::form_urlencoded::parse(bytes) {
        if name.is_empty()
            || !name.bytes().all(|byte| byte.is_ascii_graphic())
            || value.chars().any(|ch| ch.is_control() || ch == '\u{fffd}')
            || !names.insert(name.clone())
        {
            return None;
        }
        match name.as_ref() {
            "code" => code = Some(value),
            "state" => returned_state = Some(value),
            "error" => error = Some(value),
            _ => {}
        }
    }
    if returned_state.as_deref() != Some(state) {
        return None;
    }
    match (code, error) {
        (Some(code), None) if is_token(&code) => Some(Ok(code.into_owned())),
        (None, Some(error)) if is_token(&error) => Some(Err(Error::Auth(
            "Google denied Antigravity authorization".into(),
        ))),
        _ => None,
    }
}

async fn wait_for_callback(listener: &TcpListener, state: &str) -> Result<String, Error> {
    loop {
        let (stream, _) = listener
            .accept()
            .await
            .map_err(|_| Error::Auth("Antigravity callback listener failed".into()))?;
        if let Ok(Some(result)) =
            tokio::time::timeout(CALLBACK_TIMEOUT, callback(stream, state)).await
        {
            return result;
        }
    }
}

async fn callback(mut stream: TcpStream, state: &str) -> Option<Result<String, Error>> {
    let mut head = [0; MAX_CALLBACK_BYTES];
    let mut len = 0;
    let end = loop {
        let read = stream.read(&mut head[len..]).await.ok()?;
        if read == 0 {
            return None;
        }
        let start = len.saturating_sub(3);
        len += read;
        if let Some(end) = head[start..len]
            .windows(4)
            .position(|part| part == b"\r\n\r\n")
        {
            break start + end;
        }
    };
    let request = std::str::from_utf8(&head[..end]).ok()?;
    let mut lines = request.split("\r\n");
    let mut line = lines.next()?.split(' ');
    let (Some("GET"), Some(target), Some("HTTP/1.1" | "HTTP/1.0"), None) =
        (line.next(), line.next(), line.next(), line.next())
    else {
        return None;
    };
    let mut host = None;
    for line in lines {
        let (name, value) = line.split_once(':')?;
        if name.eq_ignore_ascii_case("host") && host.replace(value.trim()).is_some() {
            return None;
        }
    }
    if host != Some(CALLBACK_ADDR) {
        return None;
    }
    let (path, query) = target.split_once('?').unwrap_or((target, ""));
    let outcome = (path == CALLBACK_PATH)
        .then(|| parse_callback(query, state))
        .flatten();
    let (status, message) = match &outcome {
        Some(Ok(_)) => (
            "200 OK",
            "Callback received. Return to the app to finish signing in.",
        ),
        Some(Err(_)) => (
            "400 Bad Request",
            "Google denied authorization. Return to the app.",
        ),
        None if path == CALLBACK_PATH => ("400 Bad Request", "Invalid authorization callback."),
        None => ("404 Not Found", "Callback route not found."),
    };
    let response = format!(
        "HTTP/1.1 {status}\r\nContent-Type: text/plain; charset=utf-8\r\nCache-Control: no-store\r\nReferrer-Policy: no-referrer\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{message}",
        message.len()
    );
    let _ = stream.write_all(response.as_bytes()).await;
    outcome
}

fn is_token(value: &str) -> bool {
    !value.is_empty() && value.bytes().all(|byte| byte.is_ascii_graphic())
}

#[derive(Deserialize)]
struct TokenBody {
    access_token: String,
    token_type: Option<String>,
    refresh_token: Option<String>,
    expires_in: i64,
}

struct Tokens {
    access: String,
    refresh: Option<String>,
    expires: i64,
}

impl Tokens {
    fn parse(body: TokenBody, now: i64) -> Result<Self, Error> {
        // Cloud Code takes only bearer tokens; anything else is unusable, not renewable.
        if !body
            .token_type
            .as_deref()
            .is_some_and(|kind| kind.eq_ignore_ascii_case("Bearer"))
        {
            return Err(token_failure("missing or unsupported token type"));
        }
        if !is_token(&body.access_token) {
            return Err(token_failure("invalid access token"));
        }
        let expires = body
            .expires_in
            .checked_mul(1000)
            .filter(|millis| *millis > 0)
            .and_then(|millis| now.checked_add(millis))
            .ok_or_else(|| token_failure("invalid token expiry"))?;
        let refresh = body.refresh_token.filter(|token| !token.trim().is_empty());
        if refresh.as_deref().is_some_and(|token| !is_token(token)) {
            return Err(token_failure("invalid refresh token"));
        }
        Ok(Self {
            access: body.access_token,
            refresh,
            expires,
        })
    }
}

fn token_rejection(status: reqwest::StatusCode, reason: Option<&str>) -> Error {
    match reason {
        Some("invalid_grant") => login_required(),
        Some(
            "invalid_client" | "unauthorized_client" | "invalid_scope" | "redirect_uri_mismatch",
        ) => Error::Config(
            "Antigravity desktop OAuth registration rejected; check the client configuration"
                .into(),
        ),
        _ => token_failure(&format!("request rejected (HTTP {})", status.as_u16())),
    }
}

fn token_failure(reason: &str) -> Error {
    Error::Auth(format!("Antigravity OAuth token: {reason}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::identity;
    use crate::{PROVIDER, http_client};
    use axo_ai::{
        CredentialStore, DeviceCode, FileCredentialStore, LoginSelect, Models, ModelsConfig,
        ModelsOptions,
    };
    use serde_json::json;
    use std::sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    };
    use tokio::sync::Notify;

    fn registration() -> DesktopOAuthClient {
        DesktopOAuthClient::new(
            "synthetic-client".into(),
            None,
            vec!["scope-a".into(), "scope-b".into()],
        )
        .unwrap()
    }

    #[test]
    fn oauth_token_grants_do_not_carry_cloud_code_identity() {
        use reqwest::header::{AUTHORIZATION, CONTENT_TYPE, USER_AGENT};

        let http = http_client(reqwest::Client::builder()).unwrap();
        let cloud_code = Arc::new(CloudCodeClient::new(http.clone(), identity()));
        let login = AntigravityLogin::new(http, cloud_code, registration());
        for grant in ["authorization_code", "refresh_token"] {
            let request = login
                .token_request(&[("grant_type", grant)])
                .build()
                .unwrap();
            assert_eq!(request.url().as_str(), TOKEN_URL);
            assert_eq!(
                request.headers()[CONTENT_TYPE],
                "application/x-www-form-urlencoded"
            );
            assert!(!request.headers().contains_key(USER_AGENT));
            assert!(!request.headers().contains_key(AUTHORIZATION));
        }
    }

    #[test]
    fn paste_requires_exact_redirect_and_state() {
        let url = authorization_url(&registration(), "secret-verifier", "independent-state");
        let query: std::collections::HashMap<_, _> = url.query_pairs().collect();
        assert_eq!(query["redirect_uri"], REDIRECT_URI);
        assert_eq!(query["scope"], "scope-a scope-b");
        assert_eq!(query["state"], "independent-state");
        assert_eq!(query["code_challenge_method"], "S256");
        assert_eq!(
            query["code_challenge"],
            URL_SAFE_NO_PAD.encode(Sha256::digest(b"secret-verifier"))
        );
        assert!(!url.as_str().contains("secret-verifier"));
        assert_eq!(
            parse_paste(
                &format!("{REDIRECT_URI}?code=mock%2Fcode&state=st&scope=first+second"),
                "st"
            )
            .unwrap(),
            "mock/code"
        );
        for input in [
            "mock-code".into(),
            "mock-code#st".into(),
            "https://evil.test/oauth-callback?code=mock-code&state=st".into(),
            "http://localhost:51121/oauth-callback?code=mock-code&state=st".into(),
            format!("{REDIRECT_URI}/?code=mock-code&state=st"),
            format!("{REDIRECT_URI}?code=mock-code"),
            format!("{REDIRECT_URI}?code=mock-code&state=wrong"),
            format!("{REDIRECT_URI}?code=mock-code&state=st&st%61te=st"),
            format!("{REDIRECT_URI}?code=mock-code&code=x&state=st"),
            format!("{REDIRECT_URI}?code=mock-code&state=st#fragment"),
            format!("{REDIRECT_URI}?code=mock-code&state=st&x=%ZZ"),
            format!("{REDIRECT_URI}?code=mock-code&state=st&&"),
            format!("{REDIRECT_URI}?code=mock-code&state=st&error=access_denied"),
        ] {
            let error = parse_paste(&input, "st").unwrap_err().to_string();
            assert!(error.contains("full matching callback URL"));
            assert!(!error.contains("mock-code"));
        }
        let error = parse_paste(
            &format!("{REDIRECT_URI}?error=access_denied&error_description=secret&state=st"),
            "st",
        )
        .unwrap_err()
        .to_string();
        assert!(error.contains("denied"));
        assert!(!error.contains("secret"));
    }

    #[tokio::test]
    async fn loopback_ignores_unrelated_and_invalid_requests() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let browser = async {
            for (host, target, expected) in [
                (CALLBACK_ADDR, "/favicon.ico", "404"),
                (
                    CALLBACK_ADDR,
                    "/oauth-callback?code=wrong&state=wrong",
                    "400",
                ),
                (
                    CALLBACK_ADDR,
                    "/oauth-callback?code=wrong&state=st&state=st",
                    "400",
                ),
                ("evil.test", "/oauth-callback?code=wrong&state=st", ""),
                (
                    CALLBACK_ADDR,
                    "/oauth-callback?code=accepted&state=st",
                    "200",
                ),
            ] {
                let mut stream = TcpStream::connect(addr).await.unwrap();
                stream
                    .write_all(format!("GET {target} HTTP/1.1\r\nHost: {host}\r\n\r\n").as_bytes())
                    .await
                    .unwrap();
                let mut response = String::new();
                stream.read_to_string(&mut response).await.unwrap();
                if expected.is_empty() {
                    assert!(response.is_empty());
                } else {
                    assert!(response.starts_with(&format!("HTTP/1.1 {expected} ")));
                }
                assert!(!response.contains("accepted"));
            }
        };
        let (code, ()) = tokio::time::timeout(Duration::from_secs(2), async {
            tokio::join!(wait_for_callback(&listener, "st"), browser)
        })
        .await
        .unwrap();
        assert_eq!(code.unwrap(), "accepted");
    }

    #[tokio::test]
    async fn refresh_rotates_only_tokens_and_keeps_absolute_expiry() {
        let old = Credential::Oauth {
            access: "old-access".into(),
            refresh: "old-refresh".into(),
            expires: 0,
            headers: [("other-header".into(), "kept".into())].into(),
            base_url: Some("https://unused.test".into()),
            extra: [
                (PROJECT_ID.into(), json!("project")),
                ("other".into(), json!({"kept": true})),
            ]
            .into_iter()
            .collect(),
        };
        for (returned, expected) in [
            (None, "old-refresh"),
            (Some(""), "old-refresh"),
            (Some("rotated"), "rotated"),
        ] {
            let updated = refresh_credential(old.clone(), |refresh| async move {
                assert_eq!(refresh, "old-refresh");
                Tokens::parse(
                    TokenBody {
                        access_token: "new-access".into(),
                        token_type: Some("Bearer".into()),
                        refresh_token: returned.map(str::to_owned),
                        expires_in: 3600,
                    },
                    1234,
                )
            })
            .await
            .unwrap();
            assert_eq!(serde_json::to_value(updated).unwrap(), {
                let mut expected_credential = serde_json::to_value(&old).unwrap();
                expected_credential["access"] = json!("new-access");
                expected_credential["refresh"] = json!(expected);
                expected_credential["expires"] = json!(3_601_234);
                expected_credential
            });
        }
        let grant = |access: &str, kind: Option<&str>, expires_in, now| {
            Tokens::parse(
                TokenBody {
                    access_token: access.into(),
                    token_type: kind.map(str::to_owned),
                    refresh_token: Some("secret-refresh".into()),
                    expires_in,
                },
                now,
            )
        };
        assert_eq!(
            grant("secret", Some("bearer"), 1, 0).unwrap().access,
            "secret"
        );
        for (access, kind, expires, now) in [
            ("", Some("Bearer"), 3600, 0),
            (" ", Some("Bearer"), 3600, 0),
            ("secret", Some("Bearer"), 0, 0),
            ("secret", Some("Bearer"), -1, 0),
            ("secret", Some("Bearer"), i64::MAX, 0),
            ("secret", Some("Bearer"), 1, i64::MAX),
            ("secret", None, 3600, 0),
            ("secret", Some(""), 3600, 0),
            ("secret", Some("MAC"), 3600, 0),
            ("secret", Some("Bearer secret"), 3600, 0),
        ] {
            let Err(error) = grant(access, kind, expires, now) else {
                panic!("accepted an unusable grant");
            };
            assert!(!error.to_string().contains("secret"), "{error}");
        }
        assert!(matches!(
            token_rejection(reqwest::StatusCode::BAD_REQUEST, Some("invalid_grant")),
            Error::LoginRequired { .. }
        ));
        assert!(matches!(
            token_rejection(reqwest::StatusCode::UNAUTHORIZED, Some("invalid_client")),
            Error::Config(_)
        ));
    }

    #[derive(Default)]
    enum Answer {
        #[default]
        Pending,
        Cancel,
        Unavailable,
    }

    #[derive(Default)]
    struct Ui {
        /// The test-owned callback socket, which must already be bound when the browser opens.
        callback: Option<SocketAddr>,
        answer: Answer,
        opened: AtomicBool,
        prompted: Notify,
        dropped: AtomicBool,
    }

    impl Ui {
        fn new(callback: SocketAddr, answer: Answer) -> Self {
            Self {
                callback: Some(callback),
                answer,
                ..Self::default()
            }
        }
    }

    struct PromptGuard<'a>(&'a AtomicBool);
    impl Drop for PromptGuard<'_> {
        fn drop(&mut self) {
            self.0.store(true, Ordering::Relaxed);
        }
    }

    #[async_trait]
    impl LoginInteraction for Ui {
        async fn open_url(&self, _: &str, _: Option<&str>) {
            self.opened.store(true, Ordering::Relaxed);
            let callback = self
                .callback
                .expect("a browser login has a callback socket");
            assert!(TcpListener::bind(callback).await.is_err());
        }
        async fn prompt(&self, prompt: &LoginPrompt) -> Result<String, Error> {
            assert!(prompt.secret);
            assert!(prompt.message.contains("entire callback URL"));
            self.prompted.notify_one();
            match self.answer {
                Answer::Cancel => Err(Error::Auth("synthetic prompt cancellation".into())),
                Answer::Unavailable => Err(Error::InputUnavailable),
                Answer::Pending => {
                    let _guard = PromptGuard(&self.dropped);
                    std::future::pending().await
                }
            }
        }
        async fn device_code(&self, _: &DeviceCode) {
            panic!("not a device flow")
        }
        async fn select(&self, _: &LoginSelect) -> Result<String, Error> {
            panic!("not a selection flow")
        }
        async fn progress(&self, _: &str) {}
    }

    // Skip the browser and token endpoint, but run the real account resolution and credential
    // construction before handing the completed login to the host's credential store.
    struct CompletedLogin(Option<&'static str>);

    #[async_trait]
    impl ProviderLogin for CompletedLogin {
        async fn login(&self, _: &dyn LoginInteraction) -> Result<Credential, Error> {
            use crate::project::Request;
            use std::future::ready;

            let mut calls = 0;
            let project = project::resolve_with("synthetic-access", |request| {
                calls += 1;
                ready(Ok(match (calls, request) {
                    (1, Request::Discover) => {
                        json!({"allowedTiers": [{"id": "offered", "isDefault": true}]})
                    }
                    (2, Request::Onboard(tier)) if tier == "offered" => {
                        let response = match self.0 {
                            Some(project) => json!({"cloudaicompanionProject": {"id": project}}),
                            None => json!({}),
                        };
                        json!({"done": true, "response": response})
                    }
                    (3, Request::Discover) if self.0.is_none() => json!({
                        "currentTier": {"id": "offered"},
                        "allowedTiers": [{"id": "offered", "isDefault": true}]
                    }),
                    _ => panic!("unexpected request"),
                }))
            })
            .await?;
            Ok(account_credential(
                "synthetic-access".into(),
                "synthetic-refresh".into(),
                now_ms() + 3_600_000,
                project,
            ))
        }

        async fn refresh(&self, _: Credential) -> Result<Credential, Error> {
            panic!("fresh fixture login does not refresh")
        }
    }

    #[tokio::test]
    async fn login_saves_a_completed_account_with_or_without_project_context() {
        let directory = tempfile::tempdir().unwrap();
        let store = Arc::new(FileCredentialStore::new(directory.path().join("auth.json")));
        let models = Models::load(ModelsOptions {
            cache_dir: None,
            extended_context: false,
            config: ModelsConfig::default(),
            credentials: store.clone(),
            http_client: None,
        })
        .await
        .unwrap();
        for project in [Some("actual-project"), None] {
            let mut provider =
                crate::provider(reqwest::Client::builder(), registration(), identity()).unwrap();
            provider.login = Some(Arc::new(CompletedLogin(project)));
            provider.list_models = None;
            models.register("axo-extras", provider).unwrap();
            models.login(PROVIDER, &Ui::default()).await.unwrap();
            let slot = models.credential_slot(PROVIDER).unwrap();
            let Some(Credential::Oauth {
                access,
                refresh,
                extra,
                ..
            }) = store.get(&slot).await.unwrap()
            else {
                panic!("login did not store OAuth credentials")
            };
            assert_eq!(access, "synthetic-access");
            assert_eq!(refresh, "synthetic-refresh");
            assert_eq!(
                extra.get(PROJECT_ID).and_then(serde_json::Value::as_str),
                project
            );
            assert_eq!(extra.len(), usize::from(project.is_some()));
        }
    }

    /// The real login flow on a test-owned loopback socket instead of the fixed callback port.
    struct Loopback {
        addr: SocketAddr,
        /// Bound in advance, or `None` to bind `addr` inside the login.
        listener: std::sync::Mutex<Option<TcpListener>>,
    }

    impl Loopback {
        async fn bound() -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            Self {
                addr: listener.local_addr().unwrap(),
                listener: std::sync::Mutex::new(Some(listener)),
            }
        }
    }

    #[async_trait]
    impl ProviderLogin for Loopback {
        async fn login(&self, interaction: &dyn LoginInteraction) -> Result<Credential, Error> {
            let http = http_client(reqwest::Client::builder()).unwrap();
            let cloud_code = Arc::new(CloudCodeClient::new(http.clone(), identity()));
            let login = AntigravityLogin::new(http, cloud_code, registration());
            let listener = self.listener.lock().unwrap().take();
            match listener {
                Some(listener) => login.authorize(listener, interaction).await,
                None => login.login_at(self.addr, interaction).await,
            }
        }

        async fn refresh(&self, _: Credential) -> Result<Credential, Error> {
            panic!("an unfinished login does not refresh")
        }
    }

    #[tokio::test]
    async fn no_open_on_bind_failure_and_cancel_saves_nothing() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("auth.json");
        let store = Arc::new(FileCredentialStore::new(path.clone()));
        let models = Models::load(ModelsOptions {
            cache_dir: None,
            extended_context: false,
            config: ModelsConfig::default(),
            credentials: store.clone(),
            http_client: None,
        })
        .await
        .unwrap();
        let register = |login: Loopback| {
            let mut provider =
                crate::provider(reqwest::Client::builder(), registration(), identity()).unwrap();
            provider.login = Some(Arc::new(login));
            models.register("axo-extras", provider).unwrap();
        };

        let occupied = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = occupied.local_addr().unwrap();
        register(Loopback {
            addr,
            listener: std::sync::Mutex::new(None),
        });
        let ui = Ui::new(addr, Answer::Pending);
        let error = models.login(PROVIDER, &ui).await.unwrap_err().to_string();
        assert!(error.contains("callback port"), "{error}");
        assert!(!ui.opened.load(Ordering::Relaxed));
        drop(occupied);

        // The host cancels by dropping the login; the pending prompt and listener go with it.
        let loopback = Loopback::bound().await;
        let addr = loopback.addr;
        register(loopback);
        let ui = Ui::new(addr, Answer::Pending);
        let mut login = Box::pin(models.login(PROVIDER, &ui));
        tokio::time::timeout(Duration::from_secs(2), async {
            tokio::select! {
                _ = ui.prompted.notified() => {},
                _ = &mut login => panic!("login resolved without a callback"),
            }
        })
        .await
        .unwrap();
        drop(login);
        assert!(ui.opened.load(Ordering::Relaxed));
        assert!(ui.dropped.load(Ordering::Relaxed));
        assert!(TcpListener::bind(addr).await.is_ok());

        // An explicit prompt cancellation ends the login while the callback is still pending.
        let loopback = Loopback::bound().await;
        let addr = loopback.addr;
        register(loopback);
        let cancelled = Ui::new(addr, Answer::Cancel);
        let error =
            tokio::time::timeout(Duration::from_secs(2), models.login(PROVIDER, &cancelled))
                .await
                .unwrap()
                .unwrap_err();
        assert_eq!(error.to_string(), "synthetic prompt cancellation");
        assert!(TcpListener::bind(addr).await.is_ok());
        assert_eq!(
            store
                .get(&models.credential_slot(PROVIDER).unwrap())
                .await
                .unwrap(),
            None
        );
        assert!(!path.exists());
    }

    #[tokio::test]
    async fn unavailable_prompt_keeps_waiting_for_the_same_callback() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let ui = Ui::new(addr, Answer::Unavailable);
        let url = authorization_url(&registration(), "verifier", "st");
        let browser = async {
            // Answer only once the prompt has already reported that it has no input.
            ui.prompted.notified().await;
            let mut stream = TcpStream::connect(addr).await.unwrap();
            stream
                .write_all(
                    format!(
                        "GET /oauth-callback?code=accepted&state=st HTTP/1.1\r\nHost: {CALLBACK_ADDR}\r\n\r\n"
                    )
                    .as_bytes(),
                )
                .await
                .unwrap();
            let mut response = String::new();
            stream.read_to_string(&mut response).await.unwrap();
            assert!(response.starts_with("HTTP/1.1 200 "), "{response}");
        };
        let (code, ()) = tokio::time::timeout(Duration::from_secs(2), async {
            tokio::join!(authorization_code(listener, &ui, &url, "st"), browser)
        })
        .await
        .unwrap();
        assert_eq!(code.unwrap(), "accepted");
        assert!(ui.opened.load(Ordering::Relaxed));
    }
}
