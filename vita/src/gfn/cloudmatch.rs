//! CloudMatch `v2/session` allocation and endpoint discovery.
//!
//! The request body follows `build_create_body` in the desktop core. The Vita
//! default requests the WebRTC compatibility profile and H.264; codec selection
//! remains local, as it is in the official client.

use anyhow::{anyhow, bail, Context, Result};
use serde_json::{json, Value};
use url::Url;

use super::catalog::Game;
use super::{
    random_uuid, GfnClient, Session, StreamConfig, DEFAULT_STUN_SERVER, WEBRTC_USER_AGENT,
};

/// Builds the CloudMatch allocation request. The Vita profile is deliberately
/// small: 960x540 at 30 fps by default, with no HDR or high-frame-rate features.
pub fn build_create_body(
    app_id: &str,
    title: Option<&str>,
    device_id: &str,
    config: StreamConfig,
) -> Result<Value> {
    let config = config.webrtc_compatibility();
    config.validate()?;
    let app_id_number = app_id
        .parse::<i64>()
        .map_err(|_| anyhow!("catalog app id is not numeric: {app_id}"))?;
    let metadata = vec![
        json!({"key":"wssignaling","value":"1"}),
        json!({"key":"SubSessionId","value":random_uuid()}),
        json!({"key":"surroundAudioInfo","value":"2"}),
        json!({"key":"GSStreamerType","value":"WebRTC"}),
    ];
    let requested_depth = i64::from(config.color_quality.bit_depth() == 10);
    let requested_chroma = i64::from(config.color_quality.is_444());
    let (bit_depth, chroma) = match config.codec {
        super::VideoCodec::H264 => (0, 0),
        super::VideoCodec::H265 if config.hdr => (1, requested_chroma),
        super::VideoCodec::H265 => (requested_depth, requested_chroma),
        super::VideoCodec::Av1 if config.hdr => (1, 0),
        super::VideoCodec::Av1 => (requested_depth, 0),
    };
    let hdr = if config.hdr { 1 } else { 0 };
    let features = json!({
        "reflex": config.fps >= 120,
        "bitDepth": bit_depth,
        "cloudGsync": false,
        "enabledL4S": false,
        "supportedHidDevices": 0,
        "profile": 0,
        "fallbackToLogicalResolution": false,
        "chromaFormat": chroma,
        "prefilterMode": 0,
        "prefilterSharpness": 0,
        "prefilterNoiseReduction": 0,
        "hudStreamingMode": 0,
        "dlssOverrides": {},
        "mouseMovementFlags": 0,
        "trueHdr": false,
        "hidDevices": Value::Null,
    });
    let mut body = json!({"sessionRequestData":{
        "appId": app_id_number,
        "internalTitle": title,
        "availableSupportedControllers": [2],
        "preferredController": 2,
        "networkTestSessionId": Value::Null,
        "parentSessionId": Value::Null,
        "clientIdentification": "GFN-PC",
        "deviceHashId": device_id,
        "clientVersion": "30.0",
        // WebRTC compatibility profile, matching allianceWebrtcCompatibility.
        "sdkVersion": "1.0",
        "streamerVersion": 1,
        "clientPlatformName": "browser",
        "clientRequestMonitorSettings": [{
            "monitorId": 0,
            "positionX": 0,
            "positionY": 0,
            "widthInPixels": config.width,
            "heightInPixels": config.height,
            "framesPerSecond": config.fps,
            "sdrHdrMode": hdr,
            "displayData": Value::Null,
            "hdr10PlusGamingData": Value::Null,
            "dpi": 96,
        }],
        "useOps": true,
        "audioMode": 2,
        "metaData": metadata,
        "sdrHdrMode": hdr,
        "clientDisplayHdrCapabilities": Value::Null,
        "surroundAudioInfo": 0,
        "remoteControllersBitmap": 1,
        "clientTimezoneOffset": 0,
        "enhancedStreamMode": 1,
        "appLaunchMode": 2,
        "secureRTSPSupported": false,
        "partnerCustomData": Value::Null,
        "accountLinked": false,
        "enablePersistingInGameSettings": true,
        "userAge": 25,
        "requestedStreamingFeatures": features,
    }});
    // The compatibility branch deliberately omits these native-only fields.
    let request = body["sessionRequestData"]
        .as_object_mut()
        .ok_or_else(|| anyhow!("could not construct CloudMatch request"))?;
    request.remove("requestedAudioFormat");
    request.remove("transport");
    Ok(body)
}

fn browser_identity_for_request(provider_code: &str, body: &Value) -> bool {
    provider_code.trim().eq_ignore_ascii_case("NVIDIA") && reported_webrtc_session(body)
}

fn native_platform_name() -> &'static str {
    if cfg!(target_os = "windows") {
        "Windows"
    } else if cfg!(target_os = "macos") {
        "MacOSX"
    } else {
        "Linux"
    }
}

fn apply_provider_platform(body: &mut Value, provider_code: &str) -> bool {
    let browser = browser_identity_for_request(provider_code, body);
    if !browser {
        // The native builder uses its host platform name. Only NVIDIA's
        // WebRTC provisioning path switches both body and headers to browser.
        body["sessionRequestData"]["clientPlatformName"] = json!(native_platform_name());
    }
    browser
}

fn cloudmatch_headers(
    client: &GfnClient,
    browser_identity: bool,
) -> Result<reqwest::header::HeaderMap> {
    let mut headers = client.cloudmatch_base_headers()?;
    // CloudMatch's native calls do not use the catalog ACCEPT profile.
    headers.remove(reqwest::header::ACCEPT);
    headers.insert(
        reqwest::header::CONTENT_TYPE,
        reqwest::header::HeaderValue::from_static(if browser_identity {
            "application/json"
        } else {
            "text/plain"
        }),
    );
    if browser_identity {
        // A native identity can provision an RTSPS-only seat even when the body
        // asks for WebRTC. Match the desktop browser profile instead.
        headers.insert(
            reqwest::header::USER_AGENT,
            reqwest::header::HeaderValue::from_static(WEBRTC_USER_AGENT),
        );
        headers.insert(
            "x-nv-client-identity",
            reqwest::header::HeaderValue::from_static(WEBRTC_USER_AGENT),
        );
        headers.insert(
            "nv-browser-type",
            reqwest::header::HeaderValue::from_static("CHROME"),
        );
        headers.insert(
            "nv-client-streamer",
            reqwest::header::HeaderValue::from_static("WEBRTC"),
        );
        headers.insert(
            "nv-client-type",
            reqwest::header::HeaderValue::from_static("BROWSER"),
        );
        headers.insert(
            "nv-device-os",
            reqwest::header::HeaderValue::from_static("WINDOWS"),
        );
        headers.insert(
            "nv-device-make",
            reqwest::header::HeaderValue::from_static("UNKNOWN"),
        );
    }
    Ok(headers)
}

impl GfnClient {
    /// Allocates a WebRTC seat for a catalog game.
    pub fn create_session(&mut self, game: &Game, config: StreamConfig) -> Result<Session> {
        self.refresh_if_needed()
            .context("could not renew the GFN session before session creation")?;
        let config = config.webrtc_compatibility();
        config.validate()?;
        let base = self.provider.streaming_base()?;
        let mut body = build_create_body(&game.launch_id, Some(&game.title), &self.device_id, config)?;
        let browser_identity = apply_provider_platform(&mut body, &self.provider.code);
        let headers = cloudmatch_headers(self, browser_identity)?;
        let url = session_collection_url(&base)?;
        let response = self
            .http
            .post(url)
            .headers(headers)
            .json(&body)
            .send()
            .context("CloudMatch session creation failed")?;
        let payload = read_cloudmatch_response(response, "Session creation failed")?;
        let mut session = parse_session(&payload, &base, &game.app_id, true)?;
        if !valid_session_id(&session.session_id) {
            bail!("CloudMatch returned an invalid session ID");
        }
        if session.catalog_app_id.is_none() {
            session.catalog_app_id = Some(game.app_id.clone());
        }
        apply_request_profile(&mut session, &body, config);
        Ok(session)
    }

