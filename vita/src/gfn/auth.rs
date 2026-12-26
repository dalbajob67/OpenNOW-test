//! NVIDIA device-code OAuth and token maintenance.
//!
//! The flow and the error taxonomy match the desktop core's `GfnService`
//! (`native/opennow-core/src/gfn.rs`): `device/authorize`, then polling
//! `token` with the `urn:ietf:params:oauth:grant-type:device_code` grant.

use std::fmt;
use std::io::Read;
use std::time::Duration;

use anyhow::{anyhow, bail, Context, Result};
use serde_json::{json, Value};

use super::{
    now_ms, DeviceChallenge, DEVICE_CLIENT_ID, DEVICE_SCOPES, DEVICE_AUTHORIZE_URL,
    DEVICE_USER_AGENT, PLAY_ORIGIN, PLAY_REFERER, Provider, Tokens, User,
};

const MAX_AUTH_RESPONSE_BYTES: usize = 256 * 1024;
const TOKEN_REFRESH_WINDOW_MS: u64 = 10 * 60 * 1000;
const CLIENT_TOKEN_REFRESH_WINDOW_MS: u64 = 5 * 60 * 1000;
const NVIDIA_FILE_ORIGIN: &str = "https://nvfile";

pub enum LoginState {
    Pending { retry_after_ms: u64 },
    Authorized,
    Expired,
    Denied,
    Failed(String),
}

/// Marker kept separate from transport errors. A network failure can mention
/// a revoked token in a diagnostic without proving that the grant was revoked.
#[derive(Debug)]
struct AuthRevoked(String);

/// An upstream HTTP failure. Keeping this marker separate from transport
/// errors lets the revocation classifier use the same message rules as the
/// desktop core without trusting arbitrary network diagnostics.
#[derive(Debug)]
struct AuthUpstream(String);

impl fmt::Display for AuthRevoked {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl std::error::Error for AuthRevoked {}

impl fmt::Display for AuthUpstream {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl std::error::Error for AuthUpstream {}

fn auth_revoked(message: String) -> anyhow::Error {
    anyhow!(AuthRevoked(message))
}

fn auth_upstream(message: String) -> anyhow::Error {
    anyhow!(AuthUpstream(message))
}

impl super::GfnClient {
    /// Starts a device authorization request and returns the short code the
    /// player has to enter at `verification_uri`.
    pub fn start_device_login(&mut self) -> Result<DeviceChallenge> {
        self.provider = self.provider.clone().normalize();
        let form = [
            ("client_id", DEVICE_CLIENT_ID),
            ("scope", DEVICE_SCOPES),
            ("device_id", self.device_id.as_str()),
            ("display_name", "OpenNOW Vita"),
            ("idp_id", self.provider.idp_id.as_str()),
        ];
        let response = self
            .http
            .post(DEVICE_AUTHORIZE_URL)
            .header(reqwest::header::ACCEPT, "application/json, text/plain, */*")
            .header(
                reqwest::header::CONTENT_TYPE,
                "application/x-www-form-urlencoded; charset=UTF-8",
            )
            .header(reqwest::header::ORIGIN, PLAY_ORIGIN)
            .header(reqwest::header::REFERER, PLAY_REFERER)
            .header(reqwest::header::USER_AGENT, DEVICE_USER_AGENT)
            .header("x-device-id", self.device_id.as_str())
            .header("nv-client-id", DEVICE_CLIENT_ID)
            .header("nv-client-streamer", "WEBRTC")
            .header("nv-client-type", "BROWSER")
            .header("nv-client-platform-name", "browser")
            .header("nv-browser-type", "CHROME")
            .header("nv-device-os", "STEAMOS")
            .header("nv-device-type", "CONSOLE")
            .header("nv-device-model", "STEAMDECK")
            .header("nv-device-make", "VALVE")
            .form(&form)
            .send()
            .context("device authorization request failed")?;
        let status = response.status();
        let payload = bounded_auth_json(response)?;
        if !status.is_success() {
            bail!(
                "device authorization failed ({}): {}",
                status,
                payload["error_description"]
                    .as_str()
                    .or_else(|| payload["error"].as_str())
                    .unwrap_or("unknown error")
            );
        }
        let device_code = required_string(&payload, "device_code")?;
        let user_code = required_string(&payload, "user_code")?;
        let _verification_uri = required_string(&payload, "verification_uri")?;
        let verification_uri_complete = required_string(&payload, "verification_uri_complete")?;
        let lifetime = payload["expires_in"]
            .as_u64()
            .filter(|seconds| *seconds > 0 && *seconds <= 3600)
            .unwrap_or(600);
        let interval_seconds = payload["interval"]
            .as_u64()
            .filter(|seconds| *seconds > 0)
            .unwrap_or(5)
            .min(3600);
        Ok(DeviceChallenge {
            device_code,
            user_code,
            verification_uri_complete,
            expires_at: now_ms().saturating_add(lifetime * 1000),
            interval_seconds,
        })
    }

