mod font;
mod gfn;
mod input;
mod ui;

#[cfg(target_os = "vita")]
mod vita;
#[cfg(target_os = "vita")]
mod video;

use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use sdl2::controller::Button;
use sdl2::event::Event;
use sdl2::keyboard::Keycode;

use gfn::auth::LoginState;
use gfn::catalog::Game;
use gfn::peer::{OwnedFrame, PeerEvent, PeerSession};
use gfn::signaling::{IceCandidate, Incoming, SignalingClient};
use gfn::{
    DeviceChallenge, GfnClient, Session, StreamConfig,
};
use input::{InputRouter, RemoteInput};
use ui::UiRenderer;

const POLL_INTERVAL: Duration = Duration::from_millis(10);
const QUEUE_POLL_INTERVAL: Duration = Duration::from_secs(1);

#[derive(Clone, Copy, PartialEq, Eq)]
enum Screen {
    Login,
    Library,
    Queue,
    Stream,
}

struct ActiveStream {
    session: Session,
    signaling: SignalingClient,
    peer: Option<PeerSession>,
    pending_candidates: Vec<IceCandidate>,
    input_ready: bool,
    input_origin: Instant,
    frame: Option<OwnedFrame>,
    status: String,
    failed: bool,
}

impl ActiveStream {
    fn new(session: Session, signaling: SignalingClient) -> Self {
        Self {
            session,
            signaling,
            peer: None,
            pending_candidates: Vec::new(),
            input_ready: false,
            input_origin: Instant::now(),
            frame: None,
            status: "Waiting for the WebRTC offer".to_owned(),
            failed: false,
        }
    }

    fn send_packet(&mut self, packet: Vec<u8>) {
        // Do not replay input captured before the channel handshake. Besides
        // matching the native client's queue clearing, replaying it would give
        // the server stale key state and timestamps.
        if !self.input_ready {
            return;
        }
        if let Some(peer) = &self.peer {
            let _ = peer.send_input(&packet);
        }
    }

    fn flush_input(&mut self) {
        if self.input_ready {
            return;
        }
        self.input_ready = true;
        // Packet timestamps and the v3 wrapper use the input-channel clock,
        // not the earlier signaling/connection clock.
        self.input_origin = Instant::now();
    }
}

struct App {
    ui: UiRenderer,
    client: GfnClient,
    screen: Screen,
    games: Vec<Game>,
    selected: usize,
    message: String,
    challenge: Option<DeviceChallenge>,
    login_deadline: Option<Instant>,
    next_poll: Option<Instant>,
    session: Option<Session>,
    active: Option<ActiveStream>,
    confirm_exit: bool,
}

impl App {
    fn new() -> Result<Self> {
        let ui = UiRenderer::new()?;
        let mut client = GfnClient::new().context("could not initialize GFN client")?;
        client.load_providers();
        let screen = if client.is_signed_in() {
            Screen::Library
        } else {
            Screen::Login
        };
        let mut app = Self {
            ui,
            client,
            screen,
            games: Vec::new(),
            selected: 0,
            message: String::new(),
            challenge: None,
            login_deadline: None,
            next_poll: None,
            session: None,
            active: None,
            confirm_exit: false,
        };
        if app.screen == Screen::Library {
            app.load_library();
        }
        Ok(app)
    }

    fn load_library(&mut self) {
        match self.client.library() {
            Ok(games) => {
                self.games = games;
                self.selected = self.selected.min(self.games.len().saturating_sub(1));
                self.message = if self.games.is_empty() {
                    "No games in the library".to_owned()
                } else {
                    String::new()
                };
            }
            Err(error) => {
                self.games.clear();
                self.message = format!("Library error: {error:#}");
            }
        }
    }

    fn start_login(&mut self) {
        match self.client.start_device_login() {
            Ok(challenge) => {
                self.login_deadline = Some(
                    Instant::now()
                        + Duration::from_millis(
                            challenge.expires_at.saturating_sub(gfn::now_ms()),
                        ),
                );
                self.next_poll = Some(
                    Instant::now() + Duration::from_secs(challenge.interval_seconds),
                );
                self.message = String::new();
                self.challenge = Some(challenge);
            }
            Err(error) => {
                self.challenge = None;
                self.login_deadline = None;
                self.next_poll = None;
                self.message = format!("Login error: {error:#}");
            }
        }
    }