    /// Polls the current allocation. A 404 marks the session finished, matching
    /// the desktop core's termination behavior.
    pub fn poll_session(&mut self, current: &Session) -> Result<Session> {
        self.refresh_if_needed()
            .context("could not renew the GFN session before session polling")?;
        if current.session_id.is_empty() {
            bail!("cannot poll a session without an id");
        }
        if current.control_base.is_empty() {
            bail!("No active session control endpoint");
        }
        let base = current.control_base.clone();
        let url = session_item_url(&base, &current.session_id)?;
        let response = self
            .http
            .get(url)
            .headers(cloudmatch_headers(self, false)?)
            .send()
            .context("CloudMatch session polling failed")?;
        if response.status() == reqwest::StatusCode::NOT_FOUND {
            let mut finished = current.clone();
            finished.status = 7;
            finished.phase = "finished".to_owned();
            finished.signaling_url = None;
            return Ok(finished);
        }
        let payload = read_cloudmatch_response(response, "Session polling failed")?;
        let fallback_app_id = current.app_id.clone();
        parse_session_inner(
            &payload,
            &base,
            &fallback_app_id,
            current.transport_mode == "webrtc",
            Some(current),
        )
    }

    /// Ends the allocation. A 404 is already stopped and is therefore success.
    pub fn stop_session(&mut self, session: &Session) -> Result<()> {
        if session.session_id.is_empty() {
            return Ok(());
        }
        if session.control_base.is_empty() {
            bail!("No active session control endpoint");
        }
        let base = session.control_base.clone();
        let url = session_item_url(&base, &session.session_id)?;
        let response = self
            .http
            .delete(url)
            .headers(cloudmatch_headers(self, false)?)
            .send()
            .context("CloudMatch session stop failed")?;
        let status = response.status();
        if status == reqwest::StatusCode::NOT_FOUND || status == reqwest::StatusCode::NO_CONTENT {
            return Ok(());
        }
        if !status.is_success() {
            bail!("CloudMatch session stop failed with HTTP {status}");
        }
        validate_delete_body(status, &response.bytes().context("CloudMatch session stop failed")?.to_vec())
    }
}

fn session_collection_url(base: &str) -> Result<Url> {
    // Poll and stop must not trust a persisted/server-supplied control URL
    // merely because it parses. Apply the same canonical HTTPS/public-host
    // check used for provider discovery before joining v2/session.
    let mut base = super::trusted_streaming_base(base).map_err(|error| anyhow!("{error}"))?;
    if !base.path().ends_with('/') {
        let path = format!("{}/", base.path());
        base.set_path(&path);
    }
    base.join("v2/session")
        .context("could not construct CloudMatch session URL")
}

fn valid_session_id(session_id: &str) -> bool {
    !session_id.is_empty()
        && session_id.len() <= 256
        && session_id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
}

fn session_item_url(base: &str, session_id: &str) -> Result<Url> {
    if !valid_session_id(session_id) {
        bail!("invalid CloudMatch session id");
    }
    let mut collection = session_collection_url(base)?;
    let path = format!("{}/", collection.path().trim_end_matches('/'));
    collection.set_path(&path);
    collection
        .join(session_id)
        .context("could not construct CloudMatch session item URL")
}

fn read_cloudmatch_response(
    response: reqwest::blocking::Response,
    context: &str,
) -> Result<Value> {
    let status = response.status();
    let payload = response.json::<Value>().ok();
    if !status.is_success() {
        let detail = payload
            .as_ref()
            .and_then(|payload| payload["requestStatus"]["statusDescription"].as_str());
        return Err(anyhow!(match detail {
            Some(detail) => format!("{context}: HTTP {status}: {detail}"),
            None => format!("{context}: HTTP {status}"),
        }));
    }
    let payload = payload.context("CloudMatch returned invalid JSON")?;
    validate_response(status, &payload, context)?;
    Ok(payload)
}

fn validate_delete_body(status: reqwest::StatusCode, bytes: &[u8]) -> Result<()> {
    if bytes.is_empty() {
        return Ok(());
    }
    let payload: Value = serde_json::from_slice(bytes).context("Invalid session deletion response")?;
    if payload.get("requestStatus").is_some() {
        validate_response(status, &payload, "Session stop failed")?;
    }
    Ok(())
}

fn validate_response(status: reqwest::StatusCode, payload: &Value, context: &str) -> Result<()> {
    if !status.is_success() {
        bail!(
            "{context}: HTTP {}",
            status
        );
    }
    if value_i64(&payload["requestStatus"]["statusCode"]) != Some(1) {
        bail!(
            "{context}: {}",
            payload["requestStatus"]["statusDescription"]
                .as_str()
                .unwrap_or("CloudMatch rejected the request")
        );
    }
    Ok(())
}

/// Parses a CloudMatch response without performing I/O. This is public so the
/// endpoint logic can be tested with recorded responses.
pub fn parse_session(
    payload: &Value,
    fallback_base: &str,
    fallback_app_id: &str,
    requested_webrtc: bool,
) -> Result<Session> {
    parse_session_inner(
        payload,
        fallback_base,
        fallback_app_id,
        requested_webrtc,
        None,
    )
}

