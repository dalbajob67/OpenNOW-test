//! GFN/NVST input wire encoding used by the Vita client.
//!
//! The layouts here are intentionally small and deterministic. They mirror the
//! captured-packet tests in `opennow-streamer-core` rather than inventing a new
//! input format. The WebRTC input channel uses the v3 event wrapper; the NVST
//! control-channel helper is included for clients that use that transport.

use std::fmt;

pub const INPUT_HEARTBEAT: u32 = 2;
pub const INPUT_KEY_DOWN: u32 = 3;
pub const INPUT_KEY_UP: u32 = 4;
pub const INPUT_MOUSE_ABSOLUTE: u32 = 5;
pub const INPUT_MOUSE_RELATIVE: u32 = 7;
pub const INPUT_MOUSE_BUTTON_DOWN: u32 = 8;
pub const INPUT_MOUSE_BUTTON_UP: u32 = 9;
pub const INPUT_MOUSE_WHEEL: u32 = 10;
pub const INPUT_GAMEPAD: u32 = 12;
pub const INPUT_HAPTICS_ENABLED: u32 = 13;
pub const INPUT_LOCK_KEYS_SYNC: u32 = 19;

pub const COMMAND_GAMEPAD: u16 = 0x020d;
pub const COMMAND_INPUT_VERSION: u16 = 0x020e;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InputError {
    Malformed,
    Unsupported,
    NotReady,
}

impl fmt::Display for InputError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::Malformed => "malformed input packet",
            Self::Unsupported => "unsupported input packet",
            Self::NotReady => "input channel handshake is incomplete",
        })
    }
}

impl std::error::Error for InputError {}

/// The button bits used by the native capture layer. These are GFN's bits, not
/// the Vita's native button bitmask.
pub const GFN_DPAD_UP: u16 = 0x0001;
pub const GFN_DPAD_DOWN: u16 = 0x0002;
pub const GFN_DPAD_LEFT: u16 = 0x0004;
pub const GFN_DPAD_RIGHT: u16 = 0x0008;
pub const GFN_START: u16 = 0x0010;
pub const GFN_SELECT: u16 = 0x0020;
pub const GFN_LEFT_STICK: u16 = 0x0040;
pub const GFN_RIGHT_STICK: u16 = 0x0080;
pub const GFN_LEFT_SHOULDER: u16 = 0x0100;
pub const GFN_RIGHT_SHOULDER: u16 = 0x0200;
pub const GFN_A: u16 = 0x1000;
pub const GFN_B: u16 = 0x2000;
pub const GFN_X: u16 = 0x4000;
pub const GFN_Y: u16 = 0x8000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VitaButton {
    DPadUp,
    DPadDown,
    DPadLeft,
    DPadRight,
    Start,
    Select,
    LeftStick,
    RightStick,
    LeftShoulder,
    RightShoulder,
    Cross,
    Circle,
    Square,
    Triangle,
}

/// Maps the usual SDL Vita controller names to the GFN button bits.
pub const fn vita_button_mask(button: VitaButton) -> u16 {
    match button {
        VitaButton::DPadUp => GFN_DPAD_UP,
        VitaButton::DPadDown => GFN_DPAD_DOWN,
        VitaButton::DPadLeft => GFN_DPAD_LEFT,
        VitaButton::DPadRight => GFN_DPAD_RIGHT,
        VitaButton::Start => GFN_START,
        VitaButton::Select => GFN_SELECT,
        VitaButton::LeftStick => GFN_LEFT_STICK,
        VitaButton::RightStick => GFN_RIGHT_STICK,
        VitaButton::LeftShoulder => GFN_LEFT_SHOULDER,
        VitaButton::RightShoulder => GFN_RIGHT_SHOULDER,
        // SDL's A/B/X/Y names correspond to Vita Cross/Circle/Square/Triangle.
        VitaButton::Cross => GFN_A,
        VitaButton::Circle => GFN_B,
        VitaButton::Square => GFN_X,
        VitaButton::Triangle => GFN_Y,
    }
}

