use std::{
    sync::Arc,
    time::{Duration, Instant},
};

use reqwest::{header, Client, StatusCode};
use serde::Deserialize;
use tokio::sync::Mutex;
use uuid::Uuid;

use crate::error::{CrdlError, Result};

pub const USER_AGENT: &str =
    "Mozilla/5.0 (X11; Linux x86_64; rv:147.0) Gecko/20100101 Firefox/147.0";
/// Public Basic Auth client of the Crunchyroll web app.
pub const WEB_BASIC_AUTH: &str = "bm9haWhkZXZtXzZpeWcwYThsMHE6";
pub const STATIC_ORIGIN: &str = "https://static.crunchyroll.com";
pub const STATIC_REFERER: &str = "https://static.crunchyroll.com/";

#[derive(Debug, Clone)]
struct CachedToken {
    access_token: String,
    expires_at: Instant,
}

#[derive(Debug, Deserialize)]
struct TokenResponse {
    #[serde(default)]
    access_token: String,
    #[serde(default)]
    expires_in: Option<i64>,
}

/// Owns the HTTP client, the `etp_rt` cookie and the cached access
/// token. An expired token is renewed automatically.
pub struct TokenProvider {
    http: Client,
    base_url: String,
    etp_rt: String,
    device_id: String,
    cached: Mutex<Option<CachedToken>>,
}

impl TokenProvider {
    pub fn new(base_url: &str, etp_rt: &str) -> Result<Arc<Self>> {
        Self::new_with_device_id(base_url, etp_rt, None)
    }

    pub fn new_with_device_id(
        base_url: &str,
        etp_rt: &str,
        device_id: Option<&str>,
    ) -> Result<Arc<Self>> {
        let cookie = etp_rt.trim();
        if cookie.is_empty() {
            return Err(CrdlError::Auth(
                "No etp_rt cookie set. Use `crdl auth --etp-rt <cookie>`, the CRUNCHYROLL_ETP_RT environment variable or the crdl config.".into(),
            ));
        }
        if base_url.trim().is_empty() {
            return Err(CrdlError::Config("api_base_url is empty".into()));
        }
        let resolved_device_id = device_id
            .map(str::trim)
            .filter(|id| !id.is_empty())
            .map(ToOwned::to_owned)
            .unwrap_or_else(|| Uuid::new_v4().to_string());
        let http = Client::builder()
            .user_agent(USER_AGENT)
            .connect_timeout(Duration::from_secs(15))
            .read_timeout(Duration::from_secs(45))
            .build()
            .map_err(|e| CrdlError::Download(format!("Could not create HTTP client: {e}")))?;
        Ok(Arc::new(Self {
            http,
            base_url: base_url.trim().trim_end_matches('/').to_string(),
            etp_rt: cookie.to_string(),
            device_id: resolved_device_id,
            cached: Mutex::new(None),
        }))
    }

    pub fn http(&self) -> &Client {
        &self.http
    }

    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    pub fn device_id(&self) -> &str {
        &self.device_id
    }

    /// Returns a valid access token. `force_refresh` forces a new token
    /// request (e.g. after HTTP 401).
    pub async fn token(&self, force_refresh: bool) -> Result<String> {
        // The lock is held across the network call so that concurrent callers
        // do not trigger several token requests at once.
        let mut guard = self.cached.lock().await;
        if !force_refresh {
            if let Some(cached) = guard.as_ref() {
                if Instant::now() < cached.expires_at {
                    return Ok(cached.access_token.clone());
                }
            }
        }
        let fresh = self.fetch_token().await?;
        let token = fresh.access_token.clone();
        *guard = Some(fresh);
        Ok(token)
    }

    async fn fetch_token(&self) -> Result<CachedToken> {
        let url = format!("{}/auth/v1/token", self.base_url);
        let cookie_header = format!("device_id={}; etp_rt={}", self.device_id, self.etp_rt);
        let cookie_value = header::HeaderValue::from_str(&cookie_header)
            .map_err(|_| CrdlError::Auth("etp_rt cookie contains invalid characters".into()))?;
        let form = [
            ("device_id", self.device_id.as_str()),
            ("device_type", "Firefox on Linux"),
            ("grant_type", "etp_rt_cookie"),
        ];
        let response = self
            .http
            .post(&url)
            .timeout(Duration::from_secs(30))
            .header(header::AUTHORIZATION, format!("Basic {WEB_BASIC_AUTH}"))
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .header(header::COOKIE, cookie_value)
            .header(header::USER_AGENT, USER_AGENT)
            .form(&form)
            .send()
            .await
            .map_err(|e| CrdlError::Auth(format!("Token request failed: {e}")))?;

        let status = response.status();
        let body = response
            .text()
            .await
            .map_err(|e| CrdlError::Auth(format!("Could not read token response: {e}")))?;

        if matches!(
            status,
            StatusCode::BAD_REQUEST | StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN
        ) {
            let snippet = body.trim();
            let snippet: String = snippet.chars().take(200).collect();
            return Err(CrdlError::Auth(format!(
                "Crunchyroll rejected the etp_rt cookie (HTTP {}). Cookie expired or wrong? {}",
                status.as_u16(),
                snippet
            )));
        }
        if !status.is_success() {
            let snippet: String = body.trim().chars().take(200).collect();
            return Err(CrdlError::Auth(format!(
                "Token request failed (HTTP {}): {}",
                status.as_u16(),
                snippet
            )));
        }
        let parsed: TokenResponse = serde_json::from_str(&body)
            .map_err(|e| CrdlError::Auth(format!("Token response is not valid JSON: {e}")))?;
        if parsed.access_token.trim().is_empty() {
            return Err(CrdlError::Auth(
                "Token response contained no access_token".into(),
            ));
        }
        let lifetime = parsed.expires_in.unwrap_or(3600).max(60) as u64;
        // 30 second safety margin, but never cache for less than 15 seconds.
        let lifetime = lifetime.saturating_sub(30).max(15);
        Ok(CachedToken {
            access_token: parsed.access_token,
            expires_at: Instant::now() + Duration::from_secs(lifetime),
        })
    }
}

/// Validates a cookie once without storing it.
pub async fn verify_etp_rt(base_url: &str, etp_rt: &str) -> Result<()> {
    verify_etp_rt_with_device_id(base_url, etp_rt, None).await
}

/// Validates a cookie once using the given persistent `device_id` (if set).
pub async fn verify_etp_rt_with_device_id(
    base_url: &str,
    etp_rt: &str,
    device_id: Option<&str>,
) -> Result<()> {
    let provider = TokenProvider::new_with_device_id(base_url, etp_rt, device_id)?;
    provider.token(true).await.map(|_| ())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn device_id_uses_trimmed_override_or_generates_uuid() {
        let custom = TokenProvider::new_with_device_id(
            "https://www.crunchyroll.com",
            "cookie",
            Some("  fixed-device-id  "),
        )
        .unwrap();
        assert_eq!(custom.device_id(), "fixed-device-id");

        let blank =
            TokenProvider::new_with_device_id("https://www.crunchyroll.com", "cookie", Some("   "))
                .unwrap();
        assert!(Uuid::parse_str(blank.device_id()).is_ok());

        let generated = TokenProvider::new("https://www.crunchyroll.com", "cookie").unwrap();
        assert!(Uuid::parse_str(generated.device_id()).is_ok());
    }
}