fn parse_session_inner(
    payload: &Value,
    fallback_base: &str,
    fallback_app_id: &str,
    requested_webrtc: bool,
    previous: Option<&Session>,
) -> Result<Session> {
    let session = &payload["session"];
    if !session.is_object() {
        bail!("CloudMatch response did not include a session");
    }
    let session_id = session["sessionId"]
        .as_str()
        .filter(|value| !value.is_empty())
        .ok_or_else(|| anyhow!("CloudMatch response did not include a session ID"))?
        .to_owned();
    if previous.is_some_and(|current| current.session_id != session_id) {
        bail!("CloudMatch returned a different session ID");
    }
    let status = value_i64(&session["status"]).unwrap_or_default();
    let connections = session["connectionInfo"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    let fallback = Url::parse(fallback_base).context("invalid CloudMatch fallback URL")?;
    let control_host = first_string(&session["sessionControlInfo"]["ip"]);
    let control_base = control_host
        .as_deref()
        .filter(|_| {
            value_i64(&session["sessionControlInfo"]["port"]).is_none_or(|port| port == 443)
        })
        .and_then(learned_control_base)
        .unwrap_or_else(|| fallback.origin().ascii_serialization());
    let signaling_connection = connections.iter().find(|connection| {
        matches!(value_i64(&connection["usage"]), Some(16))
            || (value_i64(&connection["usage"]) == Some(14)
                && matches!(value_i64(&connection["appLevelProtocol"]), Some(1 | 6)))
    });
    let server_ip = signaling_connection
        .and_then(|connection| first_string(&connection["ip"]))
        .or_else(|| {
            signaling_connection
                .and_then(|connection| connection["resourcePath"].as_str())
                .and_then(host_from_resource)
        })
        .or(control_host)
        .or_else(|| fallback.host_str().map(str::to_owned))
        .unwrap_or_default();
    let app_id = first_string(&session["sessionRequestData"]["appId"])
        .unwrap_or_else(|| fallback_app_id.to_owned());
    let queue_position = queue_position(session);
    let seat_setup_step = value_i64(&session["seatSetupInfo"]["seatSetupStep"]);
    let ice_servers = normalize_ice_servers(session);
    let negotiated_stream_profile = session_profile(session);
    let reported_webrtc = reported_webrtc_session(session);
    let webrtc = requested_webrtc || reported_webrtc;
    let media_connection_info = select_media_connection(&connections, webrtc);
    let native_endpoints = native_rtsps_endpoints(&connections);
    let native_signaling = native_endpoints
        .first()
        .map(|endpoint| endpoint.replacen("rtsps://", "wss://", 1));
    let webrtc_endpoint = select_webrtc_endpoint(&connections);
    let signaling_reconnect = session["signalingReconnect"].as_bool().unwrap_or(false);
    let transport_mode = if webrtc {
        "webrtc"
    } else {
        "nvst"
    }
    .to_owned();
    let (signaling_url, server_ip) = if transport_mode == "webrtc" {
        match webrtc_endpoint {
            Some((endpoint, ip)) => (Some(endpoint), ip.unwrap_or(server_ip)),
            None => (native_signaling, server_ip),
        }
    } else {
        (native_signaling, server_ip)
    };
    let mut result = Session {
        session_id,
        app_id,
        status,
        phase: session_phase(status).to_owned(),
        queue_position: queue_position.unwrap_or_default(),
        signaling_url,
        server_ip,
        control_base,
        transport_mode,
        signaling_reconnect,
        ice_servers,
        connection_info: connections,
        media_connection_info,
        negotiated_stream_profile,
        hdr_downgrade: Value::Null,
        catalog_app_id: None,
        seat_setup_step,
        raw: session.clone(),
    };
    // Poll responses can omit request metadata. Preserve the negotiated
    // profile, then select endpoints from the *current* connection list again.
    if let Some(previous) = previous {
        preserve_session_profile(&mut result, previous);
    }
    Ok(result)
}

fn reported_webrtc_session(session: &Value) -> bool {
    session["sessionRequestData"]["secureRTSPSupported"] != true
        && session["sessionRequestData"]["metaData"]
            .as_array()
            .is_some_and(|metadata| {
                metadata.iter().any(|entry| {
                    entry["key"] == "GSStreamerType" && entry["value"] == "WebRTC"
                })
            })
}

fn session_profile(session: &Value) -> Value {
    let monitor = &session["sessionRequestData"]["clientRequestMonitorSettings"][0];
    let mut features = session["sessionRequestData"]["requestedStreamingFeatures"]
        .as_object()
        .cloned()
        .unwrap_or_default();
    if let Some(finalized) = session["finalizedStreamingFeatures"].as_object() {
        features.extend(finalized.clone());
    }
    let codec_reported = session["negotiatedStreamProfile"].get("codec").is_some()
        || features.contains_key("codec");
    let mut profile = negotiated_profile(monitor, &Value::Object(features));
    for key in ["bitDepth", "chromaFormat"] {
        if session["finalizedStreamingFeatures"].get(key).is_some() {
            profile[format!("{key}Source")] = json!("finalized");
        }
    }
    if let Some(codec) = session["negotiatedStreamProfile"].get("codec") {
        profile["codec"] = json!(codec.as_str().and_then(|value| {
            match value.trim().to_ascii_uppercase().as_str() {
                "H264" | "AVC" => Some("H264"),
                "H265" | "HEVC" => Some("H265"),
                "AV1" => Some("AV1"),
                _ => None,
            }
        }));
    }
    profile["codecSource"] = json!(if codec_reported { "server" } else { "unreported" });
    let enable_hdr = hdr_mode_value(session)
        .and_then(value_i64)
        .map(|mode| mode == 1);
    profile["enableHdr"] = json!(enable_hdr);
    profile["enableHdrSource"] = json!(if hdr_mode_value(session).is_some() {
        "server"
    } else {
        "unreported"
    });
    profile
}

fn negotiated_profile(monitor: &Value, features: &Value) -> Value {
    let width = value_i64(&monitor["widthInPixels"]);
    let height = value_i64(&monitor["heightInPixels"]);
    let resolution = width
        .zip(height)
        .map(|(width, height)| format!("{width}x{height}"));
    let codec = codec_from_wire(&features["codec"]);
    let bit_depth = value_i64(&features["bitDepth"]).and_then(|value| match value {
        0 | 8 => Some(8),
        1 | 10 => Some(10),
        _ => None,
    });
    let chroma = value_i64(&features["chromaFormat"]).and_then(|value| match value {
        0 => Some(0),
        1 => Some(1),
        _ => None,
    });
    let color = profile_color(&json!(bit_depth), &json!(chroma));
    let dynamic_streaming_mode = value_i64(&features["dynamicStreamingMode"])
        .filter(|value| (0..=3).contains(value));
    json!({
        "resolution": resolution,
        "width": width,
        "height": height,
        "fps": value_i64(&monitor["framesPerSecond"]),
        "codec": codec,
        "colorQuality": color,
        "bitDepth": bit_depth,
        "chromaFormat": chroma,
        "bitDepthSource": if features.get("bitDepth").is_some() { "request" } else { "unreported" },
        "chromaFormatSource": if features.get("chromaFormat").is_some() { "request" } else { "unreported" },
        "dynamicStreamingMode": dynamic_streaming_mode,
        "enableL4S": features["enabledL4S"],
        "enableCloudGsync": features["cloudGsync"],
        "enableReflex": features["reflex"]
    })
}

fn profile_color(depth: &Value, chroma: &Value) -> Option<&'static str> {
    match (depth.as_i64(), chroma.as_i64()) {
        (Some(8), Some(0)) => Some("8bit_420"),
        (Some(8), Some(1)) => Some("8bit_444"),
        (Some(10), Some(0)) => Some("10bit_420"),
        (Some(10), Some(1)) => Some("10bit_444"),
        _ => None,
    }
}

fn codec_from_wire(value: &Value) -> Option<&'static str> {
    match value_i64(value) {
        Some(1) => Some("H264"),
        Some(2) => Some("H265"),
        Some(3) => Some("AV1"),
        _ => None,
    }
}

fn hdr_mode_value(session: &Value) -> Option<&Value> {
    session
        .get("sdrHdrMode")
        .or_else(|| {
            session["sessionRequestData"]["clientRequestMonitorSettings"][0].get("sdrHdrMode")
        })
        .or_else(|| session["sessionRequestData"].get("sdrHdrMode"))
}