    /// Polls the token endpoint. `Pending` means the player has not approved the
    /// request yet; `Authorized` means tokens are stored and the user is loaded.
    pub fn poll_device_login(&mut self, challenge: &mut DeviceChallenge) -> Result<LoginState> {
        if challenge.expires_at <= now_ms() {
            return Ok(LoginState::Expired);
        }
        let form = [
            ("grant_type", "urn:ietf:params:oauth:grant-type:device_code"),
            ("device_code", challenge.device_code.as_str()),
            ("client_id", DEVICE_CLIENT_ID),
        ];
        let response = self
            .http
            .post(super::TOKEN_URL)
            .header(reqwest::header::ACCEPT, "application/json, text/plain, */*")
            .header(
                reqwest::header::CONTENT_TYPE,
                "application/x-www-form-urlencoded; charset=UTF-8",
            )
            .header(reqwest::header::ORIGIN, PLAY_ORIGIN)
            .header(reqwest::header::REFERER, PLAY_REFERER)
            .header(reqwest::header::USER_AGENT, DEVICE_USER_AGENT)
            .timeout(Duration::from_secs(8))
            .form(&form)
            .send()
            .context("device token exchange failed")?;
        let status = response.status();
        let payload = bounded_auth_json(response)?;
        if challenge.expires_at <= now_ms() {
            return Ok(LoginState::Expired);
        }
        if !status.is_success() {
            let error = payload["error"].as_str().unwrap_or("device_token_error");
            return Ok(match error {
                "authorization_pending" => LoginState::Pending {
                    retry_after_ms: challenge.interval_seconds.saturating_mul(1000),
                },
                "slow_down" => {
                    // OAuth requires the polling interval to increase by five
                    // seconds after every `slow_down`, not just once.
                    challenge.interval_seconds = challenge
                        .interval_seconds
                        .saturating_add(5)
                        .min(3600);
                    LoginState::Pending {
                        retry_after_ms: challenge.interval_seconds.saturating_mul(1000),
                    }
                }
                "expired_token" => LoginState::Expired,
                "access_denied" => LoginState::Denied,
                other => LoginState::Failed(other.to_owned()),
            });
        }
        let access_token = required_string(&payload, "access_token")?;
        let id_token = payload["id_token"].as_str().map(str::to_owned);
        let tokens = Tokens {
            access_token,
            refresh_token: payload["refresh_token"].as_str().map(str::to_owned),
            id_token_expires_at: id_token.as_deref().and_then(received_jwt_expiry),
            id_token,
            expires_at: token_expiry(&payload),
            auth_client_id: DEVICE_CLIENT_ID.to_owned(),
            client_token: payload["client_token"].as_str().map(str::to_owned),
            client_token_expires_at: None,
            client_token_lifetime_ms: None,
        };
        // A client token is an optimization, not a reason to reject an
        // otherwise valid device login. The desktop defers bootstrap failure.
        let tokens = match self.ensure_client_token(tokens.clone()) {
            Ok(tokens) => tokens,
            Err(error) => {
                eprintln!("auth: client-token bootstrap deferred: {error}");
                tokens
            }
        };
        let user = self.fetch_user_with_tokens(&tokens)?;
        self.tokens = Some(tokens);
        self.user = Some(user);
        self.save_session()?;
        Ok(LoginState::Authorized)
    }