    fn create_session(&mut self) {
        let Some(game) = self.games.get(self.selected).cloned() else {
            return;
        };
        match self.client.create_session(&game, StreamConfig::default()) {
            Ok(session) => {
                self.session = Some(session);
                self.screen = Screen::Queue;
                self.next_poll = Some(Instant::now());
                self.message = "Requesting a streaming seat".to_owned();
            }
            Err(error) => {
                self.message = format!("Could not create session: {error:#}");
            }
        }
    }

    fn connect_stream(&mut self) {
        let Some(session) = self.session.take() else {
            return;
        };
        if !session.can_start_webrtc() {
            self.message = "The seat did not provide a WebRTC signaling endpoint".to_owned();
            let _ = self.client.stop_session(&session);
            self.screen = Screen::Library;
            self.next_poll = None;
            return;
        }
        let stream_config = session.stream_config();
        match SignalingClient::connect(&session, stream_config.width, stream_config.height) {
            Ok(signaling) => {
                self.active = Some(ActiveStream::new(session, signaling));
                self.screen = Screen::Stream;
                self.confirm_exit = false;
                self.next_poll = None;
                self.message = String::new();
            }
            Err(error) => {
                self.message = format!("Signaling error: {error:#}");
                let _ = self.client.stop_session(&session);
                self.screen = Screen::Library;
                self.next_poll = None;
            }
        }
    }

    fn end_stream(&mut self, message: &str) {
        if let Some(active) = self.active.take() {
            let _ = self.client.stop_session(&active.session);
        }
        self.session = None;
        self.screen = Screen::Library;
        self.confirm_exit = false;
        self.next_poll = None;
        self.message = message.to_owned();
    }

    fn end_queue(&mut self, message: &str) {
        if let Some(session) = self.session.take() {
            let _ = self.client.stop_session(&session);
        }
        self.screen = Screen::Library;
        self.next_poll = None;
        self.message = message.to_owned();
    }

    fn forward(&mut self, input: RemoteInput) {
        let Some(active) = self.active.as_mut() else {
            return;
        };
        let timestamp = active
            .input_origin
            .elapsed()
            .as_micros()
            .try_into()
            .unwrap_or(u64::MAX);
        let packet = match input {
            RemoteInput::Key(key) => gfn::input_proto::key_packet_with_scancode(
                key.virtual_key,
                key.scancode,
                key.modifiers,
                key.pressed,
                timestamp,
            )
            .to_vec(),
            RemoteInput::Gamepad(state) => {
                gfn::input_proto::gamepad_packet(&state, timestamp).to_vec()
            }
        };
        active.send_packet(packet);
    }

    fn release_inputs(&mut self, router: &mut InputRouter) {
        for input in router.release_all() {
            self.forward(input);
        }
    }

    fn stream_event(&mut self, event: &Event, router: &mut InputRouter) {
        if self.confirm_exit {
            if key_pressed(event, Keycode::ESCAPE) || button_pressed(event, Button::B) {
                self.confirm_exit = false;
                return;
            }
            if key_pressed(event, Keycode::RETURN)
                || button_pressed(event, Button::A)
            {
                self.end_stream("Session ended");
            }
            return;
        }
        if key_pressed(event, Keycode::ESCAPE) || button_pressed(event, Button::Back) {
            self.confirm_exit = true;
            self.release_inputs(router);
            return;
        }
        for input in router.handle_event(event) {
            self.forward(input);
        }
    }

    fn menu_event(&mut self, event: &Event) -> bool {
        if self.screen == Screen::Queue
            && (key_pressed(event, Keycode::ESCAPE) || button_pressed(event, Button::Back))
        {
            self.end_queue("Session cancelled");
            return false;
        }
        if key_pressed(event, Keycode::ESCAPE) {
            return true;
        }
        if self.screen == Screen::Library {
            if key_pressed(event, Keycode::R) {
                self.load_library();
                return false;
            }
            if key_pressed(event, Keycode::L) {
                self.client.clear_session();
                self.screen = Screen::Login;
                self.message = "Signed out".to_owned();
                return false;
            }
        }
        let previous = key_pressed(event, Keycode::UP)
            || button_pressed(event, Button::DPadUp);
        let next = key_pressed(event, Keycode::DOWN)
            || button_pressed(event, Button::DPadDown);
        if self.screen == Screen::Library && !self.games.is_empty() {
            if previous {
                self.selected = self.selected.checked_sub(1).unwrap_or(self.games.len() - 1);
            } else if next {
                self.selected = (self.selected + 1) % self.games.len();
            }
        }
        if (self.screen == Screen::Login && key_pressed(event, Keycode::RETURN))
            || (self.screen == Screen::Library
                && (key_pressed(event, Keycode::RETURN) || button_pressed(event, Button::A)))
        {
            match self.screen {
                Screen::Login => self.start_login(),
                Screen::Library => self.create_session(),
                _ => {}
            }
        }
        false
    }

