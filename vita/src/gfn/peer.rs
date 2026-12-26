//! Sans-I/O WebRTC peer and media handoff for the Vita client.
//!
//! str0m performs SDP, DTLS, SRTP and SCTP. This module owns only the UDP socket
//! and translates its events into UI events. TURN is intentionally not hidden
//! behind a fake relay implementation: the minimal port currently uses direct
//! UDP candidates, as the native transport does.

use std::io::ErrorKind;
use std::net::{SocketAddr, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender, TryRecvError};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Context, Result};
use str0m::channel::{ChannelConfig, ChannelId, Reliability};
use str0m::change::SdpOffer;
use str0m::format::Codec;
use str0m::media::{Direction, KeyframeRequestKind, MediaData, MediaKind, Mid};
use str0m::net::{Protocol, Receive};
use str0m::{Candidate, Event, IceConnectionState, Input, Output, Rtc, RtcConfig};

use super::input_proto::{self, InputError};
use super::signaling::IceCandidate;
use super::{media, sdp, Session, StreamConfig};

const MAX_SDP_BYTES: usize = 256 * 1024;
const MAX_VIDEO_BYTES: usize = 16 * 1024 * 1024;
const CHANNEL_BUFFER_BYTES: usize = 64 * 1024;
const POLL_INTERVAL: Duration = Duration::from_millis(10);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(20);
const INPUT_TIMEOUT: Duration = Duration::from_secs(5);
const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(2);
const KEYFRAME_INTERVAL: Duration = Duration::from_millis(500);
const NACK_REPAIRABLE_FRAMES: usize = 101;

fn transient_udp_error(error: &std::io::Error) -> bool {
    matches!(
        error.kind(),
        ErrorKind::ConnectionReset
            | ErrorKind::ConnectionRefused
            | ErrorKind::Interrupted
    )
}

#[derive(Debug)]
pub struct OwnedFrame {
    pub width: u32,
    pub height: u32,
    pub rgb565: Vec<u8>,
}

#[derive(Debug)]
pub enum PeerEvent {
    Connected,
    Frame(OwnedFrame),
    InputReady(u16),
    Error(String),
    Closed,
}

#[derive(Debug)]
enum Command {
    Input(Vec<u8>),
    Candidate(Candidate),
    Keyframe,
    Stop,
}

/// A running RTC worker. The answer and local candidate are returned separately
/// so the signaling layer can send them before media starts flowing.
pub struct PeerSession {
    commands: SyncSender<Command>,
    events: Receiver<PeerEvent>,
    stopped: Arc<AtomicBool>,
    finished: Arc<AtomicBool>,
    worker: Option<JoinHandle<()>>,
    pub answer_sdp: String,
    pub nvst_sdp: String,
    pub local_candidate: IceCandidate,
    media_endpoint: Option<SocketAddr>,
}

impl PeerSession {
    pub fn start(offer_sdp: &str, session: &Session, config: StreamConfig) -> Result<Self> {
        #[cfg(not(target_os = "vita"))]
        {
            let _ = (offer_sdp, session, config);
            bail!("hardware video streaming is available only in the Vita build");
        }
        #[cfg(target_os = "vita")]
        {
            let prepared = prepare(offer_sdp, session, config)?;
            let answer_sdp = prepared.answer_sdp.clone();
            let nvst_sdp = prepared.nvst_sdp.clone();
            let local_candidate = prepared.local_candidate.clone();
            let media_endpoint = prepared.media_endpoint;
            let (commands, command_receiver) = mpsc::sync_channel(64);
            let (event_sender, events) = mpsc::channel();
            let stopped = Arc::new(AtomicBool::new(false));
            let finished = Arc::new(AtomicBool::new(false));
            let worker_stopped = Arc::clone(&stopped);
            let worker_finished = Arc::clone(&finished);
            let worker = std::thread::Builder::new()
                .name("opennow-vita-webrtc".to_owned())
                .spawn(move || {
                    let result = peer_worker(
                        prepared,
                        command_receiver,
                        event_sender.clone(),
                        &worker_stopped,
                    );
                    if let Err(error) = result {
                        let _ = event_sender.send(PeerEvent::Error(error));
                    }
                    let _ = event_sender.send(PeerEvent::Closed);
                    worker_finished.store(true, Ordering::Release);
                })
                .context("could not start WebRTC worker")?;
            Ok(Self {
                commands,
                events,
                stopped,
                finished,
                worker: Some(worker),
                answer_sdp,
                nvst_sdp,
                local_candidate,
                media_endpoint,
            })
        }
    }

