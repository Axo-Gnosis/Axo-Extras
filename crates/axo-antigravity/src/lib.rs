//! Antigravity OAuth and Cloud Code inference for hosts with an applicable desktop
//! registration and public CLI build identity. Register with
//! `Models::register(owner, axo_antigravity::provider(http, client, identity)?)`.

use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use axo_ai::{Error, Provider};

mod catalog;
mod cloud_code;
mod json;
mod login;
mod models;
mod project;
mod tools;
mod transport;
mod usage;
mod wire;

pub use cloud_code::CliClientIdentity;
use cloud_code::CloudCodeClient;
pub use transport::encode_request;

#[cfg(test)]
mod tests;

/// The provider id.
pub const PROVIDER: &str = "google-antigravity";
const ACCOUNT_TIMEOUT: Duration = Duration::from_secs(10);
const PROJECT_ID: &str = "projectId";

/// A host's AGY-enabled Google desktop OAuth registration. The registration must accept
/// `http://127.0.0.1:51121/oauth-callback`; this crate does not supply OAuth client credentials.
#[derive(Clone)]
pub struct DesktopOAuthClient {
    client_id: String,
    client_secret: Option<String>,
    scopes: Vec<String>,
}

impl DesktopOAuthClient {
    pub fn new(
        client_id: String,
        client_secret: Option<String>,
        scopes: Vec<String>,
    ) -> Result<Self, Error> {
        let valid_component = |value: &str| {
            !value.is_empty()
                && !value
                    .chars()
                    .any(|ch| ch.is_whitespace() || ch.is_control())
        };
        if !valid_component(&client_id) {
            return Err(Error::Config("Invalid Antigravity OAuth clientId".into()));
        }
        if client_secret
            .as_deref()
            .is_some_and(|secret| !valid_component(secret))
        {
            return Err(Error::Config(
                "Invalid Antigravity OAuth clientSecret".into(),
            ));
        }
        if scopes.is_empty() || !scopes.iter().all(|scope| valid_component(scope)) {
            return Err(Error::Config("Invalid Antigravity OAuth scopes".into()));
        }
        Ok(Self {
            client_id,
            client_secret,
            scopes,
        })
    }
}

impl fmt::Debug for DesktopOAuthClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DesktopOAuthClient").finish_non_exhaustive()
    }
}

/// The provider to pass to `Models::register`. `http` carries the host's client settings
/// (proxy, TLS roots, pool); the provider finalizes it into one dedicated client shared by
/// login, project resolution, model listing, usage and inference, overriding redirects
/// (never followed), retries (none), gzip decoding (on) and the connection deadline.
pub fn provider(
    http: reqwest::ClientBuilder,
    client: DesktopOAuthClient,
    identity: CliClientIdentity,
) -> Result<Provider, Error> {
    let http = http_client(http)?;
    let cloud_code = Arc::new(CloudCodeClient::new(http.clone(), identity));
    Ok(Provider {
        id: PROVIDER.to_owned(),
        models: Vec::new(),
        env: Vec::new(),
        requires_key: true,
        oauth_only: true,
        request_metadata_keys: vec![PROJECT_ID.to_owned()],
        login: Some(Arc::new(login::AntigravityLogin::new(
            http,
            cloud_code.clone(),
            client,
        ))),
        rewrite: None,
        list_models: Some(cloud_code.clone()),
        transport: Some(cloud_code.clone()),
        usage: Some(cloud_code),
    })
}

/// A builder rather than a built client, whose redirect policy could not be enforced: an
/// authenticated request must never follow a redirect away from its fixed origin.
fn http_client(builder: reqwest::ClientBuilder) -> Result<reqwest::Client, Error> {
    Ok(builder
        .redirect(reqwest::redirect::Policy::none())
        .retry(reqwest::retry::never())
        .gzip(true)
        .connect_timeout(ACCOUNT_TIMEOUT)
        .build()?)
}

fn login_required() -> Error {
    Error::LoginRequired {
        provider: PROVIDER.to_owned(),
    }
}