    /// Refreshes the session before it expires. The client-token grant is tried
    /// first (the desktop core's preference), then the refresh token.
    pub fn refresh(&mut self) -> Result<()> {
        let Some(tokens) = self.tokens.clone() else {
            bail!("not signed in");
        };
        let mut errors: Vec<anyhow::Error> = Vec::new();
        if let Some(client_token) = tokens.client_token.as_deref().filter(|_| {
            tokens
                .client_token_expires_at
                .is_some_and(|expiry| expiry > now_ms())
        }) {
            let form = [
                ("grant_type", "urn:ietf:params:oauth:grant-type:client_token"),
                ("client_token", client_token),
                ("client_id", tokens.auth_client_id.as_str()),
                (
                    "sub",
                    self.user
                        .as_ref()
                        .map(|user| user.user_id.as_str())
                        .unwrap_or(""),
                ),
            ];
            match self.token_refresh_request(&form, "Client-token refresh failed") {
                Ok(payload) => return self.finish_token_refresh(payload),
                Err(error) => errors.push(error),
            }
        }
        if let Some(refresh_token) = tokens.refresh_token.as_deref() {
            let form = [
                ("grant_type", "refresh_token"),
                ("refresh_token", refresh_token),
                ("client_id", tokens.auth_client_id.as_str()),
            ];
            match self.token_refresh_request(&form, "Refresh-token exchange failed") {
                Ok(payload) => return self.finish_token_refresh(payload),
                Err(error) => errors.push(error),
            }
        }
        if errors.is_empty() {
            bail!("session has no refresh mechanism");
        }
        if errors.iter().all(is_definitive_auth_revocation) {
            return Err(auth_revoked(
                "all refresh mechanisms were revoked".to_owned(),
            ));
        }
        let messages = errors
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join(" | ");
        bail!("{messages}")
    }

    /// Renews an expiring access token, or bootstraps a missing/near-expiry
    /// client token while the access token is still valid. Call this before
    /// catalog and CloudMatch requests, not only from the login screen.
    pub fn refresh_if_needed(&mut self) -> Result<()> {
        let Some(tokens) = self.tokens.clone() else {
            return Ok(());
        };
        let now = now_ms();
        // Catalog and CloudMatch authenticate with `session_token`, which
        // prefers the ID token. Checking only `expires_at` would leave a stale
        // GFNJWT in use even while the access token is still valid.
        let service_expiry = service_token_expiry(&tokens);
        if service_expiry <= now.saturating_add(TOKEN_REFRESH_WINDOW_MS) {
            return match self.refresh() {
                Ok(()) => {
                    let renewed_expiry = self
                        .tokens
                        .as_ref()
                        .map(service_token_expiry)
                        .unwrap_or(0);
                    if renewed_expiry <= now {
                        bail!("renewed service token is already expired; check the system clock");
                    }
                    Ok(())
                }
                Err(error)
                    if service_expiry > now
                        && !is_definitive_auth_revocation(&error) =>
                {
                    // A transient renewal failure must not discard a token
                    // which is still valid, matching the desktop fallback.
                    eprintln!("auth: refresh failed; using unexpired token: {error}");
                    Ok(())
                }
                Err(error) => Err(error),
            };
        }
        let client_token_needed = tokens
            .client_token
            .as_deref()
            .unwrap_or("")
            .is_empty()
            || tokens.client_token_expires_at.is_none_or(|expiry| {
                expiry <= now.saturating_add(CLIENT_TOKEN_REFRESH_WINDOW_MS)
            });
        if client_token_needed {
            match self.ensure_client_token(tokens) {
                Ok(tokens) => {
                    self.tokens = Some(tokens);
                    if let Err(error) = self.save_session() {
                        eprintln!("auth: could not persist renewed client token: {error}");
                    }
                }
                Err(error) => {
                    // The access token is still valid; client-token bootstrap
                    // is an optimization and can be retried next time.
                    eprintln!("auth: client-token refresh deferred: {error}");
                }
            }
        }
        Ok(())
    }

