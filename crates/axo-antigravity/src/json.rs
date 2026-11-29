//! Untrusted Cloud Code JSON: bounded body reads and serde's missing-or-null defaults.

use serde::{Deserialize, Deserializer, de::DeserializeOwned};

/// The cap on an account (non-inference) response body.
pub(crate) const MAX_RESPONSE_BYTES: usize = 256 * 1024;

/// Read a capped JSON payload without ever retaining reqwest or serde errors containing data.
/// The cap applies to decoded bytes; the request's own timeout bounds the read.
pub(crate) async fn read_json<T: DeserializeOwned>(
    mut response: reqwest::Response,
    max_bytes: usize,
) -> Result<T, &'static str> {
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|error| {
        if error.is_timeout() {
            "response body timed out"
        } else {
            "could not read response body"
        }
    })? {
        if chunk.len() > max_bytes - body.len() {
            return Err("decoded response exceeds byte limit");
        }
        body.extend_from_slice(&chunk);
    }
    serde_json::from_slice(&body).map_err(|error| {
        if error.is_eof() {
            "incomplete JSON response"
        } else {
            "invalid JSON response"
        }
    })
}

/// Protobuf JSON may spell a default field as absent or `null`; pair with `#[serde(default)]`.
pub(crate) fn null_default<'de, D, T>(deserializer: D) -> Result<T, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de> + Default,
{
    Ok(Option::<T>::deserialize(deserializer)?.unwrap_or_default())
}