/// Two bits per controller slot: one for the basic slot and one for the rich
/// slot. This is the bitmap emitted by the desktop capture layer.
pub const fn controller_bitmap(slot: u8) -> u16 {
    let slot = slot & 3;
    (1_u16 << slot) | (1_u16 << (slot + 8))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GamepadState {
    pub controller_id: u8,
    pub bitmap: u16,
    pub buttons: u16,
    pub left_trigger: u8,
    pub right_trigger: u8,
    pub left_stick_x: i16,
    pub left_stick_y: i16,
    pub right_stick_x: i16,
    pub right_stick_y: i16,
}

impl Default for GamepadState {
    fn default() -> Self {
        Self {
            controller_id: 0,
            bitmap: controller_bitmap(0),
            buttons: 0,
            left_trigger: 0,
            right_trigger: 0,
            left_stick_x: 0,
            left_stick_y: 0,
            right_stick_x: 0,
            right_stick_y: 0,
        }
    }
}

impl GamepadState {
    pub fn set_button(&mut self, mask: u16, pressed: bool) {
        if pressed {
            self.buttons |= mask;
        } else {
            self.buttons &= !mask;
        }
    }

    pub fn neutral(&mut self) {
        self.buttons = 0;
        self.left_trigger = 0;
        self.right_trigger = 0;
        self.left_stick_x = 0;
        self.left_stick_y = 0;
        self.right_stick_x = 0;
        self.right_stick_y = 0;
    }
}

/// Encodes the authoritative 38-byte gamepad packet. Multi-byte fields in the
/// packet itself are little-endian, including its timestamp.
pub fn gamepad_packet(state: &GamepadState, timestamp_us: u64) -> [u8; 38] {
    let mut packet = [0_u8; 38];
    put_u32_le(&mut packet[0..4], INPUT_GAMEPAD);
    put_u16_le(&mut packet[4..6], 26);
    put_u16_le(&mut packet[6..8], u16::from(state.controller_id & 3));
    put_u16_le(&mut packet[8..10], state.bitmap);
    put_u16_le(&mut packet[10..12], 20);
    put_u16_le(&mut packet[12..14], state.buttons);
    put_u16_le(
        &mut packet[14..16],
        u16::from(state.left_trigger) | (u16::from(state.right_trigger) << 8),
    );
    put_i16_le(&mut packet[16..18], state.left_stick_x);
    put_i16_le(&mut packet[18..20], state.left_stick_y);
    put_i16_le(&mut packet[20..22], state.right_stick_x);
    put_i16_le(&mut packet[22..24], state.right_stick_y);
    // Bytes 24..26 and 28..30 remain zero; byte 26..28 is the literal 0x55.
    put_u16_le(&mut packet[26..28], 85);
    packet[30..38].copy_from_slice(&timestamp_us.to_le_bytes());
    packet
}

pub fn key_packet(virtual_key: u16, modifiers: u16, pressed: bool, timestamp_us: u64) -> [u8; 18] {
    key_packet_with_scancode(virtual_key, 0, modifiers, pressed, timestamp_us)
}

/// Keyboard packet with the optional PS/2 set-1 scancode used by physical
/// keyboard clients. The native WebRTC capture fixture uses zero; SDL clients
/// can provide the scancode so raw-input games see both forms of the key.
pub fn key_packet_with_scancode(
    virtual_key: u16,
    scancode: u16,
    modifiers: u16,
    pressed: bool,
    timestamp_us: u64,
) -> [u8; 18] {
    let mut packet = [0_u8; 18];
    put_u32_le(
        &mut packet[0..4],
        if pressed { INPUT_KEY_DOWN } else { INPUT_KEY_UP },
    );
    packet[4..6].copy_from_slice(&virtual_key.to_be_bytes());
    packet[6..8].copy_from_slice(&modifiers.to_be_bytes());
    packet[8..10].copy_from_slice(&scancode.to_be_bytes());
    packet[10..18].copy_from_slice(&timestamp_us.to_be_bytes());
    packet
}

pub fn relative_mouse_packet(
    delta_x: i16,
    delta_y: i16,
    timestamp_us: u64,
) -> [u8; 22] {
    let mut packet = [0_u8; 22];
    put_u32_le(&mut packet[0..4], INPUT_MOUSE_RELATIVE);
    packet[4..6].copy_from_slice(&delta_x.to_be_bytes());
    packet[6..8].copy_from_slice(&delta_y.to_be_bytes());
    packet[14..22].copy_from_slice(&timestamp_us.to_be_bytes());
    packet
}

pub fn mouse_button_packet(button: u8, pressed: bool, timestamp_us: u64) -> [u8; 18] {
    let mut packet = [0_u8; 18];
    put_u32_le(
        &mut packet[0..4],
        if pressed {
            INPUT_MOUSE_BUTTON_DOWN
        } else {
            INPUT_MOUSE_BUTTON_UP
        },
    );
    packet[4] = button;
    packet[10..18].copy_from_slice(&timestamp_us.to_be_bytes());
    packet
}

pub fn mouse_wheel_packet(
    delta_x: i16,
    delta_y: i16,
    timestamp_us: u64,
) -> [u8; 22] {
    let mut packet = [0_u8; 22];
    put_u32_le(&mut packet[0..4], INPUT_MOUSE_WHEEL);
    packet[4..6].copy_from_slice(&delta_x.to_be_bytes());
    packet[6..8].copy_from_slice(&delta_y.to_be_bytes());
    packet[14..22].copy_from_slice(&timestamp_us.to_be_bytes());
    packet
}

pub fn validate_packet(bytes: &[u8]) -> Result<u32, InputError> {
    if bytes.len() < 4 {
        return Err(InputError::Malformed);
    }
    let kind = u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
    let expected = match kind {
        INPUT_HEARTBEAT => 4,
        INPUT_KEY_DOWN | INPUT_KEY_UP | INPUT_MOUSE_BUTTON_DOWN | INPUT_MOUSE_BUTTON_UP => 18,
        INPUT_MOUSE_ABSOLUTE => 26,
        INPUT_MOUSE_RELATIVE | INPUT_MOUSE_WHEEL => 22,
        INPUT_GAMEPAD => 38,
        INPUT_HAPTICS_ENABLED => 6,
        INPUT_LOCK_KEYS_SYNC => 5,
        _ => return Err(InputError::Unsupported),
    };
    if bytes.len() != expected {
        return Err(InputError::Malformed);
    }
    Ok(kind)
}

/// Parses the server handshake on `input_channel_v1`. The return value is the
/// negotiated protocol version, or `None` while more data is needed.
pub fn parse_handshake(bytes: &[u8]) -> Option<u16> {
    if bytes.len() < 2 {
        return None;
    }
    let first = u16::from_le_bytes([bytes[0], bytes[1]]);
    let version = if first == COMMAND_INPUT_VERSION {
        if bytes.len() >= 4 {
            u16::from_le_bytes([bytes[2], bytes[3]])
        } else {
            2
        }
    } else if bytes[0] == 0x0e {
        first
    } else {
        return None;
    };
    (version != 0).then_some(version)
}

/// Wraps a validated packet for input protocol v3. `timestamp_us` is elapsed
/// time since the handshake, as required by the v3 event header. Heartbeats and
/// protocol versions <=2 are sent without the wrapper.
pub fn encode_event(
    packet: &[u8],
    version: u16,
    timestamp_us: u64,
) -> Result<Vec<u8>, InputError> {
    let kind = validate_packet(packet)?;
    if version <= 2 || kind == INPUT_HEARTBEAT {
        return Ok(packet.to_vec());
    }
    let mut framed = Vec::with_capacity(packet.len() + 12);
    framed.push(0x23);
    framed.extend_from_slice(&timestamp_us.to_be_bytes());
    if matches!(kind, INPUT_MOUSE_ABSOLUTE | INPUT_MOUSE_RELATIVE | INPUT_GAMEPAD) {
        framed.push(0x21);
        framed.extend_from_slice(&(packet.len() as u16).to_be_bytes());
    } else {
        framed.push(0x22);
    }
    framed.extend_from_slice(packet);
    Ok(framed)
}

/// NVST control-channel gamepad wrapper. WebRTC's `input_channel_v1` uses
/// `encode_event` instead; this helper is kept for protocol parity and tests.
pub fn gamepad_control_command(
    packet: &[u8; 38],
    timestamp_us: u64,
    sequence: u16,
) -> Result<Vec<u8>, InputError> {
    if packet.len() != 38 {
        return Err(InputError::Malformed);
    }
    let mut payload = Vec::with_capacity(54);
    payload.push(0x23);
    payload.extend_from_slice(&timestamp_us.to_be_bytes());
    payload.extend_from_slice(&[0x26, packet[6]]);
    payload.extend_from_slice(&sequence.to_be_bytes());
    payload.push(0x21);
    payload.extend_from_slice(&38_u16.to_be_bytes());
    payload.extend_from_slice(packet);
    Ok(control_command(COMMAND_GAMEPAD, &payload))
}

pub fn control_command(code: u16, payload: &[u8]) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(4 + payload.len());
    bytes.extend_from_slice(&code.to_le_bytes());
    bytes.extend_from_slice(&(payload.len() as u16).to_le_bytes());
    bytes.extend_from_slice(payload);
    bytes
}