    fn ensure_client_token(&self, mut tokens: Tokens) -> Result<Tokens> {
        if tokens.expires_at <= now_ms() {
            return Ok(tokens);
        }
        if tokens.client_token.is_some()
            && tokens.client_token_expires_at.is_some_and(|expiry| {
                expiry > now_ms().saturating_add(CLIENT_TOKEN_REFRESH_WINDOW_MS)
            })
        {
            return Ok(tokens);
        }
        let response = self
            .http
            .get(super::CLIENT_TOKEN_URL)
            .timeout(Duration::from_secs(5))
            .header(reqwest::header::ACCEPT, "application/json, text/plain, */*")
            .header(
                reqwest::header::AUTHORIZATION,
                format!("Bearer {}", tokens.access_token),
            )
            .header(reqwest::header::ORIGIN, PLAY_ORIGIN)
            .header(reqwest::header::REFERER, PLAY_REFERER)
            .header(reqwest::header::USER_AGENT, DEVICE_USER_AGENT)
            .send()
            .context("client token request failed")?;
        let status = response.status();
        let payload = bounded_auth_json(response)?;
        if !status.is_success() {
            bail!("client token request failed with HTTP {status}");
        }
        let client_token = required_string(&payload, "client_token")?;
        let lifetime = token_lifetime(&payload).unwrap_or(0);
        tokens.client_token = Some(client_token);
        tokens.client_token_expires_at = Some(now_ms().saturating_add(lifetime));
        tokens.client_token_lifetime_ms = Some(lifetime);
        Ok(tokens)
    }

    fn token_refresh_request(&self, form: &[(&str, &str)], context: &str) -> Result<Value> {
        let response = self
            .http
            .post(super::TOKEN_URL)
            .header(reqwest::header::ACCEPT, "application/json, text/plain, */*")
            .header(
                reqwest::header::CONTENT_TYPE,
                "application/x-www-form-urlencoded; charset=UTF-8",
            )
            .header(reqwest::header::ORIGIN, PLAY_ORIGIN)
            .header(reqwest::header::REFERER, PLAY_REFERER)
            .header(reqwest::header::USER_AGENT, DEVICE_USER_AGENT)
            .timeout(Duration::from_secs(5))
            .form(form)
            .send()
            .context(context.to_owned())?;
        let status = response.status();
        let payload = bounded_auth_json(response)?;
        if !status.is_success() {
            // ServiceError::response in the desktop exposes only the small
            // OAuth error allowlist, and only for HTTP 400/401. In particular,
            // do not turn an arbitrary upstream message containing "revoked"
            // (or credentials in another response field) into proof of revocation.
            let detail = oauth_error_detail(status.as_u16(), &payload);
            let message = match detail {
                Some(detail) => format!("{context}: HTTP {status}: {detail}"),
                None => format!("{context}: HTTP {status}"),
            };
            if detail.is_some() {
                return Err(auth_revoked(message));
            }
            return Err(auth_upstream(message));
        }
        Ok(payload)
    }