fn preserve_session_profile(current: &mut Session, previous: &Session) {
    if current.session_id != previous.session_id {
        return;
    }
    if !current.negotiated_stream_profile.is_object() {
        current.negotiated_stream_profile = json!({});
    }
    if current.hdr_downgrade.is_null() {
        current.hdr_downgrade = previous.hdr_downgrade.clone();
    }
    if current.catalog_app_id.is_none() {
        current.catalog_app_id = previous.catalog_app_id.clone();
    }

    if previous.transport_mode == "webrtc" {
        current.transport_mode = "webrtc".to_owned();
        current.signaling_reconnect |= previous.signaling_reconnect;
        let endpoint = select_webrtc_endpoint(&current.connection_info);
        current.signaling_url = endpoint.as_ref().map(|(url, _)| url.clone());
        current.media_connection_info = select_media_connection(&current.connection_info, true);
        if let Some((_, Some(ip))) = endpoint {
            current.server_ip = ip;
        }
        for key in ["resolution", "width", "height", "fps"] {
            if current.negotiated_stream_profile[key].is_null()
                && !previous.negotiated_stream_profile[key].is_null()
            {
                current.negotiated_stream_profile[key] =
                    previous.negotiated_stream_profile[key].clone();
            }
        }
    }

    let current_codec_source = current.negotiated_stream_profile["codecSource"]
        .as_str()
        .map(str::to_owned);
    let previous_codec_source = previous.negotiated_stream_profile["codecSource"]
        .as_str()
        .map(str::to_owned);
    let previous_codec = previous.negotiated_stream_profile["codec"]
        .as_str()
        .map(str::to_owned);
    let replace_codec = (current_codec_source.as_deref() == Some("unreported")
        || (current_codec_source.as_deref() == Some("request")
            && previous_codec_source.as_deref() == Some("server")))
        && matches!(previous_codec.as_deref(), Some("H264" | "H265" | "AV1"))
        && matches!(previous_codec_source.as_deref(), Some("request" | "server"));
    if replace_codec {
        current.negotiated_stream_profile["codec"] = previous.negotiated_stream_profile["codec"].clone();
        current.negotiated_stream_profile["codecSource"] =
            previous.negotiated_stream_profile["codecSource"].clone();
    }

    for key in ["bitDepth", "chromaFormat", "enableHdr"] {
        let source = format!("{key}Source");
        let current_source = current.negotiated_stream_profile[source.as_str()]
            .as_str()
            .map(str::to_owned);
        let previous_source = previous.negotiated_stream_profile[source.as_str()]
            .as_str()
            .map(str::to_owned);
        let replace = (current_source.as_deref() == Some("unreported")
            || (current_source.as_deref() == Some("request")
                && previous_source.as_deref() == Some("finalized")))
            && matches!(
                previous_source.as_deref(),
                Some("request" | "server" | "finalized")
            );
        if replace {
            current.negotiated_stream_profile[key] =
                previous.negotiated_stream_profile[key].clone();
            current.negotiated_stream_profile[source.as_str()] =
                previous.negotiated_stream_profile[source.as_str()].clone();
        }
    }

    if current.negotiated_stream_profile.get("bitDepthSource").is_some()
        || current
            .negotiated_stream_profile
            .get("chromaFormatSource")
            .is_some()
    {
        let color = profile_color(
            &current.negotiated_stream_profile["bitDepth"],
            &current.negotiated_stream_profile["chromaFormat"],
        );
        current.negotiated_stream_profile["colorQuality"] = json!(color);
    }
}

fn apply_request_profile(session: &mut Session, body: &Value, config: StreamConfig) {
    let config = config.webrtc_compatibility();
    let request = &body["sessionRequestData"];
    let mut profile = negotiated_profile(
        &request["clientRequestMonitorSettings"][0],
        &request["requestedStreamingFeatures"],
    );
    if profile["codec"].is_null() {
        profile["codecSource"] = json!("unreported");
    } else {
        profile["codecSource"] = json!("request");
    }
    if session.transport_mode == "webrtc" {
        // The compatibility request deliberately has no codec field. The
        // desktop records its local codec choice as requested provenance.
        profile["codec"] = json!(config.codec.profile_label());
        profile["codecSource"] = json!("request");
        // The WebRTC compatibility profile is SDR-only, as in the desktop
        // allocation path, even when a native HDR request was considered.
        profile["enableHdr"] = json!(false);
        profile["enableHdrSource"] = json!("request");
    }
    let requested = Session {
        session_id: session.session_id.clone(),
        transport_mode: session.transport_mode.clone(),
        negotiated_stream_profile: profile,
        ..Session::default()
    };
    preserve_session_profile(session, &requested);
}

fn session_phase(status: i64) -> &'static str {
    match status {
        1 => "preparing",
        2 => "ready",
        3 => "streaming",
        4 | 5 => "paused",
        6 => "resuming",
        7 => "finished",
        status if status > 3 => "failed",
        _ => "requesting",
    }
}

fn queue_position(session: &Value) -> Option<i64> {
    [
        &session["seatSetupInfo"]["queuePosition"],
        &session["queuePosition"],
        &session["sessionProgress"]["queuePosition"],
        &session["progressInfo"]["queuePosition"],
    ]
    .into_iter()
    .filter_map(value_i64)
    .find(|value| *value > 0)
}

fn normalize_ice_servers(session: &Value) -> Vec<Value> {
    let mut servers = session["iceServerConfiguration"]["iceServers"]
        .as_array()
        .cloned()
        .unwrap_or_default()
        .into_iter()
        .filter_map(|entry| {
            let urls = if let Some(values) = entry["urls"].as_array() {
                values.clone()
            } else {
                entry["urls"]
                    .as_str()
                    .map(|value| vec![json!(value)])
                    .unwrap_or_default()
            };
            (!urls.is_empty()).then(|| {
                json!({"urls":urls,"username":entry["username"],"credential":entry["credential"]})
            })
        })
        .collect::<Vec<_>>();
    if servers.is_empty() {
        servers.push(json!({"urls":[DEFAULT_STUN_SERVER]}));
        servers.push(json!({"urls":["stun:stun.l.google.com:19302"]}));
        servers.push(json!({"urls":["stun:stun1.l.google.com:19302"]}));
    }
    servers
}

fn native_rtsps_endpoints(connections: &[Value]) -> Vec<String> {
    connections
        .iter()
        .filter(|connection| {
            value_i64(&connection["usage"]) == Some(16)
                || (value_i64(&connection["usage"]) == Some(14)
                    && matches!(value_i64(&connection["appLevelProtocol"]), Some(1 | 6)))
        })
        .filter_map(|connection| {
            let address = first_string(&connection["ip"])
                .or_else(|| first_string(&connection["resourcePath"]))?;
            if value_i64(&connection["port"])
                .is_some_and(|port| !(1..=65535).contains(&port))
            {
                return None;
            }
            if address.starts_with("rtsps://") {
                let url = Url::parse(&address).ok()?;
                return (url.host_str().is_some()
                    && url.username().is_empty()
                    && url.password().is_none()
                    && url.port().is_some())
                .then_some(address);
            }
            if address.contains(&['/', '@', '?', '#'][..]) {
                return None;
            }
            let port = value_i64(&connection["port"])?;
            let host = if address.parse::<std::net::IpAddr>().is_ok_and(|ip| ip.is_ipv6()) {
                format!("[{address}]")
            } else {
                address
            };
            let endpoint = format!("rtsps://{host}:{port}");
            Url::parse(&endpoint).ok()?.host_str().map(|_| endpoint)
        })
        .collect()
}

fn select_webrtc_endpoint(connections: &[Value]) -> Option<(String, Option<String>)> {
    let mut best: Option<(u8, String, Option<String>)> = None;
    for connection in connections {
        let usage = value_i64(&connection["usage"]);
        if !matches!(usage, Some(14 | 16)) {
            continue;
        }
        let resource = connection["resourcePath"]
            .as_str()
            .filter(|path| !path.is_empty())
            .unwrap_or("/nvst/");
        let is_rtsp = resource.starts_with("rtsp://") || resource.starts_with("rtsps://");
        let native_descriptor = usage == Some(16)
            || matches!(value_i64(&connection["appLevelProtocol"]), Some(1 | 6));
        let preferred = resource.starts_with("wss://")
            || resource.starts_with("https://")
            || (usage == Some(14) && !native_descriptor && !is_rtsp);
        let rank = if preferred {
            0
        } else if usage == Some(14) {
            1
        } else {
            2
        };
        let Some((endpoint, host)) = webrtc_endpoint(connection, resource, native_descriptor)
        else {
            continue;
        };
        let server_ip = first_string(&connection["ip"]).or(host);
        if best
            .as_ref()
            .map_or(true, |(best_rank, _, _)| rank < *best_rank)
        {
            best = Some((rank, endpoint, server_ip));
        }
    }
    best.map(|(_, endpoint, ip)| (endpoint, ip))
}