    fn tick(&mut self) {
        let now = Instant::now();
        match self.screen {
            Screen::Login => self.tick_login(now),
            Screen::Queue => self.tick_queue(now),
            Screen::Stream => self.tick_stream(),
            Screen::Library => {}
        }
    }

    fn tick_login(&mut self, now: Instant) {
        let Some(mut challenge) = self.challenge.clone() else {
            return;
        };
        if self.login_deadline.is_some_and(|deadline| now >= deadline) {
            self.challenge = None;
            self.login_deadline = None;
            self.next_poll = None;
            self.message = "Login code expired; press Enter to try again".to_owned();
            return;
        }
        if self.next_poll.is_some_and(|next| now < next) {
            return;
        }
        let result = self.client.poll_device_login(&mut challenge);
        self.challenge = Some(challenge);
        match result {
            Ok(LoginState::Pending { retry_after_ms }) => {
                self.next_poll = Some(now + Duration::from_millis(retry_after_ms));
            }
            Ok(LoginState::Authorized) => {
                self.challenge = None;
                self.login_deadline = None;
                self.next_poll = None;
                self.screen = Screen::Library;
                self.load_library();
            }
            Ok(LoginState::Expired) => {
                self.challenge = None;
                self.login_deadline = None;
                self.next_poll = None;
                self.message = "Login code expired; press Enter to try again".to_owned();
            }
            Ok(LoginState::Denied) => {
                self.challenge = None;
                self.login_deadline = None;
                self.next_poll = None;
                self.message = "Login was denied".to_owned();
            }
            Ok(LoginState::Failed(error)) => {
                self.challenge = None;
                self.login_deadline = None;
                self.next_poll = None;
                self.message = format!("Login error: {error}");
            }
            Err(error) => {
                self.next_poll = Some(now + Duration::from_secs(5));
                self.message = format!("Login request failed: {error:#}; retrying");
            }
        }
    }

    fn tick_queue(&mut self, now: Instant) {
        if !self.next_poll.is_some_and(|next| now >= next) {
            return;
        }
        let Some(current) = self.session.clone() else {
            self.screen = Screen::Library;
            return;
        };
        match self.client.poll_session(&current) {
            Ok(next) => {
                if next.is_finished() {
                    self.end_queue("The streaming seat ended");
                    return;
                }
                self.session = Some(next.clone());
                self.next_poll = Some(now + QUEUE_POLL_INTERVAL);
                if next.is_ready() {
                    self.connect_stream();
                } else {
                    self.message = format!(
                        "Waiting for seat: {} (queue position {})",
                        next.phase, next.queue_position
                    );
                }
            }
            Err(error) => {
                self.next_poll = Some(now + Duration::from_secs(2));
                self.message = format!("Session poll failed: {error:#}; retrying");
            }
        }
    }

    fn tick_stream(&mut self) {
        let signaling_events = {
            let Some(active) = self.active.as_ref() else {
                return;
            };
            let mut events = Vec::new();
            for _ in 0..32 {
                let Some(event) = active.signaling.poll() else {
                    break;
                };
                events.push(event);
            }
            events
        };
        for event in signaling_events {
            if let Some(active) = self.active.as_mut() {
                handle_signaling_event(active, event);
            }
        }
        let peer_events = {
            let Some(active) = self.active.as_ref() else {
                return;
            };
            let mut events = Vec::new();
            if let Some(peer) = &active.peer {
                for _ in 0..64 {
                    let Some(event) = peer.poll() else {
                        break;
                    };
                    events.push(event);
                }
            }
            events
        };
        for event in peer_events {
            if let Some(active) = self.active.as_mut() {
                handle_peer_event(active, event);
            }
        }
        if let Some(active) = self.active.as_ref() {
            if active.signaling.is_finished() && !active.failed {
                if let Some(active) = self.active.as_mut() {
                    active.failed = true;
                    active.status = "Signaling connection closed".to_owned();
                }
            }
        }
    }