    fn finish_token_refresh(&mut self, payload: Value) -> Result<()> {
        let access_token = required_string(&payload, "access_token")?;
        let previous = self.tokens.clone().unwrap_or_default();
        let previous_id_token = previous.id_token.clone();
        let previous_client_token = previous.client_token.clone();
        let new_id_token = payload["id_token"].as_str().map(str::to_owned);
        let mut tokens = Tokens {
            access_token,
            refresh_token: payload["refresh_token"]
                .as_str()
                .map(str::to_owned)
                .or(previous.refresh_token.clone()),
            id_token_expires_at: if let Some(token) = new_id_token.as_deref() {
                received_jwt_expiry(token)
            } else {
                previous.id_token_expires_at.or_else(|| {
                    previous_id_token.as_deref().and_then(jwt_expiry)
                })
            },
            id_token: new_id_token.or(previous_id_token),
            expires_at: token_expiry(&payload),
            auth_client_id: if previous.auth_client_id.is_empty() {
                DEVICE_CLIENT_ID.to_owned()
            } else {
                previous.auth_client_id.clone()
            },
            client_token: payload["client_token"]
                .as_str()
                .map(str::to_owned)
                .or(previous_client_token.clone()),
            client_token_expires_at: previous.client_token_expires_at,
            client_token_lifetime_ms: previous.client_token_lifetime_ms,
        };
        if let Some(client_token) = payload["client_token"].as_str() {
            if Some(client_token) != previous_client_token.as_deref() {
                tokens.client_token_expires_at = None;
                tokens.client_token_lifetime_ms = None;
            }
        }
        tokens = match self.ensure_client_token(tokens.clone()) {
            Ok(tokens) => tokens,
            Err(error) => {
                eprintln!("auth: client-token bootstrap deferred: {error}");
                tokens
            }
        };
        let user = match self.fetch_user_with_tokens(&tokens) {
            Ok(user) => user,
            Err(error) => match self.user.clone() {
                Some(user) => user,
                None => return Err(error),
            },
        };
        if self
            .user
            .as_ref()
            .is_some_and(|previous| previous.user_id != user.user_id)
        {
            bail!("refreshed token belongs to a different account");
        }
        self.tokens = Some(tokens);
        self.user = Some(user);
        self.save_session()?;
        Ok(())
    }

    /// Loads the signed-in player's public profile.
    pub fn fetch_user(&mut self) -> Result<User> {
        let tokens = self.token()?.clone();
        let user = self.fetch_user_with_tokens(&tokens)?;
        self.user = Some(user.clone());
        self.save_session()?;
        Ok(user)
    }

    fn fetch_user_with_tokens(&self, tokens: &Tokens) -> Result<User> {
        // The desktop can avoid a userinfo request when the ID token already
        // contains a profile with an email address.
        if let Some(user) = tokens
            .id_token
            .as_deref()
            .or(Some(tokens.access_token.as_str()))
            .and_then(user_from_jwt)
        {
            if user.email.is_some() {
                return Ok(user);
            }
        }
        let response = self
            .http
            .get(super::USERINFO_URL)
            .timeout(Duration::from_secs(5))
            .header(reqwest::header::ACCEPT, "application/json")
            .header(
                reqwest::header::AUTHORIZATION,
                format!("Bearer {}", tokens.access_token),
            )
            .header(reqwest::header::ORIGIN, NVIDIA_FILE_ORIGIN)
            .header(reqwest::header::USER_AGENT, DEVICE_USER_AGENT)
            .send()
            .context("userinfo request failed")?;
        let status = response.status();
        let payload = bounded_auth_json(response)?;
        if !status.is_success() {
            bail!("userinfo failed with HTTP {status}");
        }
        let user_id = required_string(&payload, "sub")?;
        let email = payload["email"].as_str().map(str::to_owned);
        let display_name = payload["preferred_username"]
            .as_str()
            .map(str::to_owned)
            .or_else(|| {
                email
                    .as_deref()
                    .and_then(|address| address.split('@').next())
                    .map(str::to_owned)
            })
            .unwrap_or_else(|| "User".to_owned());
        Ok(User {
            user_id,
            display_name,
            email,
            membership_tier: payload["membership"]["tier"]
                .as_str()
                .or_else(|| payload["membershipTier"].as_str())
                .unwrap_or_default()
                .to_owned(),
        })
    }

