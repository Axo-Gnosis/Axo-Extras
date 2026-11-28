//! The authenticated request boundary for the fixed Cloud Code origin.

use axo_ai::{Error, ModelAuth};
use reqwest::header::{ACCEPT_ENCODING, AUTHORIZATION, HeaderValue, USER_AGENT};
use reqwest::{Method, Request, RequestBuilder, Response};
use serde_json::json;

use crate::project::request_project;
use crate::{ACCOUNT_TIMEOUT, login_required};

pub(crate) const CLOUD_CODE_ORIGIN: &str = "https://daily-cloudcode-pa.googleapis.com";

/// A host-supplied public Antigravity CLI build, reported only to Cloud Code.
#[derive(Clone, Debug)]
pub struct CliClientIdentity(HeaderValue);

impl CliClientIdentity {
    /// Version must be 1–64 ASCII bytes, start with a digit, and contain only
    /// letters, digits, `.`, `-`, `+`, or `_`. The changelist must be positive.
    /// Supported targets are Linux, macOS and Windows on x86-64 or ARM64.
    pub fn new(version: String, changelist: u64) -> Result<Self, Error> {
        if version.len() > 64
            || !version.as_bytes().first().is_some_and(u8::is_ascii_digit)
            || !version
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b".-+_".contains(&byte))
        {
            return Err(Error::Config("Invalid Antigravity CLI version".into()));
        }
        if changelist == 0 {
            return Err(Error::Config("Invalid Antigravity CLI changelist".into()));
        }
        let os = match std::env::consts::OS {
            "linux" => "linux",
            "macos" => "darwin",
            "windows" => "windows",
            os => {
                return Err(Error::Config(format!(
                    "Unsupported Antigravity CLI OS: {os}"
                )));
            }
        };
        let arch = match std::env::consts::ARCH {
            "x86_64" => "amd64",
            "aarch64" => "arm64",
            arch => {
                return Err(Error::Config(format!(
                    "Unsupported Antigravity CLI architecture: {arch}"
                )));
            }
        };
        // The build uses only the allowlisted version, our platform literals and a u64.
        Ok(Self(
            HeaderValue::from_str(&format!(
                "antigravity/cli/{version} (aidev_client; os_type={os}; arch={arch}; cl={changelist}; auth_method=consumer)"
            ))
            .expect("validated CLI identity is a valid header value"),
        ))
    }
}

pub(crate) struct CloudCodeClient {
    http: reqwest::Client,
    identity: CliClientIdentity,
}

impl CloudCodeClient {
    pub(crate) fn new(http: reqwest::Client, identity: CliClientIdentity) -> Self {
        Self { http, identity }
    }

    pub(crate) fn request(
        &self,
        method: Method,
        path: &str,
        token: &str,
    ) -> Result<RequestBuilder, Error> {
        Ok(self
            .http
            .request(method, format!("{CLOUD_CODE_ORIGIN}/{path}"))
            .header(USER_AGENT, self.identity.0.clone())
            .header(ACCEPT_ENCODING, "gzip")
            .header(AUTHORIZATION, bearer(token)?))
    }

    /// Cloud Code account queries omit the project member for projectless credentials.
    pub(crate) fn account_request(
        &self,
        path: &str,
        auth: &ModelAuth,
    ) -> Result<RequestBuilder, Error> {
        let project = request_project(&auth.credential_metadata)?;
        let token = auth.api_key.as_deref().ok_or_else(login_required)?;
        let body = project.map_or_else(|| json!({}), |project| json!({"project": project}));
        Ok(self
            .request(Method::POST, path, token)?
            .timeout(ACCOUNT_TIMEOUT)
            .json(&body))
    }

    pub(crate) async fn execute(&self, request: Request) -> reqwest::Result<Response> {
        self.http.execute(request).await
    }
}

fn bearer(token: &str) -> Result<HeaderValue, Error> {
    if token.is_empty() {
        return Err(login_required());
    }
    if !token.bytes().all(|byte| byte.is_ascii_graphic()) {
        return Err(Error::Auth("Invalid Antigravity access token".into()));
    }
    let mut header = HeaderValue::from_str(&format!("Bearer {token}"))
        .map_err(|_| Error::Auth("Invalid Antigravity access token".into()))?;
    header.set_sensitive(true);
    Ok(header)
}