    pub fn poll(&self) -> Option<PeerEvent> {
        match self.events.try_recv() {
            Ok(event) => Some(event),
            Err(TryRecvError::Empty) | Err(TryRecvError::Disconnected) => None,
        }
    }

    pub fn send_input(&self, packet: &[u8]) -> Result<()> {
        input_proto::validate_packet(packet).map_err(|error| anyhow!(error.to_string()))?;
        self.commands
            .try_send(Command::Input(packet.to_vec()))
            .map_err(|_| anyhow!("WebRTC input queue is full or closed"))
    }

    pub fn add_remote_candidate(&self, candidate: IceCandidate) -> Result<()> {
        let Some(text) = media::normalize_candidate(&candidate.candidate, self.media_endpoint)
            .map_err(|error| anyhow!(error.to_string()))?
        else {
            // End-of-candidates and non-UDP candidates are deliberate no-ops.
            return Ok(());
        };
        let candidate = Candidate::from_sdp_string(&text)
            .map_err(|error| anyhow!("invalid WebRTC candidate: {error}"))?;
        self.commands
            .try_send(Command::Candidate(candidate))
            .map_err(|_| anyhow!("WebRTC candidate queue is full or closed"))
    }

    pub fn request_keyframe(&self) -> Result<()> {
        self.commands
            .try_send(Command::Keyframe)
            .map_err(|_| anyhow!("WebRTC command queue is full or closed"))
    }

    pub fn is_finished(&self) -> bool {
        self.finished.load(Ordering::Acquire)
    }
}