    fn draw(&mut self) -> Result<()> {
        match self.screen {
            Screen::Stream => self.draw_stream(),
            _ => self.draw_menu(),
        }
    }

    fn draw_menu(&mut self) -> Result<()> {
        self.ui.begin_frame([12, 18, 28, 255]);
        self.ui.draw_rect(0, 0, 960, 74, [24, 38, 58, 255]);
        self.ui.draw_text(28, 24, "OPENNOW VITA", 3, [240, 244, 250, 255]);
        let mut y = 104;
        match self.screen {
            Screen::Login => {
                self.ui.draw_text(28, y, "NVIDIA DEVICE LOGIN", 2, [255, 255, 255, 255]);
                y += 48;
                if let Some(challenge) = &self.challenge {
                    self.ui.draw_text(28, y, "ENTER THIS CODE ON YOUR PHONE OR PC", 1, [180, 210, 255, 255]);
                    y += 30;
                    self.ui.draw_text(28, y, &challenge.user_code, 4, [255, 220, 120, 255]);
                    y += 58;
                    y = self.ui.draw_wrapped_text(
                        28,
                        y,
                        &challenge.verification_uri_complete,
                        880,
                        1,
                        [180, 210, 255, 255],
                    );
                    y += 18;
                    self.ui.draw_text(28, y, "WAITING FOR APPROVAL", 1, [240, 244, 250, 255]);
                } else {
                    y = self.ui.draw_wrapped_text(
                        28,
                        y,
                        "Press Enter to sign in with NVIDIA. The code is shown on this screen.",
                        880,
                        2,
                        [240, 244, 250, 255],
                    );
                }
            }
            Screen::Library => {
                self.ui.draw_text(28, y, "YOUR LIBRARY", 2, [255, 255, 255, 255]);
                y += 44;
                if self.games.is_empty() {
                    self.ui.draw_text(28, y, "NO GAMES LOADED", 2, [180, 210, 255, 255]);
                    y += 40;
                } else {
                    let first = self.selected.saturating_sub(5);
                    for (row, game) in self.games.iter().skip(first).take(8).enumerate() {
                        let index = first + row;
                        let color = if index == self.selected {
                            [255, 220, 120, 255]
                        } else {
                            [240, 244, 250, 255]
                        };
                        self.ui.draw_text(28, y, &game.title, 2, color);
                        y += 38;
                    }
                }
                y += 12;
                self.ui.draw_text(28, y, "UP/DOWN SELECT   ENTER PLAY   R RELOAD   L SIGN OUT", 1, [180, 210, 255, 255]);
            }
            Screen::Queue => {
                self.ui.draw_text(28, y, " STREAMING SEAT", 2, [255, 255, 255, 255]);
                y += 52;
                y = self.ui.draw_wrapped_text(28, y, &self.message, 880, 2, [240, 244, 250, 255]);
                y += 20;
                self.ui.draw_text(28, y, "ESC CANCEL", 1, [180, 210, 255, 255]);
            }
            Screen::Stream => unreachable!(),
        }
        if !self.message.is_empty() && self.screen != Screen::Queue {
            y = self.ui.draw_wrapped_text(28, 500, &self.message, 900, 1, [255, 180, 160, 255]);
            let _ = y;
        }
        self.ui.present(None)
    }

    fn draw_stream(&mut self) -> Result<()> {
        let (frame, status, failed, confirm) = {
            let Some(active) = self.active.as_ref() else {
                self.ui.begin_frame([12, 18, 28, 255]);
                self.ui.draw_text(28, 28, "NO ACTIVE STREAM", 2, [255, 255, 255, 255]);
                return self.ui.present(None);
            };
            (
                active.frame.as_ref().map(|frame| {
                    (frame.rgb565.as_slice(), frame.width, frame.height)
                }),
                active.status.clone(),
                active.failed,
                self.confirm_exit,
            )
        };
        self.ui.begin_frame([0, 0, 0, 0]);
        self.ui.draw_rect(0, 0, 960, 42, [0, 0, 0, 150]);
        self.ui.draw_text(16, 12, &status, 1, [255, 255, 255, 255]);
        self.ui.draw_rect(0, 510, 960, 34, [0, 0, 0, 150]);
        self.ui.draw_text(16, 520, "ESC/BACK: EXIT   INPUT: KEYBOARD + GAMEPAD", 1, [220, 230, 240, 255]);
        if confirm {
            self.ui.draw_rect(180, 190, 600, 150, [12, 18, 28, 245]);
            self.ui.draw_text(220, 220, "END STREAM?", 3, [255, 220, 120, 255]);
            self.ui.draw_text(220, 275, "ENTER/A CONFIRM   ESC/B CANCEL", 1, [255, 255, 255, 255]);
        }
        if failed {
            self.ui.draw_rect(0, 450, 960, 60, [80, 20, 20, 220]);
            self.ui.draw_text(16, 466, "STREAM ERROR - PRESS ESC/BACK TO RETURN", 1, [255, 220, 220, 255]);
        }
        self.ui.present(frame)
    }