    /// Re-reads the provider document so alliance logins get their own
    /// streaming base and IdP.
    pub fn set_provider(&mut self, provider: Provider) {
        self.provider = provider.normalize();
    }
}

fn bounded_auth_json(response: reqwest::blocking::Response) -> Result<Value> {
    let mut bytes = Vec::new();
    response
        .take(MAX_AUTH_RESPONSE_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .context("authentication response could not be read")?;
    if bytes.len() > MAX_AUTH_RESPONSE_BYTES {
        bail!("authentication response exceeds size limit");
    }
    serde_json::from_slice(&bytes).context("authentication response is invalid")
}

fn token_lifetime(payload: &Value) -> Option<u64> {
    payload["expires_in"]
        .as_u64()
        .filter(|seconds| *seconds > 0 && *seconds <= 366 * 24 * 3600)?
        .checked_mul(1000)
}

fn token_expiry(payload: &Value) -> u64 {
    token_lifetime(payload)
        .and_then(|lifetime| now_ms().checked_add(lifetime))
        .unwrap_or(0)
}

fn jwt_claims(token: &str) -> Option<Value> {
    if token.len() > 64 * 1024 {
        return None;
    }
    let mut parts = token.split('.');
    parts.next()?;
    let payload = parts.next()?;
    parts.next()?;
    if parts.next().is_some() {
        return None;
    }
    let decoded = decode_base64url(payload)?;
    serde_json::from_slice(&decoded).ok()
}

fn jwt_expiry(token: &str) -> Option<u64> {
    jwt_claims(token)?["exp"].as_u64()?.checked_mul(1000)
}

fn received_jwt_expiry(token: &str) -> Option<u64> {
    let claims = jwt_claims(token)?;
    let expiry = claims["exp"].as_u64()?;
    let lifetime = claims["iat"]
        .as_u64()
        .and_then(|issued| expiry.checked_sub(issued))
        .and_then(|seconds| token_lifetime(&json!({ "expires_in": seconds })));
    match lifetime {
        Some(lifetime) => now_ms().checked_add(lifetime),
        None => expiry.checked_mul(1000),
    }
}

fn user_from_jwt(token: &str) -> Option<User> {
    let payload = jwt_claims(token)?;
    let user_id = payload["sub"].as_str()?.to_owned();
    let email = payload["email"].as_str().map(str::to_owned);
    let display_name = payload["preferred_username"]
        .as_str()
        .map(str::to_owned)
        .or_else(|| {
            email
                .as_deref()
                .and_then(|address| address.split('@').next())
                .map(str::to_owned)
        })
        .unwrap_or_else(|| "User".to_owned());
    Some(User {
        user_id,
        display_name,
        email,
        membership_tier: payload["gfn_tier"].as_str().unwrap_or_default().to_owned(),
    })
}

/// Decodes the unpadded URL-safe base64 used by JWTs. Keeping this small
/// decoder local avoids another runtime dependency on the Vita toolchain.
fn decode_base64url(encoded: &str) -> Option<Vec<u8>> {
    if encoded.len() % 4 == 1 {
        return None;
    }
    let mut decoded = Vec::with_capacity(encoded.len() * 3 / 4);
    let mut accumulator = 0_u32;
    let mut bits = 0_u32;
    for byte in encoded.bytes() {
        let value = match byte {
            b'A'..=b'Z' => byte - b'A',
            b'a'..=b'z' => byte - b'a' + 26,
            b'0'..=b'9' => byte - b'0' + 52,
            b'-' => 62,
            b'_' => 63,
            _ => return None,
        };
        accumulator = (accumulator << 6) | u32::from(value);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            decoded.push((accumulator >> bits) as u8);
            accumulator &= (1_u32 << bits) - 1;
        }
    }
    // Non-zero unused bits are not a canonical base64url payload.
    (accumulator == 0).then_some(decoded)
}

/// Expiry of the token used by `GFNJWT` service requests. The ID token has an
/// independent lifetime from the OAuth access token.
fn service_token_expiry(tokens: &Tokens) -> u64 {
    tokens.id_token.as_deref().map_or(tokens.expires_at, |token| {
        tokens
            .id_token_expires_at
            .or_else(|| jwt_expiry(token))
            .unwrap_or(0)
    })
}

fn oauth_error_detail<'a>(status: u16, payload: &'a Value) -> Option<&'a str> {
    payload["error"]
        .as_str()
        .filter(|_| matches!(status, 400 | 401))
        .filter(|error| {
            matches!(*error, "invalid_grant" | "invalid_token" | "token_revoked")
        })
}

