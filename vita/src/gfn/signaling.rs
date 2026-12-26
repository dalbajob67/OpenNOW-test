//! NVST/WebRTC signaling transport.
//!
//! The WebSocket worker owns the blocking socket. The UI and RTC loop poll a
//! channel for offers/candidates and send answers through another channel.

use std::io::ErrorKind;
use std::net::TcpStream;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender, TryRecvError};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tungstenite::client::IntoClientRequest;
use tungstenite::stream::MaybeTlsStream;
use tungstenite::{Message, WebSocket};

use super::{random_hex, Session, PLAY_ORIGIN};

const MAX_SIGNALING_BYTES: usize = 512 * 1024;
const MAX_SDP_BYTES: usize = 256 * 1024;
const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(5);
const READ_POLL_INTERVAL: Duration = Duration::from_millis(100);

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct IceCandidate {
    pub candidate: String,
    #[serde(default)]
    pub sdp_mid: Option<String>,
    #[serde(default)]
    pub sdp_m_line_index: Option<u16>,
    #[serde(default)]
    pub username_fragment: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Incoming {
    Offer(String),
    Candidate(IceCandidate),
    Closed(String),
}

#[derive(Debug)]
enum Command {
    Peer(Value),
    Raw(Value),
    Stop,
}

/// A pollable signaling connection. Dropping it asks the worker to close the
/// socket and joins the worker after its short read poll interval.
pub struct SignalingClient {
    outgoing: Sender<Command>,
    incoming: Receiver<Result<Incoming, String>>,
    stopped: Arc<AtomicBool>,
    finished: Arc<AtomicBool>,
    worker: Option<JoinHandle<()>>,
}

impl SignalingClient {
    pub fn connect(session: &Session, width: u32, height: u32) -> Result<Self> {
        let signaling_url = session
            .signaling_url
            .as_deref()
            .filter(|url| !url.trim().is_empty())
            .ok_or_else(|| anyhow!("WebRTC session has no signalingUrl"))?;
        let peer_name = format!("peer-{}", random_hex(12));
        let reconnect = session.signaling_reconnect;
        let url = sign_in_url_with_reconnect(
            signaling_url,
            &session.session_id,
            &peer_name,
            reconnect,
        )?;
        // tungstenite's `url` feature is not enabled in this crate. Its
        // string/`http::Uri` request conversions are always available, so use
        // the URL's string form instead of requiring that optional feature.
        let mut request = url
            .as_str()
            .into_client_request()
            .context("could not construct signaling request")?;
        request.headers_mut().insert(
            "Origin",
            tungstenite::http::HeaderValue::from_static(PLAY_ORIGIN),
        );
        request.headers_mut().insert(
            "User-Agent",
            tungstenite::http::HeaderValue::from_static(
                "Mozilla/5.0 (Windows NT 10.0; Win64; x64) Chrome/131.0.0.0 Safari/537.36",
            ),
        );
        let protocol = format!("x-nv-sessionid.{}", session.session_id);
        request.headers_mut().insert(
            "Sec-WebSocket-Protocol",
            tungstenite::http::HeaderValue::from_str(&protocol)
                .context("invalid signaling session id")?,
        );
        let (outgoing, command_receiver) = mpsc::channel();
        let (incoming_sender, incoming) = mpsc::channel();
        let stopped = Arc::new(AtomicBool::new(false));
        let finished = Arc::new(AtomicBool::new(false));
        let thread_stopped = Arc::clone(&stopped);
        let thread_finished = Arc::clone(&finished);
        let worker = std::thread::Builder::new()
            .name("opennow-vita-signaling".to_owned())
            .spawn(move || {
                let _ = run_signaling(
                    request,
                    peer_name,
                    width,
                    height,
                    command_receiver,
                    incoming_sender,
                    &thread_stopped,
                );
                thread_finished.store(true, Ordering::Release);
            })
            .context("could not start signaling worker")?;
        Ok(Self {
            outgoing,
            incoming,
            stopped,
            finished,
            worker: Some(worker),
        })
    }

    pub fn send_peer(&self, payload: Value) -> Result<()> {
        self.outgoing
            .send(Command::Peer(payload))
            .map_err(|_| anyhow!("signaling worker is not running"))
    }

    pub fn send_raw(&self, payload: Value) -> Result<()> {
        self.outgoing
            .send(Command::Raw(payload))
            .map_err(|_| anyhow!("signaling worker is not running"))
    }

    /// Returns one queued event, if available. Errors are returned as `Err` and
    /// the connection is then finished.
    pub fn poll(&self) -> Option<Result<Incoming, String>> {
        match self.incoming.try_recv() {
            Ok(event) => Some(event),
            Err(TryRecvError::Empty) | Err(TryRecvError::Disconnected) => None,
        }
    }

    pub fn is_finished(&self) -> bool {
        self.finished.load(Ordering::Acquire)
    }
}

impl Drop for SignalingClient {
    fn drop(&mut self) {
        self.stopped.store(true, Ordering::Release);
        let _ = self.outgoing.send(Command::Stop);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

fn run_signaling(
    request: tungstenite::http::Request<()>,
    peer_name: String,
    width: u32,
    height: u32,
    command_receiver: Receiver<Command>,
    incoming_sender: Sender<Result<Incoming, String>>,
    stopped: &AtomicBool,
) -> Result<()> {
    let result = run_signaling_inner(
        request,
        peer_name,
        width,
        height,
        command_receiver,
        incoming_sender.clone(),
        stopped,
    );
    if let Err(error) = &result {
        let _ = incoming_sender.send(Err(error.to_string()));
    }
    result
}

fn run_signaling_inner(
    request: tungstenite::http::Request<()>,
    peer_name: String,
    width: u32,
    height: u32,
    command_receiver: Receiver<Command>,
    incoming_sender: Sender<Result<Incoming, String>>,
    stopped: &AtomicBool,
) -> Result<()> {
    let (mut socket, _) = tungstenite::connect(request)
        .map_err(|error| anyhow!("signaling connection failed: {error}"))?;
    set_read_poll_timeout(&socket);
    let mut protocol = Protocol::new(peer_name);
    send_socket(&mut socket, &protocol.peer_info(width, height))?;
    let mut heartbeat_at = Instant::now();
    loop {
        if stopped.load(Ordering::Acquire) {
            return Ok(());
        }
        for _ in 0..32 {
            match command_receiver.try_recv() {
                Ok(Command::Peer(payload)) => {
                    let packet = protocol.peer_message(payload);
                    send_socket(&mut socket, &packet)?;
                }
                Ok(Command::Raw(payload)) => send_socket(&mut socket, &payload)?,
                Ok(Command::Stop) => return Ok(()),
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => return Ok(()),
            }
        }
        if heartbeat_at.elapsed() >= HEARTBEAT_INTERVAL {
            send_socket(&mut socket, &json!({"hb":1}))?;
            heartbeat_at = Instant::now();
        }
        match socket.read() {
            Ok(Message::Text(text)) => {
                let (replies, incoming) = protocol
                    .receive(&text.to_string())
                    .map_err(|error| anyhow!(error))?;
                for reply in replies {
                    send_socket(&mut socket, &reply)?;
                }
                if let Some(incoming) = incoming {
                    let closed = matches!(incoming, Incoming::Closed(_));
                    incoming_sender
                        .send(Ok(incoming))
                        .map_err(|_| anyhow!("signaling event receiver closed"))?;
                    if closed {
                        return Ok(());
                    }
                }
            }
            Ok(Message::Binary(bytes)) => {
                let text = String::from_utf8(bytes.to_vec())
                    .map_err(|_| anyhow!("signaling message is not UTF-8"))?;
                let (replies, incoming) = protocol
                    .receive(&text)
                    .map_err(|error| anyhow!(error))?;
                for reply in replies {
                    send_socket(&mut socket, &reply)?;
                }
                if let Some(incoming) = incoming {
                    let closed = matches!(incoming, Incoming::Closed(_));
                    incoming_sender
                        .send(Ok(incoming))
                        .map_err(|_| anyhow!("signaling event receiver closed"))?;
                    if closed {
                        return Ok(());
                    }
                }
            }
            Ok(Message::Ping(payload)) => {
                socket
                    .send(Message::Pong(payload))
                    .map_err(|error| anyhow!("signaling pong failed: {error}"))?;
            }
            Ok(Message::Pong(_)) => {}
            Ok(Message::Close(_)) => return Ok(()),
            Ok(_) => {}
            Err(tungstenite::Error::Io(error))
                if matches!(error.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {}
            Err(tungstenite::Error::ConnectionClosed)
            | Err(tungstenite::Error::AlreadyClosed) => return Ok(()),
            Err(error) => return Err(anyhow!("signaling read failed: {error}")),
        }
    }
}

fn set_read_poll_timeout(socket: &WebSocket<MaybeTlsStream<TcpStream>>) {
    match socket.get_ref() {
        MaybeTlsStream::Plain(stream) => {
            let _ = stream.set_read_timeout(Some(READ_POLL_INTERVAL));
        }
        MaybeTlsStream::Rustls(stream) => {
            let _ = stream.sock.set_read_timeout(Some(READ_POLL_INTERVAL));
        }
        _ => {}
    }
}

fn send_socket(socket: &mut WebSocket<MaybeTlsStream<TcpStream>>, payload: &Value) -> Result<()> {
    let text = payload.to_string();
    if text.len() > MAX_SIGNALING_BYTES {
        bail!("outgoing signaling message exceeds size limit");
    }
    socket
        .send(Message::Text(text.into()))
        .map_err(|error| anyhow!("signaling write failed: {error}"))?;
    socket
        .flush()
        .map_err(|error| anyhow!("signaling flush failed: {error}"))
}

/// Builds the credential-free WSS sign-in URL used by NVST signaling.
pub fn sign_in_url(base: &str, session_id: &str, peer: &str) -> Result<String> {
    sign_in_url_with_reconnect(base, session_id, peer, false)
}

fn sign_in_url_with_reconnect(
    base: &str,
    session_id: &str,
    peer: &str,
    reconnect: bool,
) -> Result<String> {
    let uri: tungstenite::http::Uri = base.parse().context("invalid signalingUrl")?;
    let authority = uri
        .authority()
        .ok_or_else(|| anyhow!("signaling URL has no host"))?;
    let test_plaintext =
        cfg!(test) && uri.scheme_str() == Some("ws") && uri.host() == Some("127.0.0.1");
    if (uri.scheme_str() != Some("wss") && !test_plaintext)
        || authority.as_str().contains('@')
        || base.contains('#')
    {
        bail!("signaling requires a credential-free WSS endpoint");
    }
    let path = uri.path().trim_end_matches('/');
    let path = if path.ends_with("/sign_in") {
        path.to_owned()
    } else {
        format!("{path}/sign_in")
    };
    // The sign-in endpoint owns its query string. In particular, do not carry
    // stale parameters from a previously negotiated signalingUrl into a new
    // pairing request.
    let reconnect = if reconnect { "&reconnect=1" } else { "" };
    let scheme = if test_plaintext { "ws" } else { "wss" };
    Ok(format!(
        "{scheme}://{authority}{path}?peer_id={}&version=3.0&peer_role=1&pairing_id={}{reconnect}",
        query_component(peer),
        query_component(session_id)
    ))
}

fn query_component(value: &str) -> String {
    let mut encoded = String::new();
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            encoded.push(char::from(byte));
        } else {
            use std::fmt::Write;
            let _ = write!(encoded, "%{byte:02X}");
        }
    }
    encoded
}

struct Protocol {
    peer_name: String,
    peer_id: u64,
    remote_id: u64,
    ack: u64,
}

impl Protocol {
    fn new(peer_name: String) -> Self {
        Self {
            peer_name,
            peer_id: 0,
            remote_id: 1,
            ack: 0,
        }
    }

    fn peer_info(&mut self, width: u32, height: u32) -> Value {
        self.ack += 1;
        json!({"ackid":self.ack,"peer_info":{
            "browser":"Chrome","browserVersion":"131.0.0.0","connected":true,
            "id":self.peer_id,"name":self.peer_name,"peer_role":1,
            "resolution":format!("{width}x{height}"),"version":3,
            "signalingVersion":"3.0"
        }})
    }

    fn peer_message(&mut self, payload: Value) -> Value {
        self.ack += 1;
        json!({"ackid":self.ack,"peer_msg":{
            "from":self.peer_id,"to":self.remote_id,"msg":payload.to_string()
        }})
    }

    fn receive(&mut self, text: &str) -> Result<(Vec<Value>, Option<Incoming>), String> {
        if text.len() > MAX_SIGNALING_BYTES {
            return Err("signaling message exceeds size limit".to_owned());
        }
        let packet: Value =
            serde_json::from_str(text).map_err(|_| "invalid signaling JSON".to_owned())?;
        if packet["peer_info"]["name"].as_str() == Some(self.peer_name.as_str()) {
            if let Some(id) = packet["peer_info"]["id"].as_u64() {
                self.peer_id = id;
            }
        }
        let mut replies = Vec::new();
        if let Some(ack) = packet["ackid"].as_u64()
            && packet["peer_info"]["id"].as_u64() != Some(self.peer_id)
        {
            replies.push(json!({"ack":ack}));
        }
        if packet["hb"].as_u64().is_some_and(|hb| hb != 0) {
            replies.push(json!({"hb":1}));
            return Ok((replies, None));
        }
        if packet["error"].as_str() == Some("peerRemoved") {
            return Ok((replies, Some(Incoming::Closed("peer-removed".to_owned()))));
        }
        if packet.get("error").is_some_and(|value| !value.is_null()) {
            return Err("server rejected signaling request".to_owned());
        }
        let Some(message) = packet["peer_msg"]["msg"].as_str() else {
            return Ok((replies, None));
        };
        if let Some(id) = packet["peer_msg"]["from"].as_u64() {
            self.remote_id = id;
        }
        if message.trim() == "BYE" {
            return Ok((replies, Some(Incoming::Closed("bye".to_owned()))));
        }
        let payload: Value = serde_json::from_str(message)
            .map_err(|_| "invalid nested peer message".to_owned())?;
        if payload["type"].as_str() == Some("offer") {
            let sdp = payload["sdp"]
                .as_str()
                .filter(|sdp| !sdp.is_empty() && sdp.len() <= MAX_SDP_BYTES)
                .ok_or_else(|| "offer SDP is missing or too large".to_owned())?;
            return Ok((replies, Some(Incoming::Offer(sdp.to_owned()))));
        }
        if payload["candidate"].is_string() {
            let mut candidate: IceCandidate = serde_json::from_value(payload)
                .map_err(|_| "invalid remote ICE candidate".to_owned())?;
            if candidate.candidate.len() > 4096 {
                return Err("remote ICE candidate exceeds size limit".to_owned());
            }
            if candidate.sdp_mid.is_none() && candidate.sdp_m_line_index.is_none() {
                candidate.sdp_m_line_index = Some(0);
            }
            return Ok((replies, Some(Incoming::Candidate(candidate))));
        }
        Ok((replies, None))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sign_in_url_matches_nvst_shape() {
        let url = sign_in_url(
            "wss://seat.example:9443/nvst/",
            "session id",
            "peer-abc",
        )
        .unwrap();
        assert_eq!(
            url,
            "wss://seat.example:9443/nvst/sign_in?peer_id=peer-abc&version=3.0&peer_role=1&pairing_id=session%20id"
        );
        assert_eq!(
            sign_in_url("wss://seat.example:443/nvst/", "s", "p").unwrap(),
            "wss://seat.example:443/nvst/sign_in?peer_id=p&version=3.0&peer_role=1&pairing_id=s"
        );
        assert!(sign_in_url("https://seat.example/nvst/", "s", "p").is_err());
        assert!(sign_in_url("wss://user@seat.example/nvst/", "s", "p").is_err());
        assert_eq!(
            sign_in_url("wss://seat.example/nvst/?old=ignored", "s", "p").unwrap(),
            "wss://seat.example/nvst/sign_in?peer_id=p&version=3.0&peer_role=1&pairing_id=s"
        );
        assert_eq!(
            sign_in_url_with_reconnect("wss://seat.example/nvst/sign_in", "s", "p", true)
                .unwrap(),
            "wss://seat.example/nvst/sign_in?peer_id=p&version=3.0&peer_role=1&pairing_id=s&reconnect=1"
        );
    }

    #[test]
    fn protocol_wraps_answers_and_parses_offers() {
        let mut protocol = Protocol::new("peer-test".to_owned());
        let info = protocol.peer_info(960, 540);
        assert_eq!(info["peer_info"]["resolution"], "960x540");
        let answer = protocol.peer_message(json!({"type":"answer","sdp":"local"}));
        let nested: Value = serde_json::from_str(answer["peer_msg"]["msg"].as_str().unwrap()).unwrap();
        assert_eq!(nested["type"], "answer");

        let incoming = json!({"peer_msg":{"from":9,"msg":json!({"type":"offer","sdp":"v=0"}).to_string()}});
        let (_, event) = protocol.receive(&incoming.to_string()).unwrap();
        assert_eq!(event, Some(Incoming::Offer("v=0".to_owned())));
        assert_eq!(protocol.remote_id, 9);
    }

    #[test]
    fn heartbeat_and_candidate_defaults_are_handled() {
        let mut protocol = Protocol::new("peer-test".to_owned());
        let (replies, event) = protocol.receive(&json!({"hb":1}).to_string()).unwrap();
        assert_eq!(replies, vec![json!({"hb":1})]);
        assert!(event.is_none());
        let candidate = json!({"peer_msg":{"msg":json!({"candidate":"candidate:test"}).to_string()}});
        let (_, event) = protocol.receive(&candidate.to_string()).unwrap();
        assert_eq!(
            event,
            Some(Incoming::Candidate(IceCandidate {
                candidate: "candidate:test".to_owned(),
                sdp_mid: None,
                sdp_m_line_index: Some(0),
                username_fragment: None,
            }))
        );
    }
}