    fn shutdown(&mut self) {
        if let Some(active) = self.active.take() {
            let _ = self.client.stop_session(&active.session);
        } else if let Some(session) = self.session.take() {
            let _ = self.client.stop_session(&session);
        }
    }
}

impl Drop for App {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn key_pressed(event: &Event, wanted: Keycode) -> bool {
    match event {
        Event::KeyDown {
            keycode: Some(keycode),
            repeat: false,
            ..
        } => *keycode == wanted,
        _ => false,
    }
}

fn button_pressed(event: &Event, wanted: Button) -> bool {
    match event {
        Event::ControllerButtonDown { button, .. } => *button == wanted,
        _ => false,
    }
}

fn handle_signaling_event(active: &mut ActiveStream, event: std::result::Result<Incoming, String>) {
    match event {
        Err(error) => {
            active.failed = true;
            active.status = format!("Signaling error: {error}");
        }
        Ok(Incoming::Closed(reason)) => {
            active.failed = true;
            active.status = format!("Signaling closed: {reason}");
        }
        Ok(Incoming::Candidate(candidate)) => {
            if let Some(peer) = &active.peer {
                let _ = peer.add_remote_candidate(candidate);
            } else if active.pending_candidates.len() < 64 {
                active.pending_candidates.push(candidate);
            }
        }
        Ok(Incoming::Offer(offer)) => {
            if active.peer.is_some() {
                return;
            }
            match PeerSession::start(&offer, &active.session, active.session.stream_config()) {
                Ok(peer) => {
                    let answer = serde_json::json!({
                        "type": "answer",
                        "sdp": peer.answer_sdp.clone(),
                        "nvstSdp": peer.nvst_sdp.clone(),
                    });
                    if let Err(error) = active.signaling.send_peer(answer) {
                        active.failed = true;
                        active.status = format!("Could not send answer: {error}");
                        return;
                    }
                    if let Ok(candidate) = serde_json::to_value(&peer.local_candidate) {
                        let _ = active.signaling.send_peer(candidate);
                    }
                    for candidate in std::mem::take(&mut active.pending_candidates) {
                        let _ = peer.add_remote_candidate(candidate);
                    }
                    active.peer = Some(peer);
                    active.status = "Negotiating WebRTC and input channels".to_owned();
                }
                Err(error) => {
                    active.failed = true;
                    active.status = format!("WebRTC unavailable: {error:#}");
                }
            }
        }
    }
}

fn handle_peer_event(active: &mut ActiveStream, event: PeerEvent) {
    match event {
        PeerEvent::Connected => active.status = "Connected; waiting for input and video".to_owned(),
        PeerEvent::Frame(frame) => active.frame = Some(frame),
        PeerEvent::InputReady(_) => {
            active.status = "Input ready; receiving H.264 video".to_owned();
            active.flush_input();
        }
        PeerEvent::Error(error) => {
            active.failed = true;
            active.status = format!("WebRTC error: {error}");
        }
        PeerEvent::Closed => {
            active.failed = true;
            active.status = "WebRTC connection closed".to_owned();
        }
    }
}

fn run() -> Result<()> {
    let mut app = App::new()?;
    let mut events = app.ui.event_pump()?;
    let mut router = InputRouter::new(app.ui.sdl())?;
    let mut running = true;
    while running {
        app.tick();
        for event in events.poll_iter() {
            if matches!(event, Event::Quit { .. }) {
                running = false;
                break;
            }
            if app.screen == Screen::Stream {
                app.stream_event(&event, &mut router);
            } else if app.menu_event(&event) {
                running = false;
            }
        }
        app.draw()?;
        std::thread::sleep(POLL_INTERVAL);
    }
    app.shutdown();
    Ok(())
}

fn main() {
    if let Err(error) = run() {
        eprintln!("OpenNOW Vita: {error:#}");
        std::process::exit(1);
    }
}