fn webrtc_endpoint(
    connection: &Value,
    resource: &str,
    native_descriptor: bool,
) -> Option<(String, Option<String>)> {
    let is_rtsp = resource.starts_with("rtsp://") || resource.starts_with("rtsps://");
    let absolute = resource.starts_with("wss://")
        || resource.starts_with("https://")
        || is_rtsp;
    let mut url = if absolute {
        let mut url = if is_rtsp {
            let rest = resource.split_once("://")?.1;
            Url::parse(&format!("wss://{rest}")).ok()?
        } else {
            Url::parse(resource).ok()?
        };
        url.set_scheme("wss").ok()?;
        if is_rtsp {
            url.set_port(None).ok()?;
            url.set_path("/nvst/");
            url.set_query(None);
        }
        url
    } else {
        if resource.contains("://") || !resource.starts_with('/') {
            return None;
        }
        let host = connection["ip"].as_str()?;
        let mut url = Url::parse("wss://endpoint.invalid/").ok()?;
        if let Ok(ip) = host.parse::<std::net::IpAddr>() {
            url.set_ip_host(ip).ok()?;
        } else {
            url.set_host(Some(host)).ok()?;
        }
        url.set_path(resource);
        url
    };
    if !absolute {
        if let Some(host) = connection["ip"].as_str().filter(|host| !host.is_empty()) {
            if let Ok(ip) = host.parse::<std::net::IpAddr>() {
                if ip.is_unspecified() {
                    return None;
                }
                url.set_ip_host(ip).ok()?;
            } else {
                url.set_host(Some(host)).ok()?;
            }
        }
    }
    if !absolute && !native_descriptor {
        if let Some(port) = value_i64(&connection["port"]) {
            if !(1..=65535).contains(&port) {
                return None;
            }
            url.set_port(Some(port as u16)).ok()?;
        }
    }
    if url.scheme() != "wss"
        || url.host_str().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.fragment().is_some()
    {
        return None;
    }
    let host = first_string(&connection["ip"]).or_else(|| {
        url.host_str()
            .map(|host| host.trim_matches(&['[', ']'][..]).to_owned())
    });
    Some((url.to_string(), host))
}

fn select_media_connection(connections: &[Value], webrtc: bool) -> Option<Value> {
    if !webrtc {
        return connections
            .iter()
            .find(|connection| matches!(value_i64(&connection["usage"]), Some(2 | 17)))
            .and_then(media_connection_info);
    }
    for usage in [2, 17] {
        if let Some(media) = connections
            .iter()
            .filter(|connection| value_i64(&connection["usage"]) == Some(usage))
            .filter_map(media_connection_info)
            .next()
        {
            return Some(media);
        }
    }
    connections
        .iter()
        .filter(|connection| {
            value_i64(&connection["usage"]) == Some(14)
                && !matches!(value_i64(&connection["appLevelProtocol"]), Some(1 | 6))
                && !connection["resourcePath"]
                    .as_str()
                    .is_some_and(|resource| {
                        resource.starts_with("rtsp://") || resource.starts_with("rtsps://")
                    })
        })
        .filter_map(media_connection_info)
        .max_by_key(|media| value_i64(&media["port"]).unwrap_or_default())
}

fn media_connection_info(connection: &Value) -> Option<Value> {
    let ip = first_string(&connection["ip"])
        .or_else(|| connection["resourcePath"].as_str().and_then(host_from_resource))?;
    let port = value_i64(&connection["port"]).or_else(|| {
        Url::parse(connection["resourcePath"].as_str()?)
            .ok()?
            .port()
            .map(i64::from)
    })?;
    (1..=65535)
        .contains(&port)
        .then(|| json!({"ip":ip,"port":port,"usage":connection["usage"]}))
}

fn learned_control_base(server: &str) -> Option<String> {
    // sessionControlInfo normally contains a host, but discovery also accepts
    // an absolute HTTPS URL. Use the same canonicalizer as provider bases so
    // credentials, private addresses, non-default ports and paths cannot
    // redirect authenticated session traffic.
    let raw = if server.starts_with("https://") {
        server.to_owned()
    } else if server.contains(':') && server.parse::<std::net::IpAddr>().is_ok() {
        format!("https://[{server}]")
    } else {
        format!("https://{server}")
    };
    let base = super::trusted_streaming_base(&raw).ok()?;
    Some(base.origin().ascii_serialization())
}

fn host_from_resource(resource: &str) -> Option<String> {
    let translated = resource
        .replacen("rtsps://", "https://", 1)
        .replacen("rtsp://", "http://", 1);
    Url::parse(&translated).ok()?.host_str().map(str::to_owned)
}

fn first_string(value: &Value) -> Option<String> {
    value
        .as_str()
        .map(ToOwned::to_owned)
        .or_else(|| value.as_i64().map(|value| value.to_string()))
        .or_else(|| {
            value
                .as_array()
                .and_then(|values| values.first())
                .and_then(first_string)
        })
        .filter(|value| !value.trim().is_empty())
}