fn is_definitive_auth_revocation(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| {
        if cause.downcast_ref::<AuthRevoked>().is_some() {
            return true;
        }
        cause
            .downcast_ref::<AuthUpstream>()
            .is_some_and(|upstream| {
                let message = upstream.0.to_ascii_lowercase();
                message.contains("invalid_grant")
                    || message.contains("invalid_token")
                    || message.contains("token_revoked")
                    || message.contains("revoked")
            })
    })
}

fn required_string(payload: &Value, key: &str) -> Result<String> {
    payload[key]
        .as_str()
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
        .ok_or_else(|| anyhow!("response is missing {key}"))
}

/// Convenience for callers that only need a JSON body.
pub fn empty_body() -> Value {
    json!({})
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn token_lifetime_is_bounded_and_converted_to_milliseconds() {
        assert_eq!(token_lifetime(&json!({"expires_in": 3600})), Some(3_600_000));
        assert_eq!(token_lifetime(&json!({"expires_in": 0})), None);
        assert_eq!(
            token_lifetime(&json!({"expires_in": 366 * 24 * 3600 + 1})),
            None
        );
        assert_eq!(token_lifetime(&json!({})), None);
    }

    #[test]
    fn service_token_expiry_tracks_the_id_token_independently() {
        let mut tokens = Tokens {
            access_token: "access".to_owned(),
            expires_at: 1_000,
            ..Tokens::default()
        };
        assert_eq!(service_token_expiry(&tokens), 1_000);
        tokens.id_token = Some("e30.eyJleHAiOjE3MDAwMDAwMDB9.signature".to_owned());
        assert_eq!(service_token_expiry(&tokens), 1_700_000_000_000);
        tokens.id_token_expires_at = Some(2_000);
        assert_eq!(service_token_expiry(&tokens), 2_000);
    }

    #[test]
    fn revocation_requires_the_typed_oauth_failure() {
        assert!(is_definitive_auth_revocation(&auth_revoked(
            "invalid_grant".to_owned()
        )));
        assert!(is_definitive_auth_revocation(&auth_upstream(
            "token has been revoked by the user".to_owned()
        )));
        assert!(is_definitive_auth_revocation(&auth_upstream(
            "upstream returned invalid_token".to_owned()
        )));
        assert!(!is_definitive_auth_revocation(&auth_upstream(
            "temporarily unavailable".to_owned()
        )));
        assert!(!is_definitive_auth_revocation(&anyhow!(
            "network failure while checking revoked token"
        )));
        assert_eq!(
            oauth_error_detail(400, &json!({"error":"invalid_grant"})),
            Some("invalid_grant")
        );
        assert_eq!(
            oauth_error_detail(503, &json!({"error":"invalid_grant"})),
            None
        );
        assert_eq!(
            oauth_error_detail(400, &json!({"error":"revoked"})),
            None
        );
    }

    #[test]
    fn jwt_claims_and_expiry_use_url_safe_payloads() {
        let token = "e30.eyJleHAiOjE3MDAwMDAwMDB9.signature";
        assert_eq!(jwt_expiry(token), Some(1_700_000_000_000));
        let profile = "e30.eyJzdWIiOiIxMjMiLCJlbWFpbCI6ImFAZXhhbXBsZS5jb20iLCJwcmVmZXJyZWRfdXNlcm5hbWUiOiJBbGljZSIsImdmbl90aWVyIjoiRlJFRSJ9.signature";
        let user = user_from_jwt(profile).unwrap();
        assert_eq!(user.user_id, "123");
        assert_eq!(user.display_name, "Alice");
        assert_eq!(user.membership_tier, "FREE");
        assert!(jwt_claims("not-a-jwt").is_none());
        assert!(decode_base64url("a").is_none());
        assert!(decode_base64url("====").is_none());
    }
}
