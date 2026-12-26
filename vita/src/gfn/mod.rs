//! GeForce NOW account, catalog and CloudMatch session services.
//!
//! Endpoint URLs, header profiles and request bodies follow the desktop core
//! in `native/opennow-core` (`gfn.rs`, `cloudmatch.rs`) and the wire contract
//! in `docs/core-protocol.md`. The Vita client is deliberately synchronous:
//! `reqwest::blocking` keeps the homebrew main loop single-threaded and makes
//! the login/session state machine easy to reason about on a console.

pub mod auth;
pub mod catalog;
pub mod cloudmatch;
pub mod input_proto;
pub mod media;
pub mod peer;
pub mod sdp;
pub mod signaling;

use std::net::ToSocketAddrs;
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{anyhow, bail, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use url::Url;

/// OAuth client id the desktop core uses for the device-code flow.
pub const DEVICE_CLIENT_ID: &str = "q61ddeJrVt7O90Nl-P-N7I36yctih4Ml6FyXLrb6j-U";
pub const DEVICE_SCOPES: &str = "openid consent email tk_client age";
/// CloudMatch/LCARS client id.
pub const LCARS_CLIENT_ID: &str = "ec7e38d4-03af-4b58-b131-cfb0495903ab";
pub const GFN_CLIENT_VERSION: &str = "2.0.87.131";

pub const DEVICE_AUTHORIZE_URL: &str = "https://login.nvidia.com/device/authorize";
pub const TOKEN_URL: &str = "https://login.nvidia.com/token";
pub const CLIENT_TOKEN_URL: &str = "https://login.nvidia.com/client_token";
pub const USERINFO_URL: &str = "https://login.nvidia.com/userinfo";
pub const GRAPHQL_URL: &str = "https://games.geforce.com/graphql";
pub const SERVICE_URLS_ENDPOINT: &str = "https://pcs.geforcenow.com/v1/serviceUrls";
pub const DEFAULT_STREAMING_BASE: &str = "https://prod.cloudmatchbeta.nvidiagrid.net/";
pub const DEFAULT_STUN_SERVER: &str = "stun:s1.stun.gamestream.nvidia.com:19308";

const DIGEVO_IDP_ID: &str = "IsvVBA3Aj8KZ7gwwuRUhB6-tOF2o2F1wncD-XjYv100";
const DIGEVO_STALE_HOST: &str = "prod.dig.geforcenow.nvidiagrid.net";
const DIGEVO_FALLBACK_URL: &str = "https://latam-west.dig.geforcenow.nvidiagrid.net/";

/// Browser-profile user agent used for the OAuth device flow.
pub const DEVICE_USER_AGENT: &str = "Mozilla/5.0 (X11; Linux x86_64; Steam Deck) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/128.0.0.0 Safari/537.36";
/// LCARS desktop identity used for catalog calls.
pub const GFN_USER_AGENT: &str = "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/128.0.0.0 Safari/537.36 NVIDIACEFClient/HEAD/7b92719716 GFN-PC/2.0.87.131";
/// Native CloudMatch/Bifrost identity.
pub const BIFROST_USER_AGENT: &str = "GFN-PC/30.0 (Linux) BifrostClientSDK/4.9 (38495286)";
/// Kept for artwork requests, which use the LCARS profile rather than Bifrost.
pub const NATIVE_USER_AGENT: &str = GFN_USER_AGENT;
/// The desktop browser identity is needed when an NVIDIA request explicitly
/// asks for WebRTC instead of an RTSPS-only native seat. Alliance providers keep
/// the native CloudMatch identity.
pub const WEBRTC_USER_AGENT: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/150.0.0.0 Safari/537.36";

pub const PLAY_ORIGIN: &str = "https://play.geforcenow.com";
pub const PLAY_REFERER: &str = "https://play.geforcenow.com/";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VideoCodec {
    H264,
    H265,
    Av1,
}

impl Default for VideoCodec {
    fn default() -> Self { Self::H264 }
}

impl VideoCodec {
    pub const fn label(self) -> &'static str {
        match self {
            Self::H264 => "h264",
            Self::H265 => "h265",
            Self::Av1 => "av1",
        }
    }

    pub const fn profile_label(self) -> &'static str {
        match self {
            Self::H264 => "H264",
            Self::H265 => "H265",
            Self::Av1 => "AV1",
        }
    }

    pub fn from_profile(value: &str) -> Option<Self> {
        match value.trim().to_ascii_uppercase().as_str() {
            "H264" | "AVC" => Some(Self::H264),
            "H265" | "HEVC" => Some(Self::H265),
            "AV1" => Some(Self::Av1),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ColorQuality {
    EightBit420,
    EightBit444,
    TenBit420,
    TenBit444,
}

impl Default for ColorQuality {
    fn default() -> Self { Self::EightBit420 }
}

impl ColorQuality {
    pub const fn bit_depth(self) -> u8 {
        match self {
            Self::EightBit420 | Self::EightBit444 => 8,
            Self::TenBit420 | Self::TenBit444 => 10,
        }
    }

    pub const fn protocol_name(self) -> &'static str {
        match self {
            Self::EightBit420 => "8bit_420",
            Self::EightBit444 => "8bit_444",
            Self::TenBit420 => "10bit_420",
            Self::TenBit444 => "10bit_444",
        }
    }

    pub const fn is_444(self) -> bool {
        matches!(self, Self::EightBit444 | Self::TenBit444)
    }

    pub fn from_protocol_name(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "8bit_420" => Some(Self::EightBit420),
            "8bit_444" => Some(Self::EightBit444),
            "10bit_420" => Some(Self::TenBit420),
            "10bit_444" => Some(Self::TenBit444),
            _ => None,
        }
    }

    pub fn from_bit_depth_chroma(depth: i64, chroma: i64) -> Option<Self> {
        match (depth, chroma) {
            (8, 0) => Some(Self::EightBit420),
            (8, 1) => Some(Self::EightBit444),
            (10, 0) => Some(Self::TenBit420),
            (10, 1) => Some(Self::TenBit444),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StreamConfig {
    pub codec: VideoCodec,
    pub color_quality: ColorQuality,
    pub hdr: bool,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub bitrate_bps: u32,
}

impl Default for StreamConfig {
    fn default() -> Self {
        Self {
            codec: VideoCodec::H264,
            color_quality: ColorQuality::EightBit420,
            hdr: false,
            width: 960,
            height: 540,
            fps: 30,
            bitrate_bps: 4_000_000,
        }
    }
}

impl StreamConfig {
    /// Applies the desktop core's WebRTC compatibility allocation policy.
    /// CloudMatch does not receive a codec field; this policy determines the
    /// local profile that is retained for the later NVST/WebRTC handshake.
    pub fn webrtc_compatibility(mut self) -> Self {
        let hevc = self.codec == VideoCodec::H265;
        if !hevc {
            self.codec = VideoCodec::H264;
            self.color_quality = ColorQuality::EightBit420;
            if self.width == 0
                || self.height == 0
                || self.width > 1920
                || self.height > 1080
            {
                self.width = 1920;
                self.height = 1080;
            }
        } else {
            self.color_quality = match self.color_quality {
                ColorQuality::TenBit420 | ColorQuality::TenBit444 => ColorQuality::TenBit420,
                _ => ColorQuality::EightBit420,
            };
            if self.width == 0 || self.height == 0 {
                self.width = 1920;
                self.height = 1080;
            }
        }
        let fps = if self.fps == 0 { 60 } else { self.fps };
        self.fps = fps.clamp(30, if hevc { 360 } else { 60 });
        self.hdr = false;
        self
    }

    pub fn validate(&self) -> Result<()> {
        let (maximum_width, maximum_height) = match self.codec {
            VideoCodec::H264 => (1920, 1080),
            VideoCodec::H265 | VideoCodec::Av1 => (3840, 2160),
        };
        if self.width == 0
            || self.height == 0
            || self.width > maximum_width
            || self.height > maximum_height
            || self.width % 2 != 0
            || self.height % 2 != 0
        {
            bail!(
                "stream dimensions must be positive, even, and at most {maximum_width}x{maximum_height}"
            );
        }
        let maximum_fps = match self.codec {
            VideoCodec::H265 => 360,
            VideoCodec::H264 | VideoCodec::Av1 => 240,
        };
        if !(1..=maximum_fps).contains(&self.fps) {
            bail!("stream frame rate must be between 1 and {maximum_fps} fps");
        }
        if self.bitrate_bps < 100_000 {
            bail!("stream bitrate is too low");
        }
        Ok(())
    }
}

pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|value| value.as_millis() as u64)
        .unwrap_or_default()
}

pub fn random_hex(bytes: usize) -> String {
    let mut buffer = vec![0_u8; bytes];
    if getrandom::getrandom(&mut buffer).is_err() {
        // Fall back to the clock so login still works on a bare toolchain.
        let seed = now_ms() ^ (std::process::id() as u64) << 17;
        for (index, slot) in buffer.iter_mut().enumerate() {
            *slot = ((seed >> ((index % 8) * 8)) & 0xff) as u8;
        }
    }
    buffer.iter().map(|byte| format!("{byte:02x}")).collect()
}

pub fn random_uuid() -> String {
    let hex = random_hex(16);
    format!(
        "{}-{}-{}-{}-{}",
        &hex[0..8],
        &hex[8..12],
        &hex[12..16],
        &hex[16..20],
        &hex[20..32]
    )
}

pub fn session_file() -> PathBuf {
    if let Some(path) = std::env::var_os("OPENNOW_VITA_SESSION") {
        return PathBuf::from(path);
    }
    #[cfg(target_os = "vita")]
    {
        PathBuf::from("ux0:data/opennow-vita/session.json")
    }
    #[cfg(not(target_os = "vita"))]
    {
        // Host-side protocol tests must not write into the source checkout.
        std::env::temp_dir().join("opennow-vita-session.json")
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct Tokens {
    pub access_token: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub refresh_token: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id_token: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id_token_expires_at: Option<u64>,
    #[serde(default)]
    pub expires_at: u64,
    #[serde(default)]
    pub auth_client_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub client_token: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_token_expires_at: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_token_lifetime_ms: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct User {
    #[serde(default)]
    pub user_id: String,
    #[serde(default)]
    pub display_name: String,
    #[serde(default)]
    pub email: Option<String>,
    #[serde(default)]
    pub membership_tier: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Provider {
    #[serde(default = "default_idp_id")]
    pub idp_id: String,
    #[serde(default)]
    pub code: String,
    #[serde(default)]
    pub display_name: String,
    #[serde(default = "default_streaming_base")]
    pub streaming_service_url: String,
}

fn default_idp_id() -> String {
    // NVIDIA's default IdP, from the desktop core's DEFAULT_IDP_ID.
    "PDiAhv2kJTFeQ7WOPqiQ2tRZ7lGhR2X11dXvM4TZSxg".to_owned()
}

fn default_streaming_base() -> String {
    DEFAULT_STREAMING_BASE.to_owned()
}

impl Default for Provider {
    fn default() -> Self {
        Self {
            idp_id: default_idp_id(),
            code: "NVIDIA".to_owned(),
            display_name: "NVIDIA".to_owned(),
            streaming_service_url: default_streaming_base(),
        }
    }
}

impl Provider {
    /// Applies the same provider normalization as the desktop core. The
    /// fallback is DNS-only; an HTTP or TLS failure must not change regions.
    pub fn normalize(mut self) -> Self {
        self.streaming_service_url = effective_provider_url(&self);
        if !self.streaming_service_url.ends_with('/') {
            self.streaming_service_url.push('/');
        }
        self
    }

    /// `streamingServiceUrl` always ends with `/` in the provider document; the
    /// core joins relative `v2/...` paths against it.
    pub fn streaming_base(&self) -> Result<String> {
        let raw = effective_provider_url(self);
        trusted_streaming_base(&raw)
            .map(|url| url.to_string())
            .map_err(|error| anyhow!("{error}"))
    }
}

fn host_resolves(host: &str) -> bool {
    format!("{host}:443")
        .to_socket_addrs()
        .is_ok_and(|mut addresses| addresses.next().is_some())
}

fn effective_provider_url(provider: &Provider) -> String {
    effective_provider_url_with(provider, host_resolves)
}

fn effective_provider_url_with(
    provider: &Provider,
    resolves: impl Fn(&str) -> bool,
) -> String {
    let raw = provider.streaming_service_url.trim();
    let host = Url::parse(raw)
        .ok()
        .and_then(|url| url.host_str().map(str::to_owned))
        .unwrap_or_default();
    let fallback = provider.idp_id == DIGEVO_IDP_ID && host.eq_ignore_ascii_case(DIGEVO_STALE_HOST);
    if fallback && !resolves(&host) {
        eprintln!(
            "provider: {} discovery endpoint is unreachable; using fallback {}",
            provider.code, DIGEVO_FALLBACK_URL
        );
        DIGEVO_FALLBACK_URL.to_owned()
    } else {
        raw.to_owned()
    }
}

/// Only public HTTPS CloudMatch endpoints are accepted. In particular, a
/// discovery response must not be able to redirect bearer tokens to a local
/// service, a private address, or a URL containing credentials.
fn trusted_streaming_base(raw: &str) -> std::result::Result<Url, String> {
    let mut url = Url::parse(raw.trim()).map_err(|_| "invalid CloudMatch endpoint".to_owned())?;
    if url.scheme() != "https"
        || !url.username().is_empty()
        || url.password().is_some()
        || url.port().is_some_and(|port| port != 443)
        || !url.host().is_some_and(public_session_host)
    {
        return Err("untrusted CloudMatch endpoint".to_owned());
    }
    url.set_path("/");
    url.set_query(None);
    url.set_fragment(None);
    Ok(url)
}

fn public_session_host(host: url::Host<&str>) -> bool {
    match host {
        url::Host::Domain(name) => name.contains('.') && !name.ends_with(".local"),
        url::Host::Ipv4(address) => public_session_ipv4(address),
        url::Host::Ipv6(address) => address.to_ipv4_mapped().map_or_else(
            || {
                !address.is_loopback()
                    && !address.is_unicast_link_local()
                    && !address.is_unspecified()
                    && !address.is_unique_local()
                    && !address.is_multicast()
            },
            public_session_ipv4,
        ),
    }
}

fn public_session_ipv4(address: std::net::Ipv4Addr) -> bool {
    let octets = address.octets();
    !address.is_private()
        && !address.is_loopback()
        && !address.is_link_local()
        && !address.is_unspecified()
        && !address.is_broadcast()
        && !address.is_multicast()
        && octets[0] != 0
        && octets[0] < 240
        && !(octets[0] == 100 && (64..=127).contains(&octets[1]))
}

#[derive(Debug, Clone)]
pub struct DeviceChallenge {
    pub device_code: String,
    pub user_code: String,
    pub verification_uri_complete: String,
    pub expires_at: u64,
    pub interval_seconds: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct Session {
    #[serde(default)]
    pub session_id: String,
    #[serde(default)]
    pub app_id: String,
    #[serde(default)]
    pub status: i64,
    #[serde(default)]
    pub phase: String,
    #[serde(default)]
    pub queue_position: i64,
    #[serde(default)]
    pub signaling_url: Option<String>,
    #[serde(default)]
    pub server_ip: String,
    #[serde(default)]
    pub control_base: String,
    #[serde(default)]
    pub transport_mode: String,
    /// Whether the next signaling connection should reuse the existing seat.
    /// This is a normalized session property, not necessarily present in the
    /// latest raw CloudMatch poll response.
    #[serde(default)]
    pub signaling_reconnect: bool,
    #[serde(default)]
    pub ice_servers: Vec<Value>,
    #[serde(default)]
    pub connection_info: Vec<Value>,
    #[serde(default)]
    pub media_connection_info: Option<Value>,
    /// Normalized stream profile retained across allocation polls. Poll
    /// responses are allowed to omit request/finalized feature metadata.
    #[serde(default)]
    pub negotiated_stream_profile: Value,
    #[serde(default)]
    pub hdr_downgrade: Value,
    #[serde(default)]
    pub catalog_app_id: Option<String>,
    #[serde(default)]
    pub seat_setup_step: Option<i64>,
    #[serde(default)]
    pub raw: Value,
}

impl Session {
    /// CloudMatch status 2 is ready and status 3 is streaming. Status 7 is a
    /// terminal session, not a seated session.
    pub fn is_ready(&self) -> bool {
        matches!(self.status, 2 | 3)
    }

    pub fn is_finished(&self) -> bool {
        self.status == 7
    }

    pub fn can_start_webrtc(&self) -> bool {
        self.is_ready()
            && self.transport_mode == "webrtc"
            && self.signaling_url.is_some()
    }

    /// Reconstructs the stream format retained by CloudMatch. Missing profile
    /// fields fall back to the Vita defaults so older saved sessions remain
    /// usable.
    pub fn stream_config(&self) -> StreamConfig {
        let profile = &self.negotiated_stream_profile;
        let codec = profile["codec"]
            .as_str()
            .and_then(VideoCodec::from_profile)
            .unwrap_or_default();
        let color_quality = profile["colorQuality"]
            .as_str()
            .and_then(ColorQuality::from_protocol_name)
            .or_else(|| {
                ColorQuality::from_bit_depth_chroma(
                    profile["bitDepth"].as_i64()?,
                    profile["chromaFormat"].as_i64()?,
                )
            })
            .unwrap_or_default();
        let mut config = StreamConfig {
            codec,
            color_quality,
            hdr: profile["enableHdr"].as_bool().unwrap_or(false),
            ..StreamConfig::default()
        };
        let resolution = profile["resolution"]
            .as_str()
            .and_then(parse_profile_resolution);
        if let Some((width, height)) = resolution {
            config.width = width;
            config.height = height;
        } else {
            // Older saved sessions may only have the separate fields. Prefer
            // the canonical resolution whenever the server supplied it.
            if let Some(width) = session_profile_u32(&profile["width"]) {
                config.width = width;
            }
            if let Some(height) = session_profile_u32(&profile["height"]) {
                config.height = height;
            }
        }
        if let Some(fps) = session_profile_u32(&profile["fps"]).filter(|fps| *fps > 0) {
            config.fps = fps;
        }
        config
    }
}

fn session_profile_u32(value: &Value) -> Option<u32> {
    value
        .as_u64()
        .and_then(|value| u32::try_from(value).ok())
        .or_else(|| {
            value
                .as_i64()
                .and_then(|value| u32::try_from(value).ok())
        })
}

fn parse_profile_resolution(value: &str) -> Option<(u32, u32)> {
    let normalized = value.trim().to_ascii_lowercase();
    let (width, height) = normalized.split_once('x')?;
    let width = width.parse::<u32>().ok()?;
    let height = height.parse::<u32>().ok()?;
    (width > 0 && height > 0).then_some((width, height))
}

pub struct GfnClient {
    pub http: reqwest::blocking::Client,
    pub device_id: String,
    pub tokens: Option<Tokens>,
    pub user: Option<User>,
    pub provider: Provider,
    pub vpc_id: Option<String>,
}

impl GfnClient {
    pub fn new() -> Result<Self> {
        let http = reqwest::blocking::Client::builder()
            .timeout(std::time::Duration::from_secs(20))
            .build()
            .context("could not build the HTTP client")?;
        let mut client = Self {
            http,
            device_id: random_hex(16),
            tokens: None,
            user: None,
            provider: Provider::default(),
            vpc_id: None,
        };
        client.load_session();
        Ok(client)
    }

    pub fn is_signed_in(&self) -> bool {
        self.tokens.is_some() && self.user.is_some()
    }

    /// Restores `ux0:data/opennow-vita/session.json`. A missing or corrupt file
    /// is not an error; the user simply has to sign in again.
    pub fn load_session(&mut self) {
        let path = session_file();
        let Ok(raw) = std::fs::read_to_string(&path) else {
            return;
        };
        let Ok(saved) = serde_json::from_str::<SavedSession>(&raw) else {
            return;
        };
        self.device_id = saved.device_id;
        self.tokens = Some(saved.tokens);
        self.user = Some(saved.user);
        self.provider = saved.provider;
    }

    pub fn save_session(&self) -> Result<()> {
        let (Some(tokens), Some(user)) = (&self.tokens, &self.user) else {
            return Ok(());
        };
        let path = session_file();
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("could not create {}", parent.display()))?;
        }
        let saved = SavedSession {
            device_id: self.device_id.clone(),
            tokens: tokens.clone(),
            user: user.clone(),
            provider: self.provider.clone(),
        };
        std::fs::write(&path, serde_json::to_string(&saved)?)
            .with_context(|| format!("could not write {}", path.display()))?;
        Ok(())
    }

    pub fn clear_session(&mut self) {
        self.tokens = None;
        self.user = None;
        self.vpc_id = None;
        let _ = std::fs::remove_file(session_file());
    }

    pub fn token(&self) -> Result<&Tokens> {
        self.tokens.as_ref().ok_or_else(|| anyhow!("not signed in"))
    }

    /// The CloudMatch session token is the id_token when present, otherwise the
    /// access token (matches `session_token` in the desktop core).
    pub fn session_token(&self) -> Result<String> {
        let tokens = self.token()?;
        Ok(tokens
            .id_token
            .clone()
            .filter(|value| !value.is_empty())
            .unwrap_or_else(|| tokens.access_token.clone()))
    }

    /// Headers shared by catalog and CloudMatch calls (`lcars_headers`).
    pub fn native_headers(&self) -> Result<reqwest::header::HeaderMap> {
        let token = self.session_token()?;
        let mut headers = reqwest::header::HeaderMap::new();
        headers.insert(
            reqwest::header::ACCEPT,
            reqwest::header::HeaderValue::from_static("application/json, text/plain, */*"),
        );
        headers.insert(
            reqwest::header::AUTHORIZATION,
            reqwest::header::HeaderValue::from_str(&format!("GFNJWT {token}"))
                .map_err(|_| anyhow!("session token contains invalid header bytes"))?,
        );
        headers.insert(
            "nv-client-id",
            reqwest::header::HeaderValue::from_static(LCARS_CLIENT_ID),
        );
        headers.insert(
            "nv-client-type",
            reqwest::header::HeaderValue::from_static("NATIVE"),
        );
        headers.insert(
            "nv-client-version",
            reqwest::header::HeaderValue::from_static(GFN_CLIENT_VERSION),
        );
        headers.insert(
            "nv-client-streamer",
            reqwest::header::HeaderValue::from_static("NVIDIA-CLASSIC"),
        );
        headers.insert(
            "nv-device-os",
            reqwest::header::HeaderValue::from_static("LINUX"),
        );
        headers.insert(
            "nv-device-type",
            reqwest::header::HeaderValue::from_static("DESKTOP"),
        );
        headers.insert(
            "nv-device-make",
            reqwest::header::HeaderValue::from_static("GENERIC"),
        );
        headers.insert(
            "nv-device-model",
            reqwest::header::HeaderValue::from_static("PC"),
        );
        headers.insert(
            "x-device-id",
            reqwest::header::HeaderValue::from_str(&self.device_id)
                .map_err(|_| anyhow!("device id contains invalid header bytes"))?,
        );
        headers.insert(
            "x-nv-client-identity",
            reqwest::header::HeaderValue::from_static("GFN-PC"),
        );
        headers.insert(
            reqwest::header::USER_AGENT,
            reqwest::header::HeaderValue::from_static(GFN_USER_AGENT),
        );
        Ok(headers)
    }

    /// Base headers for CloudMatch's native/Bifrost profile. The WebRTC
    /// compatibility branch in `cloudmatch` overrides these with the browser
    /// identity required by NVIDIA's WebRTC provisioning path.
    pub fn cloudmatch_base_headers(&self) -> Result<reqwest::header::HeaderMap> {
        let mut headers = self.native_headers()?;
        headers.insert(
            reqwest::header::CONTENT_TYPE,
            reqwest::header::HeaderValue::from_static("text/plain"),
        );
        headers.insert(
            reqwest::header::USER_AGENT,
            reqwest::header::HeaderValue::from_static(BIFROST_USER_AGENT),
        );
        headers.insert(
            "x-nv-client-identity",
            reqwest::header::HeaderValue::from_static(BIFROST_USER_AGENT),
        );
        headers.insert(
            "nv-device-make",
            reqwest::header::HeaderValue::from_static("UNKNOWN"),
        );
        headers.insert(
            "nv-device-model",
            reqwest::header::HeaderValue::from_static("UNKNOWN"),
        );
        Ok(headers)
    }

    pub fn graphql_headers(&self) -> Result<reqwest::header::HeaderMap> {
        let mut headers = self.native_headers()?;
        headers.insert(
            reqwest::header::CONTENT_TYPE,
            reqwest::header::HeaderValue::from_static("application/json"),
        );
        headers.insert(
            reqwest::header::ORIGIN,
            reqwest::header::HeaderValue::from_static(PLAY_ORIGIN),
        );
        headers.insert(
            reqwest::header::REFERER,
            reqwest::header::HeaderValue::from_static(PLAY_REFERER),
        );
        headers.insert(
            "nv-browser-type",
            reqwest::header::HeaderValue::from_static("CHROME"),
        );
        Ok(headers)
    }

    /// Provider discovery. The default NVIDIA provider is retained when the
    /// service document is unavailable, so a transient failure does not block
    /// sign-in.
    pub fn load_providers(&mut self) {
        let Ok(response) = self
            .http
            .get(SERVICE_URLS_ENDPOINT)
            .header(reqwest::header::USER_AGENT, DEVICE_USER_AGENT)
            .header(reqwest::header::ORIGIN, PLAY_ORIGIN)
            .header(reqwest::header::REFERER, PLAY_REFERER)
            .send()
        else {
            return;
        };
        if !response.status().is_success() {
            return;
        }
        let Ok(payload) = response.json::<Value>() else {
            return;
        };
        let mut providers = discovery_providers(&payload);
        if providers.is_empty() {
            // Retain compatibility with the small legacy discovery document
            // used by early Vita drafts.
            let legacy = payload
                .get("NVIDIA")
                .or_else(|| payload.get("providers").and_then(|value| value.get("NVIDIA")));
            if let Some(provider) = legacy.and_then(provider_from_value) {
                providers.push((0, provider));
            }
        }
        let default_id = payload["gfnServiceInfo"]["defaultProvider"]
            .as_str()
            .or_else(|| payload["gfnServiceInfo"]["defaultProviderIdpId"].as_str());
        let selected = default_id
            .and_then(|id| {
                providers
                    .iter()
                    .find(|(_, provider)| provider.idp_id == id || provider.code == id)
            })
            .or_else(|| providers.first());
        if let Some((_, provider)) = selected {
            self.provider = provider.clone().normalize();
        }
    }
}

fn discovery_providers(payload: &Value) -> Vec<(i64, Provider)> {
    let entries = payload["gfnServiceInfo"]["gfnServiceEndpoints"]
        .as_array()
        .or_else(|| payload["providers"].as_array());
    let mut providers = entries
        .into_iter()
        .flatten()
        .filter_map(|entry| {
            let idp_id = entry["idpId"].as_str()?.to_owned();
            let code = entry["loginProviderCode"]
                .as_str()
                .or_else(|| entry["code"].as_str())?
                .to_owned();
            let streaming_service_url = entry["streamingServiceUrl"].as_str()?.to_owned();
            let display_name = entry["loginProviderDisplayName"]
                .as_str()
                .or_else(|| entry["displayName"].as_str())
                .unwrap_or(code.as_str())
                .to_owned();
            let priority = entry["loginProviderPriority"].as_i64().unwrap_or(0);
            Some((
                priority,
                Provider {
                    idp_id,
                    code,
                    display_name,
                    streaming_service_url,
                },
            ))
        })
        .collect::<Vec<_>>();
    providers.retain(|(_, provider)| provider.streaming_base().is_ok());
    providers.sort_by_key(|(priority, _)| *priority);
    providers
}

fn provider_from_value(value: &Value) -> Option<Provider> {
    let object = value.as_object()?;
    let idp_id = object
        .get("idpId")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .unwrap_or_else(default_idp_id);
    let streaming_service_url = object
        .get("streamingServiceUrl")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .unwrap_or_else(default_streaming_base);
    Some(Provider {
        idp_id,
        code: object
            .get("code")
            .and_then(Value::as_str)
            .unwrap_or("NVIDIA")
            .to_owned(),
        display_name: object
            .get("displayName")
            .and_then(Value::as_str)
            .unwrap_or("NVIDIA")
            .to_owned(),
        streaming_service_url,
    })
}

#[derive(Serialize, Deserialize)]
struct SavedSession {
    device_id: String,
    tokens: Tokens,
    user: User,
    #[serde(default)]
    provider: Provider,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn discovery_uses_native_endpoint_shape_and_priority() {
        let payload = serde_json::json!({"gfnServiceInfo":{
            "gfnServiceEndpoints":[
                {"idpId":"second","loginProviderCode":"TWO","loginProviderDisplayName":"Two",
                 "streamingServiceUrl":"https://two.example.com/base","loginProviderPriority":20},
                {"idpId":"first","loginProviderCode":"ONE","loginProviderDisplayName":"One",
                 "streamingServiceUrl":"https://one.example.com/","loginProviderPriority":10},
                {"idpId":"bad","loginProviderCode":"BAD","streamingServiceUrl":"http://127.0.0.1/"}
            ]
        }});
        let providers = discovery_providers(&payload);
        assert_eq!(providers.len(), 2);
        assert_eq!(providers[0].1.idp_id, "first");
        assert_eq!(providers[1].1.idp_id, "second");
        assert_eq!(providers[1].1.streaming_base().unwrap(), "https://two.example.com/");
    }

    #[test]
    fn session_profile_drives_the_stream_config() {
        let session = Session {
            negotiated_stream_profile: serde_json::json!({
                "codec":"H265","colorQuality":"10BIT_420","enableHdr":false,
                "resolution":"1920X1200","width":1280,"height":720,"fps":60
            }),
            ..Session::default()
        };
        let config = session.stream_config();
        assert_eq!(config.codec, VideoCodec::H265);
        assert_eq!(config.color_quality, ColorQuality::TenBit420);
        assert_eq!((config.width, config.height, config.fps), (1920, 1200, 60));
        assert!(!config.hdr);
        config.validate().unwrap();
        let h264 = StreamConfig {
            width: 1920,
            height: 1200,
            ..StreamConfig::default()
        };
        assert!(h264.validate().is_err());
    }

    #[test]
    fn digevo_fallback_requires_the_matching_idp_and_dns_failure() {
        let provider = Provider {
            idp_id: DIGEVO_IDP_ID.to_owned(),
            code: "DIG".to_owned(),
            streaming_service_url: format!("https://{DIGEVO_STALE_HOST}/"),
            ..Provider::default()
        };
        assert_eq!(
            effective_provider_url_with(&provider, |_| false),
            DIGEVO_FALLBACK_URL
        );
        assert_eq!(
            effective_provider_url_with(&provider, |_| true),
            provider.streaming_service_url
        );
        let other = Provider {
            idp_id: "other".to_owned(),
            ..provider
        };
        assert_eq!(
            effective_provider_url_with(&other, |_| false),
            other.streaming_service_url
        );
    }

    #[test]
    fn provider_base_rejects_untrusted_destinations() {
        for raw in [
            "http://prod.cloudmatchbeta.nvidiagrid.net/",
            "https://user@prod.cloudmatchbeta.nvidiagrid.net/",
            "https://127.0.0.1/",
            "https://localhost/",
            "https://prod.cloudmatchbeta.nvidiagrid.net:444/",
        ] {
            let provider = Provider {
                streaming_service_url: raw.to_owned(),
                ..Provider::default()
            };
            assert!(provider.streaming_base().is_err(), "accepted {raw}");
        }
        assert_eq!(
            Provider::default().streaming_base().unwrap(),
            DEFAULT_STREAMING_BASE
        );
    }
}