fn value_i64(value: &Value) -> Option<i64> {
    value
        .as_i64()
        .or_else(|| value.as_u64().and_then(|value| i64::try_from(value).ok()))
        .or_else(|| value.as_str().and_then(|value| value.parse().ok()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn create_body_requests_webrtc_without_a_codec_field() {
        let body = build_create_body("123", Some("Test Game"), "device", StreamConfig::default())
            .unwrap();
        let request = &body["sessionRequestData"];
        assert_eq!(request["appId"], 123);
        assert_eq!(request["secureRTSPSupported"], false);
        assert_eq!(request["clientPlatformName"], "browser");
        assert_eq!(request["clientRequestMonitorSettings"][0]["widthInPixels"], 960);
        assert!(request.get("requestedAudioFormat").is_none());
        assert!(request
            .get("transport")
            .is_none());
        assert!(!request.to_string().contains("codec"));
        assert!(request["metaData"]
            .as_array()
            .unwrap()
            .iter()
            .any(|entry| entry["key"] == "GSStreamerType"));
    }

    #[test]
    fn browser_identity_is_limited_to_nvidia_webrtc_creation() {
        let mut nvidia = build_create_body(
            "123",
            Some("Test Game"),
            "device",
            StreamConfig::default(),
        )
        .unwrap();
        assert!(apply_provider_platform(&mut nvidia, "NVIDIA"));
        assert_eq!(nvidia["sessionRequestData"]["clientPlatformName"], "browser");
        let mut alliance = build_create_body(
            "123",
            Some("Test Game"),
            "device",
            StreamConfig::default(),
        )
        .unwrap();
        assert!(!apply_provider_platform(&mut alliance, "ALLIANCE"));
        assert_eq!(alliance["sessionRequestData"]["clientPlatformName"], "Linux");
        let native = json!({"sessionRequestData":{"secureRTSPSupported":true}});
        assert!(!browser_identity_for_request("NVIDIA", &native));
    }

    #[test]
    fn webrtc_color_envelope_is_normalized_without_a_codec_field() {
        use super::super::{ColorQuality, VideoCodec};
        let config = StreamConfig {
            codec: VideoCodec::H265,
            color_quality: ColorQuality::TenBit444,
            hdr: true,
            fps: 999,
            ..StreamConfig::default()
        };
        let body = build_create_body("123", Some("Test Game"), "device", config).unwrap();
        let request = &body["sessionRequestData"];
        assert_eq!(request["requestedStreamingFeatures"]["bitDepth"], 1);
        assert_eq!(request["requestedStreamingFeatures"]["chromaFormat"], 0);
        assert_eq!(request["sdrHdrMode"], 0);
        assert_eq!(request["clientRequestMonitorSettings"][0]["framesPerSecond"], 360);
        assert!(request.get("codec").is_none());
        assert!(request["requestedStreamingFeatures"]
            .get("codec")
            .is_none());
    }

    #[test]
    fn compatibility_profile_matches_the_normalized_request() {
        use super::super::{ColorQuality, VideoCodec};
        let config = StreamConfig {
            codec: VideoCodec::H265,
            color_quality: ColorQuality::TenBit444,
            hdr: true,
            fps: 999,
            ..StreamConfig::default()
        };
        let body = build_create_body("123", Some("Test Game"), "device", config).unwrap();
        let mut session = parse_session(
            &json!({"session":{"sessionId":"seat-1","status":1}}),
            "https://example.com/",
            "123",
            true,
        )
        .unwrap();
        apply_request_profile(&mut session, &body, config);
        let profile = &session.negotiated_stream_profile;
        assert_eq!(profile["codec"], "H265");
        assert_eq!(profile["codecSource"], "request");
        assert_eq!(profile["colorQuality"], "10bit_420");
        assert_eq!(profile["bitDepth"], 10);
        assert_eq!(profile["chromaFormat"], 0);
        assert_eq!(profile["fps"], 360);
        assert_eq!(profile["enableHdr"], false);
    }

    #[test]
    fn av1_compatibility_uses_the_h264_profile() {
        use super::super::{ColorQuality, VideoCodec};
        let config = StreamConfig {
            codec: VideoCodec::Av1,
            color_quality: ColorQuality::TenBit444,
            hdr: true,
            width: 3840,
            height: 2160,
            fps: 240,
            ..StreamConfig::default()
        };
        let body = build_create_body("123", Some("Test Game"), "device", config).unwrap();
        let request = &body["sessionRequestData"];
        assert_eq!(request["clientRequestMonitorSettings"][0]["widthInPixels"], 1920);
        assert_eq!(request["clientRequestMonitorSettings"][0]["heightInPixels"], 1080);
        assert_eq!(request["clientRequestMonitorSettings"][0]["framesPerSecond"], 60);
        assert_eq!(request["requestedStreamingFeatures"]["bitDepth"], 0);
        assert_eq!(request["requestedStreamingFeatures"]["chromaFormat"], 0);
        assert_eq!(request["sdrHdrMode"], 0);
    }

    #[test]
    fn ready_webrtc_session_selects_signaling_endpoint() {
        let payload = json!({"requestStatus":{"statusCode":1},"session":{
            "sessionId":"seat-1","status":3,
            "sessionControlInfo":{"ip":"control.example","port":443},
            "sessionRequestData":{
                "appId":123,"secureRTSPSupported":false,
                "metaData":[{"key":"GSStreamerType","value":"WebRTC"}]
            },
            "connectionInfo":[{
                "usage":14,"appLevelProtocol":4,"ip":"seat.example","port":8443,
                "resourcePath":"/nvst/"
            }]
        }});
        let session = parse_session(&payload, "https://prod.cloudmatchbeta.nvidiagrid.net/", "123", true)
            .unwrap();
        assert!(session.is_ready());
        assert_eq!(session.transport_mode, "webrtc");
        assert_eq!(session.signaling_url.as_deref(), Some("wss://seat.example:8443/nvst/"));
        assert_eq!(session.server_ip, "seat.example");
    }

    #[test]
    fn terminated_session_is_not_ready() {
        let payload = json!({"session":{"sessionId":"old","status":7}});
        let session = parse_session(&payload, "https://example.com/", "1", false).unwrap();
        assert!(session.is_finished());
        assert!(!session.is_ready());
    }

    #[test]
    fn native_rtsps_connection_becomes_wss() {
        let payload = json!({"session":{
            "sessionId":"native","status":2,
            "connectionInfo":[{"usage":16,"ip":"native.example","port":322}]
        }});
        let session = parse_session(&payload, "https://example.com/", "1", false).unwrap();
        assert_eq!(session.signaling_url.as_deref(), Some("wss://native.example:322"));
    }

    #[test]
    fn poll_re_selects_webrtc_endpoint_from_current_connections() {
        let base = "https://example.com/";
        let initial = json!({"session":{
            "sessionId":"seat-1","status":3,
            "sessionControlInfo":{"ip":"control.example","port":443},
            "sessionRequestData":{
                "appId":123,"secureRTSPSupported":false,
                "metaData":[{"key":"GSStreamerType","value":"WebRTC"}]
            },
            "connectionInfo":[{
                "usage":14,"appLevelProtocol":4,"ip":"seat.example","port":8443,
                "resourcePath":"/nvst/"
            }]
        }});
        let mut previous = parse_session(&initial, base, "123", true).unwrap();
        previous.signaling_reconnect = true;
        let poll = json!({"session":{
            "sessionId":"seat-1","status":3,
            "sessionControlInfo":{"ip":"control.example","port":443},
            "sessionRequestData":{"appId":123},
            "connectionInfo":[{"usage":16,"ip":"native.example","port":322}]
        }});
        let next = parse_session_inner(&poll, base, "123", false, Some(&previous)).unwrap();
        assert_eq!(next.transport_mode, "webrtc");
        assert!(next.signaling_reconnect);
        assert_eq!(next.signaling_url.as_deref(), Some("wss://native.example/nvst/"));
        assert_ne!(next.signaling_url, previous.signaling_url);
    }

    #[test]
    fn session_urls_use_the_native_bounded_id_alphabet() {
        assert!(valid_session_id("seat-1_A"));
        assert!(!valid_session_id(""));
        assert!(!valid_session_id("seat.1"));
        assert!(!valid_session_id("seat/1"));
        assert!(!valid_session_id(&"a".repeat(257)));
        assert!(session_item_url("https://example.com/", "seat.1").is_err());
        assert!(session_item_url("http://127.0.0.1/", "seat-1").is_err());
        assert!(session_item_url("https://user@example.com/", "seat-1").is_err());
        assert_eq!(
            session_item_url("https://example.com/", "seat-1")
                .unwrap()
                .as_str(),
            "https://example.com/v2/session/seat-1"
        );
    }

    #[test]
    fn control_endpoint_normalization_is_credential_free_and_public() {
        assert_eq!(
            learned_control_base("control.example:443").as_deref(),
            Some("https://control.example")
        );
        assert_eq!(
            learned_control_base("https://control.example/some/path").as_deref(),
            Some("https://control.example")
        );
        assert!(learned_control_base("127.0.0.1").is_none());
        assert!(learned_control_base("control.example:444").is_none());
        assert!(learned_control_base("https://user@control.example/").is_none());
    }

    #[test]
    fn response_status_accepts_numeric_strings() {
        assert!(validate_response(
            reqwest::StatusCode::OK,
            &json!({"requestStatus":{"statusCode":"1"}}),
            "test",
        )
        .is_ok());
        assert!(validate_response(
            reqwest::StatusCode::OK,
            &json!({"requestStatus":{"statusCode":"2"}}),
            "test",
        )
        .is_err());
    }

    #[test]
    fn poll_rejects_a_different_session() {
        let previous = parse_session(
            &json!({"session":{"sessionId":"seat-1","status":2}}),
            "https://example.com/",
            "1",
            false,
        )
        .unwrap();
        let payload = json!({"session":{"sessionId":"seat-2","status":2}});
        assert!(parse_session_inner(
            &payload,
            "https://example.com/",
            "1",
            false,
            Some(&previous),
        )
        .is_err());
    }

    #[test]
    fn native_media_selection_does_not_invent_a_webrtc_fallback() {
        let payload = json!({"session":{
            "sessionId":"seat-1","status":3,
            "connectionInfo":[{
                "usage":14,"appLevelProtocol":4,"ip":"seat.example","port":8443,
                "resourcePath":"/nvst/"
            }]
        }});
        let native = parse_session(&payload, "https://example.com/", "1", false).unwrap();
        assert!(native.media_connection_info.is_none());
        let webrtc = parse_session(&payload, "https://example.com/", "1", true).unwrap();
        assert_eq!(webrtc.media_connection_info.unwrap()["port"], 8443);
    }

    #[test]
    fn media_selection_skips_invalid_entries_only_for_webrtc() {
        let connections = json!([
            {"usage":2,"ip":"invalid.example","port":0},
            {"usage":2,"ip":"good.example","port":5000},
            {"usage":17,"ip":"other.example","port":6000}
        ]);
        let connections = connections.as_array().unwrap();
        assert!(select_media_connection(connections, false).is_none());
        assert_eq!(
            select_media_connection(connections, true).unwrap()["port"],
            5000
        );
    }

    #[test]
    fn webrtc_descriptors_match_native_address_port_and_path_rules() {
        for (connection, expected) in [
            (
                json!({"usage":14,"appLevelProtocol":4,"ip":"203.0.113.8","port":8443,"resourcePath":"wss://signaling.example:9443/nvst/custom/"}),
                "wss://signaling.example:9443/nvst/custom/",
            ),
            (
                json!({"usage":14,"appLevelProtocol":4,"ip":"seat.partner.example","resourcePath":"/nvst/"}),
                "wss://seat.partner.example/nvst/",
            ),
            (
                json!({"usage":14,"resourcePath":"wss://seat.partner.example:9443/custom/"}),
                "wss://seat.partner.example:9443/custom/",
            ),
            (
                json!({"usage":14,"appLevelProtocol":4,"ip":"2001:db8::1","port":8443}),
                "wss://[2001:db8::1]:8443/nvst/",
            ),
        ] {
            let connections = vec![connection];
            assert_eq!(
                select_webrtc_endpoint(&connections).unwrap().0,
                expected
            );
        }
        for connection in [
            json!({"usage":2,"ip":"seat.example","port":322}),
            json!({"usage":15,"ip":"seat.example","port":322}),
            json!({"usage":14,"resourcePath":"rtsps://user:password@seat.example:322"}),
            json!({"usage":14,"resourcePath":"wss://user:password@seat.example/nvst/"}),
            json!({"usage":14,"ip":"seat.example","port":65536}),
            json!({"usage":14,"ip":"0.0.0.0","port":443}),
        ] {
            assert!(select_webrtc_endpoint(&[connection]).is_none());
        }
    }

    #[test]
    fn explicit_webrtc_endpoint_wins_over_legacy_descriptors() {
        let connections = json!([
            {"usage":16,"ip":"legacy.nvidiagrid.net","port":48322},
            {"usage":14,"appLevelProtocol":6,"resourcePath":"rtsps://legacy.nvidiagrid.net:322"},
            {"usage":14,"appLevelProtocol":6,"resourcePath":"wss://browser.nvidiagrid.net:9443/custom/"}
        ]);
        let connections = connections.as_array().unwrap();
        assert_eq!(
            select_webrtc_endpoint(connections).unwrap().0,
            "wss://browser.nvidiagrid.net:9443/custom/"
        );
        let connections = json!([
            {"usage":16,"ip":"legacy.nvidiagrid.net","port":48322},
            {"usage":14,"appLevelProtocol":6,"resourcePath":"rtsps://browser-alias.nvidiagrid.net:322"}
        ]);
        assert_eq!(
            select_webrtc_endpoint(connections.as_array().unwrap()).unwrap().0,
            "wss://browser-alias.nvidiagrid.net/nvst/"
        );
    }

    #[test]
    fn unspecified_endpoint_hosts_are_rejected() {
        let payload = json!({"session":{
            "sessionId":"seat-1","status":3,
            "connectionInfo":[{
                "usage":14,"appLevelProtocol":4,"ip":"0.0.0.0","port":8443,
                "resourcePath":"/nvst/"
            }]
        }});
        let session = parse_session(&payload, "https://example.com/", "1", true).unwrap();
        assert!(session.signaling_url.is_none());
    }

    #[test]
    fn delete_body_is_validated_like_the_native_stop_response() {
        assert!(validate_delete_body(reqwest::StatusCode::OK, b"").is_ok());
        assert!(validate_delete_body(reqwest::StatusCode::OK, b"not-json").is_err());
        assert!(validate_delete_body(
            reqwest::StatusCode::OK,
            br#"{"requestStatus":{"statusCode":2}}"#,
        )
        .is_err());
        assert!(validate_delete_body(
            reqwest::StatusCode::OK,
            br#"{"requestStatus":{"statusCode":1}}"#,
        )
        .is_ok());
        assert!(validate_delete_body(reqwest::StatusCode::OK, b"{}").is_ok());
    }

    #[test]
    fn request_profile_survives_a_poll_without_request_metadata() {
        let body = build_create_body("123", Some("Test Game"), "device", StreamConfig::default())
            .unwrap();
        let initial = json!({"session":{
            "sessionId":"seat-1","status":3,
            "connectionInfo":[{
                "usage":14,"appLevelProtocol":4,"ip":"seat.example","port":8443,
                "resourcePath":"/nvst/"
            }]
        }});
        let mut created = parse_session(&initial, "https://example.com/", "123", true).unwrap();
        apply_request_profile(&mut created, &body, StreamConfig::default());
        assert_eq!(created.negotiated_stream_profile["codec"], "H264");
        assert_eq!(created.negotiated_stream_profile["codecSource"], "request");
        assert_eq!(created.negotiated_stream_profile["bitDepth"], 8);
        assert_eq!(created.negotiated_stream_profile["colorQuality"], "8bit_420");
        assert_eq!(created.negotiated_stream_profile["resolution"], "960x540");
        assert_eq!(created.negotiated_stream_profile["enableHdr"], false);

        let poll = json!({"session":{
            "sessionId":"seat-1","status":3,
            "connectionInfo":[{
                "usage":14,"appLevelProtocol":4,"ip":"new-seat.example","port":9443,
                "resourcePath":"/nvst/"
            }]
        }});
        let polled = parse_session_inner(
            &poll,
            "https://example.com/",
            "123",
            false,
            Some(&created),
        )
        .unwrap();
        assert_eq!(polled.transport_mode, "webrtc");
        assert_eq!(polled.negotiated_stream_profile["codec"], "H264");
        assert_eq!(polled.negotiated_stream_profile["bitDepth"], 8);
        assert_eq!(polled.negotiated_stream_profile["resolution"], "960x540");
        assert_eq!(
            polled.signaling_url.as_deref(),
            Some("wss://new-seat.example:9443/nvst/")
        );
    }

    #[test]
    fn server_profile_is_not_overwritten_by_the_request_profile() {
        let previous = Session {
            session_id: "A".to_owned(),
            transport_mode: "webrtc".to_owned(),
            negotiated_stream_profile: json!({
                "codec":"H264","codecSource":"request","resolution":"1920x1080","fps":60,
                "enableHdr":false,"enableHdrSource":"request"
            }),
            ..Session::default()
        };
        let payload = json!({"session":{
            "sessionId":"A","status":3,"sdrHdrMode":1,
            "sessionRequestData":{
                "clientRequestMonitorSettings":[{
                    "widthInPixels":1280,"heightInPixels":720,"framesPerSecond":30
                }],
                "requestedStreamingFeatures":{"codec":3,"bitDepth":1,"chromaFormat":0}
            },
            "negotiatedStreamProfile":{"codec":"AV1"}
        }});
        let mut next = parse_session_inner(
            &payload,
            "https://example.com/",
            "123",
            false,
            Some(&previous),
        )
        .unwrap();
        assert_eq!(next.transport_mode, "webrtc");
        assert_eq!(next.negotiated_stream_profile["codec"], "AV1");
        assert_eq!(next.negotiated_stream_profile["resolution"], "1280x720");
        assert_eq!(next.negotiated_stream_profile["fps"], 30);
        assert_eq!(next.negotiated_stream_profile["enableHdr"], true);

        let mut other = Session {
            session_id: "B".to_owned(),
            transport_mode: "nvst".to_owned(),
            ..Session::default()
        };
        preserve_session_profile(&mut other, &previous);
        assert_eq!(other.transport_mode, "nvst");
        next.session_id = "B".to_owned();
        preserve_session_profile(&mut next, &previous);
        assert_eq!(next.negotiated_stream_profile["codec"], "AV1");
    }

    #[test]
    fn partial_finalized_color_preserves_components_not_preferences() {
        for (color, depth, chroma) in [
            ("8bit_420", 0, 0),
            ("10bit_420", 1, 0),
            ("10bit_444", 1, 1),
        ] {
            let previous = parse_session(
                &json!({"session":{
                    "sessionId":"seat","status":2,"sdrHdrMode":1,
                    "finalizedStreamingFeatures":{
                        "codec":2,"bitDepth":depth,"chromaFormat":chroma
                    }
                }}),
                "https://example.com/",
                "123",
                false,
            )
            .unwrap();
            let partial = parse_session_inner(
                &json!({"session":{"sessionId":"seat","status":2}}),
                "https://example.com/",
                "123",
                false,
                Some(&previous),
            )
            .unwrap();
            assert_eq!(partial.negotiated_stream_profile["colorQuality"], color);
            assert_eq!(partial.negotiated_stream_profile["enableHdr"], true);
            assert_eq!(
                partial.negotiated_stream_profile["bitDepth"],
                if depth == 1 { 10 } else { 8 }
            );
            assert_eq!(partial.negotiated_stream_profile["chromaFormat"], chroma);

            let downgrade = parse_session_inner(
                &json!({"session":{
                    "sessionId":"seat","status":2,"sdrHdrMode":0,
                    "finalizedStreamingFeatures":{"bitDepth":0}
                }}),
                "https://example.com/",
                "123",
                false,
                Some(&previous),
            )
            .unwrap();
            assert_eq!(downgrade.negotiated_stream_profile["bitDepth"], 8);
            assert_eq!(downgrade.negotiated_stream_profile["chromaFormat"], chroma);
            assert_eq!(downgrade.negotiated_stream_profile["enableHdr"], false);

            let chroma_only = parse_session_inner(
                &json!({"session":{
                    "sessionId":"seat","status":2,
                    "finalizedStreamingFeatures":{"chromaFormat":0}
                }}),
                "https://example.com/",
                "123",
                false,
                Some(&previous),
            )
            .unwrap();
            assert_eq!(chroma_only.negotiated_stream_profile["chromaFormat"], 0);
            assert_eq!(
                chroma_only.negotiated_stream_profile["bitDepth"],
                if depth == 1 { 10 } else { 8 }
            );

            let invalid = parse_session_inner(
                &json!({"session":{
                    "sessionId":"seat","status":2,
                    "finalizedStreamingFeatures":{"bitDepth":99}
                }}),
                "https://example.com/",
                "123",
                false,
                Some(&previous),
            )
            .unwrap();
            assert!(invalid.negotiated_stream_profile["colorQuality"].is_null());
            let mut other = Session {
                session_id: "other".to_owned(),
                ..Session::default()
            };
            preserve_session_profile(&mut other, &previous);
            assert!(other.negotiated_stream_profile["colorQuality"].is_null());
        }
    }

    #[test]
    fn finalized_hevc_profile_is_retained_across_poll() {
        let initial = json!({"session":{
            "sessionId":"seat-1","status":3,"sdrHdrMode":1,
            "sessionRequestData":{
                "clientRequestMonitorSettings":[{
                    "widthInPixels":1920,"heightInPixels":1080,"framesPerSecond":60
                }],
                "requestedStreamingFeatures":{"bitDepth":0,"chromaFormat":0}
            },
            "finalizedStreamingFeatures":{"bitDepth":1},
            "negotiatedStreamProfile":{"codec":"hevc"},
            "connectionInfo":[{
                "usage":14,"appLevelProtocol":4,"ip":"seat.example","port":8443,
                "resourcePath":"/nvst/"
            }]
        }});
        let mut previous = parse_session(&initial, "https://example.com/", "123", true).unwrap();
        assert_eq!(previous.negotiated_stream_profile["codec"], "H265");
        assert_eq!(previous.negotiated_stream_profile["bitDepth"], 10);
        assert_eq!(previous.negotiated_stream_profile["bitDepthSource"], "finalized");
        assert_eq!(previous.negotiated_stream_profile["colorQuality"], "10bit_420");
        assert_eq!(previous.negotiated_stream_profile["enableHdr"], true);
        previous.hdr_downgrade = json!({"reason":"test"});
        previous.catalog_app_id = Some("123".to_owned());

        let poll = json!({"session":{"sessionId":"seat-1","status":3}});
        let polled = parse_session_inner(
            &poll,
            "https://example.com/",
            "123",
            false,
            Some(&previous),
        )
        .unwrap();
        assert_eq!(polled.negotiated_stream_profile["codec"], "H265");
        assert_eq!(polled.negotiated_stream_profile["codecSource"], "server");
        assert_eq!(polled.negotiated_stream_profile["bitDepth"], 10);
        assert_eq!(polled.negotiated_stream_profile["resolution"], "1920x1080");
        assert_eq!(polled.negotiated_stream_profile["fps"], 60);
        assert_eq!(polled.hdr_downgrade, json!({"reason":"test"}));
        assert_eq!(polled.catalog_app_id.as_deref(), Some("123"));
    }

    #[test]
    fn poll_requires_an_active_control_endpoint() {
        let mut client = GfnClient {
            http: Default::default(),
            device_id: "device".to_owned(),
            tokens: None,
            user: None,
            provider: Default::default(),
            vpc_id: None,
        };
        let current = Session {
            session_id: "seat-1".to_owned(),
            ..Session::default()
        };
        assert!(client.poll_session(&current).is_err());
    }
}