fn put_u16_le(destination: &mut [u8], value: u16) {
    destination.copy_from_slice(&value.to_le_bytes());
}

fn put_u32_le(destination: &mut [u8], value: u32) {
    destination.copy_from_slice(&value.to_le_bytes());
}

fn put_i16_le(destination: &mut [u8], value: i16) {
    destination.copy_from_slice(&value.to_le_bytes());
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn captured_gamepad_matches_official_packet() {
        let state = GamepadState {
            controller_id: 2,
            bitmap: 0x0404,
            buttons: 0x5101,
            left_trigger: 17,
            right_trigger: 231,
            left_stick_x: -12_345,
            left_stick_y: 23_456,
            right_stick_x: -30_000,
            right_stick_y: 30_001,
        };
        let packet = gamepad_packet(&state, 0x0102_0304_0506_0708);
        assert_eq!(packet.len(), 38);
        assert_eq!(u32::from_le_bytes(packet[0..4].try_into().unwrap()), 12);
        assert_eq!(u16::from_le_bytes(packet[4..6].try_into().unwrap()), 26);
        assert_eq!(u16::from_le_bytes(packet[6..8].try_into().unwrap()), 2);
        assert_eq!(u16::from_le_bytes(packet[8..10].try_into().unwrap()), 0x0404);
        assert_eq!(u16::from_le_bytes(packet[10..12].try_into().unwrap()), 20);
        assert_eq!(u16::from_le_bytes(packet[12..14].try_into().unwrap()), 0x5101);
        assert_eq!(u16::from_le_bytes(packet[14..16].try_into().unwrap()), 0xe711);
        assert_eq!(i16::from_le_bytes(packet[16..18].try_into().unwrap()), -12_345);
        assert_eq!(i16::from_le_bytes(packet[18..20].try_into().unwrap()), 23_456);
        assert_eq!(i16::from_le_bytes(packet[20..22].try_into().unwrap()), -30_000);
        assert_eq!(i16::from_le_bytes(packet[22..24].try_into().unwrap()), 30_001);
        assert_eq!(u16::from_le_bytes(packet[26..28].try_into().unwrap()), 85);
        assert_eq!(
            u64::from_le_bytes(packet[30..38].try_into().unwrap()),
            0x0102_0304_0506_0708
        );
    }

    #[test]
    fn v3_wrapper_uses_batch_and_single_markers() {
        let state = GamepadState::default();
        let packet = gamepad_packet(&state, 1);
        let encoded = encode_event(&packet, 3, 1234).unwrap();
        assert_eq!(encoded[0], 0x23);
        assert_eq!(&encoded[1..9], &1234_u64.to_be_bytes());
        assert_eq!(encoded[9], 0x21);
        assert_eq!(&encoded[10..12], &38_u16.to_be_bytes());
        assert_eq!(&encoded[12..], &packet);

        let key = key_packet(0x41, 0, true, 1);
        let encoded = encode_event(&key, 3, 1234).unwrap();
        assert_eq!(encoded[9], 0x22);
        assert_eq!(&encoded[10..], &key);
        assert_eq!(encode_event(&key, 2, 1234).unwrap(), key);
    }

    #[test]
    fn keyboard_scancode_is_big_endian_and_compatible_with_zero_default() {
        let packet = key_packet_with_scancode(0x41, 0x1e, 1, true, 0x0102_0304_0506_0708);
        assert_eq!(packet.len(), 18);
        assert_eq!(u32::from_le_bytes(packet[0..4].try_into().unwrap()), INPUT_KEY_DOWN);
        assert_eq!(&packet[4..6], &[0, 0x41]);
        assert_eq!(&packet[6..8], &[0, 1]);
        assert_eq!(&packet[8..10], &[0, 0x1e]);
        assert_eq!(
            u64::from_be_bytes(packet[10..18].try_into().unwrap()),
            0x0102_0304_0506_0708
        );
        assert_eq!(&key_packet(0x41, 1, true, 1)[8..10], &[0, 0]);
    }

    #[test]
    fn handshake_accepts_verified_layouts() {
        assert_eq!(parse_handshake(&[0x0e, 2]), Some(2));
        assert_eq!(parse_handshake(&[0x0e, 2, 3, 0]), Some(3));
        assert_eq!(parse_handshake(&[0x0e, 3]), Some(0x030e));
        assert_eq!(parse_handshake(&[0x0d, 2]), None);
    }

    #[test]
    fn vita_buttons_use_gfn_bits() {
        assert_eq!(vita_button_mask(VitaButton::Cross), 0x1000);
        assert_eq!(vita_button_mask(VitaButton::Triangle), 0x8000);
        assert_eq!(controller_bitmap(0), 0x0101);
        assert_eq!(controller_bitmap(2), 0x0404);
    }
}