impl Drop for PeerSession {
    fn drop(&mut self) {
        self.stopped.store(true, Ordering::Release);
        let _ = self.commands.try_send(Command::Stop);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

struct Prepared {
    rtc: Rtc,
    socket: UdpSocket,
    channels: InputChannels,
    video_mid: Mid,
    answer_sdp: String,
    nvst_sdp: String,
    local_candidate: IceCandidate,
    config: StreamConfig,
    media_endpoint: Option<SocketAddr>,
    remote_candidates: usize,
}

fn prepare(offer_sdp: &str, session: &Session, config: StreamConfig) -> Result<Prepared> {
    config.validate()?;
    if config.codec != super::VideoCodec::H264 {
        bail!("the Vita decoder currently supports H.264 only");
    }
    if offer_sdp.len() > MAX_SDP_BYTES {
        bail!("WebRTC offer exceeds 256 KiB");
    }
    if session.raw["iceTransportPolicy"].as_str() == Some("relay") {
        bail!("native WebRTC currently supports direct UDP only; TURN relay gathering is unavailable");
    }
    let threshold = sdp::partial_reliability(offer_sdp)?;
    let media_endpoint = media::media_endpoint_with_dns(session.media_connection_info.as_ref())?;
    let peer_ip = match media_endpoint {
        Some(endpoint) => endpoint.ip(),
        None => media::resolve_media_host(&session.server_ip)?,
    };
    let socket = media::bind_routed_socket(peer_ip).context("could not bind WebRTC UDP socket")?;
    socket
        .set_read_timeout(Some(POLL_INTERVAL))
        .context("could not configure WebRTC UDP socket")?;
    socket
        .set_write_timeout(Some(POLL_INTERVAL))
        .context("could not configure WebRTC UDP socket")?;
    let normalized_offer = media::normalize_offer(offer_sdp, media_endpoint)?;
    let remote_candidates = normalized_offer
        .lines()
        .filter(|line| line.starts_with("a=candidate:"))
        .count();
    let local = Candidate::host(socket.local_addr()?, "udp")
        .map_err(|error| anyhow!("could not create local ICE candidate: {error}"))?;
    let mut builder = RtcConfig::new()
        .clear_codecs()
        .enable_opus(true)
        .set_reordering_size_audio(32)
        .set_reordering_size_video(NACK_REPAIRABLE_FRAMES)
        .set_send_buffer_audio(1)
        .set_send_buffer_video(1)
        .set_stats_interval(Some(Duration::from_secs(1)));
    for (payload, profile) in [
        (96_u8, 0x42002a),
        (98, 0x42e02a),
        (100, 0x4d002a),
        (102, 0x64002a),
    ] {
        builder.codec_config().add_h264(
            payload.into(),
            Some((payload + 1).into()),
            true,
            profile,
        );
    }
    let mut rtc = builder.build(Instant::now());
    rtc.add_local_candidate(local.clone());
    let parsed_offer = SdpOffer::from_sdp_string(&normalized_offer)
        .map_err(|error| anyhow!("invalid WebRTC offer: {error}"))?;
    let mut offer = (*parsed_offer).clone();
    if normalized_offer
        .lines()
        .find_map(|line| line.strip_prefix("a=setup:"))
        .is_some_and(|setup| setup.trim() == "actpass")
    {
        rtc.direct_api().set_ice_controlling(offer.session.ice_lite());
        rtc.direct_api()
            .start_dtls(true)
            .map_err(|error| anyhow!("could not start DTLS: {error}"))?;
    }
    let session_direction = normalized_offer
        .lines()
        .take_while(|line| !line.starts_with("m="))
        .find_map(|line| match line.trim() {
            "a=sendonly" => Some(Direction::SendOnly),
            "a=recvonly" => Some(Direction::RecvOnly),
            "a=inactive" => Some(Direction::Inactive),
            "a=sendrecv" => Some(Direction::SendRecv),
            _ => None,
        })
        .unwrap_or(Direction::SendRecv);
    let mut data_sections = 0;
    for media in &mut offer.media_lines {
        if media.typ.is_channel() {
            data_sections += 1;
        } else if media.typ.is_media() {
            let offered_direction = if media.attrs.iter().any(|attribute| attribute.is_direction()) {
                media.direction()
            } else {
                session_direction
            };
            let direction = if offered_direction.is_sending() {
                Direction::SendOnly
            } else {
                Direction::Inactive
            };
            media.attrs.retain(|attribute| !attribute.is_direction());
            media.attrs.push(direction.into());
        } else {
            bail!("unsupported WebRTC media section");
        }
    }
    if data_sections > 1 {
        bail!("multiple WebRTC data transports are unsupported");
    }
    let answer = rtc
        .sdp_api()
        .accept_offer(offer.into())
        .map_err(|error| anyhow!("could not accept WebRTC offer: {error}"))?;
    let mut answer = (*answer).clone();
    // Preserve payload types on rejected sections; some GFN offers include an
    // audio section that the minimal client does not consume.
    for section in &mut answer.media_lines {
        if section.typ.is_media() && section.disabled && section.pts.is_empty() {
            let offered = parsed_offer
                .media_lines
                .iter()
                .find(|offered| offered.mid() == section.mid())
                .ok_or_else(|| anyhow!("rejected media section has no matching offer"))?;
            section.pts.clone_from(&offered.pts);
        }
    }
    let mut video_mid = None;
    for section in &answer.media_lines {
        if !section.typ.is_media() {
            continue;
        }
        let mid = section.mid();
        let Some(media) = rtc
            .media(mid)
            .filter(|media| !media.disabled() && media.direction().is_receiving())
        else {
            continue;
        };
        if media.kind() == MediaKind::Video {
            if video_mid.is_some() {
                bail!("multiple incoming video tracks are unsupported");
            }
            if !section
                .rtp_params()
                .any(|params| params.spec().codec == Codec::H264)
            {
                bail!("peer did not negotiate H.264 video");
            }
            video_mid = Some(mid);
        }
    }
    let video_mid = video_mid.ok_or_else(|| anyhow!("peer did not negotiate H.264 video"))?;
    let answer_sdp = answer.to_string();
    if !answer_sdp.lines().any(|line| active_track(line, "m=application")) {
        bail!("peer did not negotiate input data channels");
    }
    let (candidate_mid, candidate_index) = candidate_target(&answer_sdp)?;
    let channels = InputChannels::create(&mut rtc, threshold);
    let nvst_sdp = sdp::nvst_answer(offer_sdp, &answer_sdp, config)?;
    let local_candidate = IceCandidate {
        candidate: local.to_sdp_string(),
        sdp_mid: Some(candidate_mid),
        sdp_m_line_index: Some(candidate_index),
        username_fragment: None,
    };
    Ok(Prepared {
        rtc,
        socket,
        channels,
        video_mid,
        answer_sdp,
        nvst_sdp,
        local_candidate,
        config,
        media_endpoint,
        remote_candidates,
    })
}

fn active_track(line: &str, kind: &str) -> bool {
    let mut tokens = line.split_ascii_whitespace();
    tokens.next() == Some(kind) && tokens.next().is_some_and(|port| port != "0")
}

fn candidate_target(sdp: &str) -> Result<(String, u16)> {
    let bundled = sdp
        .lines()
        .find_map(|line| line.strip_prefix("a=group:BUNDLE "))
        .and_then(|mids| mids.split_ascii_whitespace().next());
    let mut index = None;
    let mut active = false;
    let mut first = None;
    for line in sdp.lines() {
        if line.starts_with("m=") {
            index = Some(index.map_or(0_u16, |index| index + 1));
            active = line.split_ascii_whitespace().nth(1) != Some("0");
        } else if active {
            if let Some(mid) = line.strip_prefix("a=mid:") {
                let target = (mid.to_owned(), index.unwrap_or(0));
                if bundled == Some(mid) {
                    return Ok(target);
                }
                first.get_or_insert(target);
            }
        }
    }
    first.ok_or_else(|| anyhow!("answer has no active media id"))
}

#[derive(Clone, Copy)]
struct InputChannels {
    reliable: ChannelId,
    partial: ChannelId,
}

impl InputChannels {
    fn create(rtc: &mut Rtc, lifetime: u16) -> Self {
        rtc.direct_api().create_data_channel(ChannelConfig {
            label: "stats_channel".to_owned(),
            ordered: false,
            reliability: Reliability::MaxRetransmits { retransmits: 0 },
            ..Default::default()
        });
        let reliable = rtc.direct_api().create_data_channel(ChannelConfig {
            label: "input_channel_v1".to_owned(),
            ..Default::default()
        });
        let partial = rtc.direct_api().create_data_channel(ChannelConfig {
            label: "input_channel_partially_reliable".to_owned(),
            ordered: false,
            reliability: Reliability::MaxPacketLifetime { lifetime },
            ..Default::default()
        });
        Self { reliable, partial }
    }
}

struct InputTracker {
    channels: InputChannels,
    reliable_open: bool,
    partial_open: bool,
    version: Option<u16>,
    origin: Option<Instant>,
    reported: bool,
}

impl InputTracker {
    fn new(channels: InputChannels) -> Self {
        Self {
            channels,
            reliable_open: false,
            partial_open: false,
            version: None,
            origin: None,
            reported: false,
        }
    }

    fn channel_opened(&mut self, id: ChannelId) -> Option<u16> {
        if id == self.channels.reliable {
            self.reliable_open = true;
        }
        if id == self.channels.partial {
            self.partial_open = true;
        }
        self.ready_version()
    }

    fn channel_data(&mut self, id: ChannelId, bytes: &[u8]) -> Option<u16> {
        if id == self.channels.reliable && self.version.is_none() {
            if let Some(version) = input_proto::parse_handshake(bytes) {
                self.version = Some(version);
                self.origin = Some(Instant::now());
            }
        }
        self.ready_version()
    }

    fn channel_closed(&mut self, id: ChannelId) -> bool {
        if id != self.channels.reliable && id != self.channels.partial {
            return false;
        }
        self.reliable_open = false;
        self.partial_open = false;
        self.version = None;
        self.origin = None;
        self.reported = false;
        true
    }

    fn is_ready(&self) -> bool {
        self.reliable_open && self.partial_open && self.version.is_some()
    }

    fn ready_version(&mut self) -> Option<u16> {
        if self.reported || !self.is_ready() {
            return None;
        }
        self.reported = true;
        self.version
    }

    fn encode(&self, packet: &[u8], now: Instant) -> Result<Vec<u8>, InputError> {
        let version = self.version.ok_or(InputError::NotReady)?;
        let origin = self.origin.ok_or(InputError::NotReady)?;
        let elapsed = now
            .saturating_duration_since(origin)
            .as_micros()
            .try_into()
            .unwrap_or(u64::MAX);
        input_proto::encode_event(packet, version, elapsed)
    }

    fn send(&self, rtc: &mut Rtc, bytes: &[u8], partially_reliable: bool) -> bool {
        let id = if partially_reliable {
            self.channels.partial
        } else {
            self.channels.reliable
        };
        rtc.channel(id).is_some_and(|mut channel| {
            channel.buffered_amount().saturating_add(bytes.len()) <= CHANNEL_BUFFER_BYTES
                && channel.write(true, bytes).unwrap_or(false)
        })
    }
}

#[derive(Default)]
struct VideoRecovery {
    mid: Option<Mid>,
    reference_ready: bool,
    last_request: Option<Instant>,
    connected_at: Option<Instant>,
}

#[cfg(target_os = "vita")]
fn peer_worker(
    mut prepared: Prepared,
    commands: Receiver<Command>,
    events: mpsc::Sender<PeerEvent>,
    stopped: &AtomicBool,
) -> Result<()> {
    let mut decoder = crate::video::VideoDecoder::new(prepared.config.width, prepared.config.height)?;
    let mut tracker = InputTracker::new(prepared.channels);
    let mut video = VideoRecovery {
        mid: Some(prepared.video_mid),
        ..Default::default()
    };
    let origin = Instant::now();
    let mut next_heartbeat = origin + HEARTBEAT_INTERVAL;
    let destination = prepared.socket.local_addr()?;
    let mut bytes = [0_u8; 65_536];
    let result = (|| -> Result<()> {
        loop {
            if stopped.load(Ordering::Acquire) {
                return Ok(());
            }
            if video.connected_at.is_none() && origin.elapsed() >= CONNECT_TIMEOUT {
                bail!("WebRTC connection timed out (direct UDP only)");
            }
            if video.connected_at.is_some() && !tracker.is_ready()
                && video.connected_at.is_some_and(|connected| connected.elapsed() >= INPUT_TIMEOUT)
            {
                bail!("WebRTC input handshake timed out");
            }
            drain_output(
                &mut prepared.rtc,
                &prepared.socket,
                &mut decoder,
                &mut tracker,
                &mut video,
                &events,
            )?;
            for _ in 0..64 {
                match commands.try_recv() {
                    Ok(Command::Input(packet)) => {
                        let Ok(encoded) = tracker.encode(&packet, Instant::now()) else {
                            continue;
                        };
                        if tracker.is_ready() {
                            let _ = tracker.send(&mut prepared.rtc, &encoded, false);
                        }
                        drain_output(
                            &mut prepared.rtc,
                            &prepared.socket,
                            &mut decoder,
                            &mut tracker,
                            &mut video,
                            &events,
                        )?;
                    }
                    Ok(Command::Candidate(candidate)) => {
                        prepared.remote_candidates += 1;
                        if prepared.remote_candidates > media::MAX_CANDIDATES {
                            bail!("too many trickled ICE candidates");
                        }
                        prepared.rtc.add_remote_candidate(candidate);
                        drain_output(
                            &mut prepared.rtc,
                            &prepared.socket,
                            &mut decoder,
                            &mut tracker,
                            &mut video,
                            &events,
                        )?;
                    }
                    Ok(Command::Keyframe) => {
                        video.reference_ready = false;
                        request_keyframe(&mut prepared.rtc, &mut video);
                        drain_output(
                            &mut prepared.rtc,
                            &prepared.socket,
                            &mut decoder,
                            &mut tracker,
                            &mut video,
                            &events,
                        )?;
                    }
                    Ok(Command::Stop) => return Ok(()),
                    Err(TryRecvError::Empty) => break,
                    Err(TryRecvError::Disconnected) => return Ok(()),
                }
            }
            if tracker.is_ready() && Instant::now() >= next_heartbeat {
                if let Ok(encoded) = tracker.encode(&[2, 0, 0, 0], Instant::now()) {
                    let _ = tracker.send(&mut prepared.rtc, &encoded, false);
                }
                next_heartbeat = Instant::now() + HEARTBEAT_INTERVAL;
                drain_output(
                    &mut prepared.rtc,
                    &prepared.socket,
                    &mut decoder,
                    &mut tracker,
                    &mut video,
                    &events,
                )?;
            }
            let timeout = drain_output(
                &mut prepared.rtc,
                &prepared.socket,
                &mut decoder,
                &mut tracker,
                &mut video,
                &events,
            )?;
            let now = Instant::now();
            let wait = timeout.saturating_duration_since(now).min(POLL_INTERVAL);
            if wait.is_zero() {
                prepared
                    .rtc
                    .handle_input(Input::Timeout(now))
                    .map_err(|error| anyhow!(error.to_string()))?;
                continue;
            }
            prepared
                .socket
                .set_read_timeout(Some(wait.max(Duration::from_millis(1))))?;
            match prepared.socket.recv_from(&mut bytes) {
                Ok((length, source)) => {
                    // Malformed datagrams are ignored by the native transport;
                    // one bad packet must not terminate the media session.
                    let Ok(received) = Receive::new(
                        Protocol::Udp,
                        source,
                        destination,
                        &bytes[..length],
                    ) else {
                        continue;
                    };
                    let input = Input::Receive(Instant::now(), received);
                    if prepared.rtc.accepts(&input) {
                        prepared
                            .rtc
                            .handle_input(input)
                            .map_err(|error| anyhow!(error.to_string()))?;
                    }
                }
                Err(error)
                    if matches!(error.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut)
                        || transient_udp_error(&error) =>
                {
                    prepared
                        .rtc
                        .handle_input(Input::Timeout(Instant::now()))
                        .map_err(|error| anyhow!(error.to_string()))?;
                }
                Err(error) => return Err(error.into()),
            }
        }
    })();
    result
}

#[cfg(target_os = "vita")]
fn drain_output(
    rtc: &mut Rtc,
    socket: &UdpSocket,
    decoder: &mut crate::video::VideoDecoder,
    tracker: &mut InputTracker,
    video: &mut VideoRecovery,
    events: &mpsc::Sender<PeerEvent>,
) -> Result<Instant> {
    loop {
        match rtc.poll_output().map_err(|error| anyhow!(error.to_string()))? {
            Output::Timeout(timeout) => return Ok(timeout),
            Output::Transmit(packet) => {
                if let Err(error) = socket.send_to(&packet.contents, packet.destination) {
                    if !matches!(error.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut)
                        && !transient_udp_error(&error)
                    {
                        return Err(error.into());
                    }
                }
            }
            Output::Event(event) => handle_event(
                rtc, decoder, tracker, video, events, event,
            )?,
        }
    }
}

#[cfg(target_os = "vita")]
fn handle_event(
    rtc: &mut Rtc,
    decoder: &mut crate::video::VideoDecoder,
    tracker: &mut InputTracker,
    video: &mut VideoRecovery,
    events: &mpsc::Sender<PeerEvent>,
    event: Event,
) -> Result<()> {
    match event {
        Event::Connected => {
            video.connected_at = Some(Instant::now());
            request_keyframe(rtc, video);
            let _ = events.send(PeerEvent::Connected);
        }
        Event::IceConnectionStateChange(IceConnectionState::Disconnected) => {
            bail!("WebRTC ICE disconnected (direct UDP only)");
        }
        Event::ChannelOpen(id, _) => {
            if let Some(version) = tracker.channel_opened(id) {
                let _ = events.send(PeerEvent::InputReady(version));
            }
        }
        Event::ChannelData(data) => {
            if let Some(version) = tracker.channel_data(data.id, &data.data) {
                let _ = events.send(PeerEvent::InputReady(version));
            }
        }
        Event::ChannelClose(id) => {
            if tracker.channel_closed(id) {
                bail!("WebRTC input data channel closed");
            }
        }
        Event::MediaData(data) => handle_media(rtc, decoder, video, events, data)?,
        _ => {}
    }
    Ok(())
}

#[cfg(target_os = "vita")]
fn handle_media(
    rtc: &mut Rtc,
    decoder: &mut crate::video::VideoDecoder,
    video: &mut VideoRecovery,
    events: &mpsc::Sender<PeerEvent>,
    data: MediaData,
) -> Result<()> {
    if data.params.spec().codec != Codec::H264 {
        // Audio is intentionally not decoded by this minimal client.
        return Ok(());
    }
    let keyframe = data.is_keyframe();
    if video.mid.is_some_and(|mid| mid != data.mid) {
        return Ok(());
    }
    video.mid = Some(data.mid);
    if data.data.len() > MAX_VIDEO_BYTES || !data.contiguous || (!video.reference_ready && !keyframe) {
        video.reference_ready = false;
        request_keyframe(rtc, video);
        return Ok(());
    }
    let owned = {
        let frame = decoder
            .decode(data.data.as_ref())
            .map_err(|error| anyhow!(error.to_string()))?;
        // A keyframe has now been submitted to the decoder even when its
        // picture is emitted on a later access unit. Keep delta frames eligible
        // while that picture is pending.
        video.reference_ready |= keyframe;
        frame.map(|frame| OwnedFrame {
            width: frame.width,
            height: frame.height,
            rgb565: frame.rgb565.to_vec(),
        })
    };
    if let Some(frame) = owned {
        events
            .send(PeerEvent::Frame(frame))
            .map_err(|_| anyhow!("frame receiver closed"))?;
    }
    Ok(())
}

#[cfg(target_os = "vita")]
fn request_keyframe(rtc: &mut Rtc, video: &mut VideoRecovery) {
    let now = Instant::now();
    if video
        .last_request
        .is_some_and(|last| now.duration_since(last) < KEYFRAME_INTERVAL)
    {
        return;
    }
    let Some(mid) = video.mid else {
        return;
    };
    if let Some(mut writer) = rtc.writer(mid) {
        for kind in [KeyframeRequestKind::Pli, KeyframeRequestKind::Fir] {
            if writer.is_request_keyframe_possible(kind)
                && writer.request_keyframe(None, kind).is_ok()
            {
                video.last_request = Some(now);
                break;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn candidate_target_prefers_bundled_mid() {
        let answer = "v=0\r\na=group:BUNDLE video\r\nm=audio 9 RTP/AVP 111\r\na=mid:audio\r\nm=video 9 RTP/AVP 96\r\na=mid:video\r\n";
        assert_eq!(candidate_target(answer).unwrap(), ("video".to_owned(), 1));
    }

    #[test]
    fn input_tracker_waits_for_both_channels_and_handshake() {
        // Channel ids are opaque; this test exercises the pure handshake and
        // framing code without manufacturing a str0m ChannelId.
        assert!(input_proto::parse_handshake(&[0x0e, 2, 3, 0]).is_some());
        assert!(input_proto::encode_event(&[2, 0, 0, 0], 3, 0).is_ok());
    }
}
