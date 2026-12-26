//! SDL event to GFN input adaptation.
//!
//! Menu navigation stays in `main`; this module only translates events that
//! belong to the remote game. Controller objects are kept open so SDL continues
//! delivering their events for the lifetime of the stream.

use std::collections::HashMap;

use anyhow::{anyhow, Result};
use sdl2::controller::{Axis, Button, GameController};
use sdl2::event::{Event, WindowEvent};
use sdl2::keyboard::{Keycode, Mod, Scancode};
use sdl2::Sdl;

use crate::gfn::input_proto::{
    GamepadState, GFN_A, GFN_B, GFN_DPAD_DOWN, GFN_DPAD_LEFT,
    GFN_DPAD_RIGHT, GFN_DPAD_UP, GFN_LEFT_SHOULDER, GFN_LEFT_STICK, GFN_RIGHT_SHOULDER,
    GFN_RIGHT_STICK, GFN_SELECT, GFN_START, GFN_X, GFN_Y,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KeyEvent {
    pub virtual_key: u16,
    pub scancode: u16,
    pub modifiers: u16,
    pub pressed: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RemoteInput {
    Key(KeyEvent),
    Gamepad(GamepadState),
}

pub struct InputRouter {
    controller_subsystem: sdl2::GameControllerSubsystem,
    controllers: HashMap<u32, GameController>,
    held_keys: HeldKeys,
    gamepad: GamepadState,
}

impl InputRouter {
    pub fn new(sdl: &Sdl) -> Result<Self> {
        #[cfg(target_os = "vita")]
        register_vita_controller_mapping(sdl)?;
        let subsystem = sdl
            .game_controller()
            .map_err(|error| anyhow!("could not initialize SDL game controller support: {error}"))?;
        let count = subsystem.num_joysticks().unwrap_or(0);
        let mut router = Self {
            controller_subsystem: subsystem,
            controllers: HashMap::new(),
            held_keys: HeldKeys::default(),
            gamepad: GamepadState::default(),
        };
        for index in 0..count {
            if router.controller_subsystem.is_game_controller(index) {
                router.open_controller(index);
            }
        }
        Ok(router)
    }

    fn open_controller(&mut self, index: u32) {
        if let Ok(controller) = self.controller_subsystem.open(index) {
            self.controllers.insert(controller.instance_id(), controller);
        }
    }

    /// Translates one SDL event. Device management events return no remote
    /// packet; focus loss returns releases for every held input.
    pub fn handle_event(&mut self, event: &Event) -> Vec<RemoteInput> {
        match event {
            Event::KeyDown {
                keycode,
                scancode,
                keymod,
                repeat,
                ..
            } => {
                if *repeat {
                    return Vec::new();
                }
                self.key_event(*keycode, *scancode, *keymod, true)
                    .into_iter()
                    .collect()
            }
            Event::KeyUp {
                keycode,
                scancode,
                keymod,
                ..
            } => self
                .key_event(*keycode, *scancode, *keymod, false)
                .into_iter()
                .collect(),
            Event::ControllerButtonDown { button, .. } => {
                self.set_button(*button, true);
                vec![RemoteInput::Gamepad(self.gamepad)]
            }
            Event::ControllerButtonUp { button, .. } => {
                self.set_button(*button, false);
                vec![RemoteInput::Gamepad(self.gamepad)]
            }
            Event::ControllerAxisMotion { axis, value, .. } => {
                self.set_axis(*axis, *value);
                vec![RemoteInput::Gamepad(self.gamepad)]
            }
            Event::ControllerDeviceAdded { which, .. } => {
                self.open_controller(*which);
                Vec::new()
            }
            Event::ControllerDeviceRemoved { which, .. } => {
                self.controllers.remove(which);
                self.gamepad.neutral();
                vec![RemoteInput::Gamepad(self.gamepad)]
            }
            Event::Window {
                win_event: WindowEvent::FocusLost,
                ..
            } => self.release_all(),
            _ => Vec::new(),
        }
    }

    pub fn release_all(&mut self) -> Vec<RemoteInput> {
        let mut events: Vec<_> = self
            .held_keys
            .drain()
            .into_iter()
            .map(|(virtual_key, scancode)| {
                RemoteInput::Key(KeyEvent {
                    virtual_key,
                    scancode,
                    modifiers: 0,
                    pressed: false,
                })
            })
            .collect();
        self.gamepad.neutral();
        events.push(RemoteInput::Gamepad(self.gamepad));
        events
    }

    pub fn gamepad(&self) -> GamepadState {
        self.gamepad
    }

    fn key_event(
        &mut self,
        keycode: Option<Keycode>,
        scancode: Option<Scancode>,
        keymod: Mod,
        pressed: bool,
    ) -> Option<RemoteInput> {
        let mut stroke = key_stroke(keycode, scancode, keymod)?;
        if pressed {
            if !self.held_keys.press(stroke) {
                return None;
            }
        } else {
            let Some((virtual_key, scancode)) = self.held_keys.release(&stroke) else {
                return None;
            };
            stroke.virtual_key = virtual_key;
            stroke.scancode = scancode;
        }
        Some(RemoteInput::Key(KeyEvent {
            virtual_key: stroke.virtual_key,
            scancode: stroke.scancode,
            modifiers: stroke.modifiers,
            pressed,
        }))
    }

    fn set_button(&mut self, button: Button, pressed: bool) {
        let mask = match button {
            Button::A => GFN_A,
            Button::B => GFN_B,
            Button::X => GFN_X,
            Button::Y => GFN_Y,
            Button::Back => GFN_SELECT,
            Button::Start => GFN_START,
            Button::LeftStick => GFN_LEFT_STICK,
            Button::RightStick => GFN_RIGHT_STICK,
            Button::LeftShoulder => GFN_LEFT_SHOULDER,
            Button::RightShoulder => GFN_RIGHT_SHOULDER,
            Button::DPadUp => GFN_DPAD_UP,
            Button::DPadDown => GFN_DPAD_DOWN,
            Button::DPadLeft => GFN_DPAD_LEFT,
            Button::DPadRight => GFN_DPAD_RIGHT,
            _ => return,
        };
        self.gamepad.set_button(mask, pressed);
    }

    fn set_axis(&mut self, axis: Axis, value: i16) {
        match axis {
            Axis::LeftX => self.gamepad.left_stick_x = value,
            Axis::LeftY => self.gamepad.left_stick_y = value.saturating_neg(),
            Axis::RightX => self.gamepad.right_stick_x = value,
            Axis::RightY => self.gamepad.right_stick_y = value.saturating_neg(),
            Axis::TriggerLeft => self.gamepad.left_trigger = trigger_byte(value),
            Axis::TriggerRight => self.gamepad.right_trigger = trigger_byte(value),
        }
    }
}

/// SDL's Vita joystick driver exposes raw buttons and axes but does not ship a
/// GameControllerDB entry for the front panel. Register the mapping before
/// asking SDL to open controllers so the built-in pad is usable on a Vita.
#[cfg(target_os = "vita")]
fn register_vita_controller_mapping(sdl: &Sdl) -> Result<()> {
    let joystick = sdl
        .joystick()
        .map_err(|error| anyhow!("could not initialize SDL joystick support: {error}"))?;
    if joystick.num_joysticks().unwrap_or(0) == 0 {
        return Ok(());
    }
    let guid = joystick
        .device_guid(0)
        .map_err(|error| anyhow!("could not read the Vita controller GUID: {error}"))?;
    let mapping = format!(
        "{guid},PSVita Controller,\
         a:b2,b:b1,x:b3,y:b0,\
         back:b10,start:b11,\
         leftshoulder:b4,rightshoulder:b5,\
         leftstick:b14,rightstick:b15,\
         dpup:b8,dpdown:b6,dpleft:b7,dpright:b9,\
         leftx:a0,lefty:a1,rightx:a2,righty:a3,\
         lefttrigger:b12,righttrigger:b13,platform:PS Vita,"
    );
    sdl.game_controller()
        .map_err(|error| anyhow!("could not initialize SDL game controller support: {error}"))?
        .add_mapping(&mapping)
        .map_err(|error| anyhow!("could not register the Vita controller mapping: {error}"))?;
    Ok(())
}

fn trigger_byte(value: i16) -> u8 {
    ((value.max(0) as u32 * 255 + 16_383) / 32_767).min(255) as u8
}

#[derive(Debug, Clone, Copy)]
struct KeyStroke {
    virtual_key: u16,
    scancode: u16,
    modifiers: u16,
    identity: u64,
}

#[derive(Default)]
struct HeldKeys {
    entries: HashMap<u64, (u16, u16)>,
}

impl HeldKeys {
    fn press(&mut self, stroke: KeyStroke) -> bool {
        if self.entries.contains_key(&stroke.identity) {
            return false;
        }
        self.entries
            .insert(stroke.identity, (stroke.virtual_key, stroke.scancode));
        true
    }

    fn release(&mut self, stroke: &KeyStroke) -> Option<(u16, u16)> {
        if let Some(held) = self.entries.remove(&stroke.identity) {
            return Some(held);
        }
        // A synthetic key-up can lose the scancode even though the key-down
        // had one. Only use a fallback when it identifies exactly one key;
        // never release an arbitrary key with the same VK.
        let by_scancode = self
            .entries
            .iter()
            .filter(|(_, (virtual_key, scancode))| {
                *virtual_key == stroke.virtual_key && *scancode == stroke.scancode
            })
            .map(|(identity, _)| *identity)
            .collect::<Vec<_>>();
        if by_scancode.len() == 1 {
            return self.entries.remove(&by_scancode[0]);
        }
        let by_virtual_key = self
            .entries
            .iter()
            .filter(|(_, (virtual_key, _))| *virtual_key == stroke.virtual_key)
            .map(|(identity, _)| *identity)
            .collect::<Vec<_>>();
        if by_virtual_key.len() == 1 {
            return self.entries.remove(&by_virtual_key[0]);
        }
        None
    }

    fn drain(&mut self) -> Vec<(u16, u16)> {
        self.entries.drain().map(|(_, held)| held).collect()
    }
}

fn key_stroke(
    keycode: Option<Keycode>,
    scancode: Option<Scancode>,
    keymod: Mod,
) -> Option<KeyStroke> {
    // SDL's scancode is the physical key position. Prefer it over the
    // layout-dependent keycode so shifted digits and punctuation retain the
    // same Windows virtual key and PS/2 set-1 scancode on press and release.
    let identity = scancode
        .map(|value| (1_u64 << 32) | (value as i32 as u64))
        .or_else(|| keycode.map(|value| value.into_i32() as u32 as u64))
        .unwrap_or(0);
    let (virtual_key, scancode) = scancode
        .and_then(physical_key)
        .or_else(|| keycode.and_then(keycode_key))?;
    let modifiers = wire_modifiers(keymod, virtual_key);
    Some(KeyStroke {
        virtual_key,
        scancode,
        modifiers,
        identity,
    })
}

/// Converts SDL's physical scancode to the Windows virtual-key/PS/2 pair used
/// by NVST. The numeric values are SDL2's public scancode ABI, not a Vita
/// keyboard mapping.
fn physical_key(scancode: Scancode) -> Option<(u16, u16)> {
    const LETTERS: [u16; 26] = [
        0x1e, 0x30, 0x2e, 0x20, 0x12, 0x21, 0x22, 0x23, 0x17, 0x24, 0x25, 0x26, 0x32,
        0x31, 0x18, 0x19, 0x10, 0x13, 0x1f, 0x14, 0x16, 0x2f, 0x11, 0x2d, 0x15, 0x2c,
    ];
    const FUNCTION: [u16; 12] = [
        0x3b, 0x3c, 0x3d, 0x3e, 0x3f, 0x40, 0x41, 0x42, 0x43, 0x44, 0x57, 0x58,
    ];
    const KEYPAD: [u16; 9] = [0x4f, 0x50, 0x51, 0x4b, 0x4c, 0x4d, 0x47, 0x48, 0x49];
    let code = scancode as i32;
    let pair = match code {
        4..=29 => (
            b'A' as u16 + (code - 4) as u16,
            LETTERS[(code - 4) as usize],
        ),
        30..=39 => {
            let digit = if code == 39 { 0 } else { code - 29 };
            (b'0' as u16 + digit as u16, (code - 28) as u16)
        }
        40 => (0x0d, 0x1c),
        41 => (0x1b, 0x01),
        42 => (0x08, 0x0e),
        43 => (0x09, 0x0f),
        44 => (0x20, 0x39),
        45 => (0xbd, 0x0c),
        46 => (0xbb, 0x0d),
        47 => (0xdb, 0x1a),
        48 => (0xdd, 0x1b),
        49 => (0xdc, 0x2b),
        51 => (0xba, 0x27),
        52 => (0xde, 0x28),
        53 => (0xc0, 0x29),
        54 => (0xbc, 0x33),
        55 => (0xbe, 0x34),
        56 => (0xbf, 0x35),
        57 => (0x14, 0x3a),
        58..=69 => (0x70 + (code - 58) as u16, FUNCTION[(code - 58) as usize]),
        70 => (0x2c, 0x37),
        71 => (0x91, 0x46),
        72 => (0x13, 0x45),
        73 => (0x2d, 0x52),
        74 => (0x24, 0x47),
        75 => (0x21, 0x49),
        76 => (0x2e, 0x53),
        77 => (0x23, 0x4f),
        78 => (0x22, 0x51),
        79 => (0x27, 0x4d),
        80 => (0x25, 0x4b),
        81 => (0x28, 0x50),
        82 => (0x26, 0x48),
        83 => (0x90, 0x45),
        84 => (0x6f, 0x35),
        85 => (0x6a, 0x37),
        86 => (0x6d, 0x4a),
        87 => (0x6b, 0x4e),
        88 => (0x0d, 0x1c),
        89..=97 => (0x61 + (code - 89) as u16, KEYPAD[(code - 89) as usize]),
        98 => (0x60, 0x52),
        99 => (0x6e, 0x53),
        100 => (0xe2, 0x56),
        101 => (0x5d, 0x5d),
        224 => (0xa2, 0x1d),
        225 => (0xa0, 0x2a),
        226 => (0xa4, 0x38),
        227 => (0x5b, 0x5b),
        228 => (0xa3, 0x1d),
        229 => (0xa1, 0x36),
        230 => (0xa5, 0x38),
        231 => (0x5c, 0x5c),
        _ => return None,
    };
    Some(pair)
}

/// Fallback for synthetic SDL events which have a keycode but no scancode.
fn keycode_key(keycode: Keycode) -> Option<(u16, u16)> {
    let code = keycode.into_i32();
    if (Keycode::A.into_i32()..=Keycode::Z.into_i32()).contains(&code) {
        const SCANCODES: [u16; 26] = [
            0x1e, 0x30, 0x2e, 0x20, 0x12, 0x21, 0x22, 0x23, 0x17, 0x24, 0x25, 0x26, 0x32,
            0x31, 0x18, 0x19, 0x10, 0x13, 0x1f, 0x14, 0x16, 0x2f, 0x11, 0x2d, 0x15, 0x2c,
        ];
        let index = (code - Keycode::A.into_i32()) as usize;
        return Some((b'A' as u16 + index as u16, SCANCODES[index]));
    }
    if (Keycode::NUM_1.into_i32()..=Keycode::NUM_9.into_i32()).contains(&code) {
        let digit = (code - Keycode::NUM_1.into_i32() + 1) as u16;
        return Some((b'0' as u16 + digit, digit + 1));
    }
    if code == Keycode::NUM_0.into_i32() {
        return Some((b'0' as u16, 0x0b));
    }
    Some(match keycode {
        Keycode::ESCAPE => (0x1b, 0x01),
        Keycode::RETURN => (0x0d, 0x1c),
        Keycode::BACKSPACE => (0x08, 0x0e),
        Keycode::TAB => (0x09, 0x0f),
        Keycode::SPACE => (0x20, 0x39),
        Keycode::LEFT => (0x25, 0x4b),
        Keycode::RIGHT => (0x27, 0x4d),
        Keycode::UP => (0x26, 0x48),
        Keycode::DOWN => (0x28, 0x50),
        Keycode::HOME => (0x24, 0x47),
        Keycode::END => (0x23, 0x4f),
        Keycode::PAGEUP => (0x21, 0x49),
        Keycode::PAGEDOWN => (0x22, 0x51),
        Keycode::INSERT => (0x2d, 0x52),
        Keycode::DELETE => (0x2e, 0x53),
        Keycode::CAPSLOCK => (0x14, 0x3a),
        Keycode::LSHIFT => (0xa0, 0x2a),
        Keycode::RSHIFT => (0xa1, 0x36),
        Keycode::LCTRL => (0xa2, 0x1d),
        Keycode::RCTRL => (0xa3, 0x1d),
        Keycode::LALT => (0xa4, 0x38),
        Keycode::RALT => (0xa5, 0x38),
        Keycode::LGUI => (0x5b, 0x5b),
        Keycode::RGUI => (0x5c, 0x5c),
        Keycode::APPLICATION => (0x5d, 0x5d),
        Keycode::F1 => (0x70, 0x3b),
        Keycode::F2 => (0x71, 0x3c),
        Keycode::F3 => (0x72, 0x3d),
        Keycode::F4 => (0x73, 0x3e),
        Keycode::F5 => (0x74, 0x3f),
        Keycode::F6 => (0x75, 0x40),
        Keycode::F7 => (0x76, 0x41),
        Keycode::F8 => (0x77, 0x42),
        Keycode::F9 => (0x78, 0x43),
        Keycode::F10 => (0x79, 0x44),
        Keycode::F11 => (0x7a, 0x57),
        Keycode::F12 => (0x7b, 0x58),
        Keycode::MINUS => (0xbd, 0x0c),
        Keycode::EQUALS => (0xbb, 0x0d),
        Keycode::LEFTBRACKET => (0xdb, 0x1a),
        Keycode::RIGHTBRACKET => (0xdd, 0x1b),
        Keycode::BACKSLASH => (0xdc, 0x2b),
        Keycode::SEMICOLON => (0xba, 0x27),
        Keycode::QUOTE => (0xde, 0x28),
        Keycode::BACKQUOTE => (0xc0, 0x29),
        Keycode::COMMA => (0xbc, 0x33),
        Keycode::PERIOD => (0xbe, 0x34),
        Keycode::SLASH => (0xbf, 0x35),
        Keycode::EXCLAIM => (b'1' as u16, 0x02),
        Keycode::AT => (b'2' as u16, 0x03),
        Keycode::HASH => (b'3' as u16, 0x04),
        Keycode::DOLLAR => (b'4' as u16, 0x05),
        Keycode::PERCENT => (b'5' as u16, 0x06),
        Keycode::AMPERSAND => (b'7' as u16, 0x08),
        Keycode::ASTERISK => (b'8' as u16, 0x09),
        Keycode::LEFTPAREN => (b'9' as u16, 0x0a),
        Keycode::RIGHTPAREN => (b'0' as u16, 0x0b),
        Keycode::UNDERSCORE => (0xbd, 0x0c),
        Keycode::PLUS => (0xbb, 0x0d),
        Keycode::CARET => (b'6' as u16, 0x07),
        Keycode::COLON => (0xba, 0x27),
        Keycode::QUOTEDBL => (0xde, 0x28),
        Keycode::LESS => (0xbc, 0x33),
        Keycode::GREATER => (0xbe, 0x34),
        Keycode::QUESTION => (0xbf, 0x35),
        Keycode::KP_0 => (0x60, 0x52),
        Keycode::KP_1 => (0x61, 0x4f),
        Keycode::KP_2 => (0x62, 0x50),
        Keycode::KP_3 => (0x63, 0x51),
        Keycode::KP_4 => (0x64, 0x4b),
        Keycode::KP_5 => (0x65, 0x4c),
        Keycode::KP_6 => (0x66, 0x4d),
        Keycode::KP_7 => (0x67, 0x47),
        Keycode::KP_8 => (0x68, 0x48),
        Keycode::KP_9 => (0x69, 0x49),
        Keycode::KP_PERIOD => (0x6e, 0x53),
        Keycode::KP_DIVIDE => (0x6f, 0x35),
        Keycode::KP_MULTIPLY => (0x6a, 0x37),
        Keycode::KP_MINUS => (0x6d, 0x4a),
        Keycode::KP_PLUS => (0x6b, 0x4e),
        Keycode::KP_ENTER => (0x0d, 0x1c),
        _ => return None,
    })
}

/// NVST modifier bits are Shift=1, Ctrl=2, Alt=4, GUI=8 and AltGr=6.
/// Modifier-key events do not include their own modifier in the wire mask.
fn wire_modifiers(keymod: Mod, virtual_key: u16) -> u16 {
    let mut flags = 0;
    if !matches!(virtual_key, 0xa0 | 0xa1)
        && keymod.intersects(Mod::LSHIFTMOD | Mod::RSHIFTMOD)
    {
        flags |= 0x01;
    }
    if !matches!(virtual_key, 0xa2 | 0xa3)
        && keymod.intersects(Mod::LCTRLMOD | Mod::RCTRLMOD)
    {
        flags |= 0x02;
    }
    if !matches!(virtual_key, 0xa4 | 0xa5)
        && keymod.intersects(Mod::LALTMOD | Mod::RALTMOD)
    {
        flags |= 0x04;
    }
    if !matches!(virtual_key, 0x5b | 0x5c)
        && keymod.intersects(Mod::LGUIMOD | Mod::RGUIMOD)
    {
        flags |= 0x08;
    }
    if virtual_key != 0xa5 && keymod.intersects(Mod::MODEMOD) {
        flags |= 0x06;
    }
    flags
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn physical_scancode_keeps_shifted_digit_identity() {
        let stroke = key_stroke(Some(Keycode::EXCLAIM), Some(Scancode::Num1), Mod::LSHIFTMOD).unwrap();
        assert_eq!(stroke.virtual_key, b'1' as u16);
        assert_eq!(stroke.scancode, 0x02);
        assert_eq!(stroke.modifiers, 0x01);
    }

    #[test]
    fn modifier_keys_do_not_include_their_own_bit() {
        let shift = key_stroke(Some(Keycode::LSHIFT), Some(Scancode::LShift), Mod::LSHIFTMOD).unwrap();
        assert_eq!(shift.virtual_key, 0xa0);
        assert_eq!(shift.modifiers, 0);
        let letter = key_stroke(
            Some(Keycode::A),
            Some(Scancode::A),
            Mod::LSHIFTMOD | Mod::LCTRLMOD,
        )
        .unwrap();
        assert_eq!(letter.modifiers, 0x03);
    }

    #[test]
    fn keypad_and_function_keys_use_physical_positions() {
        let keypad = key_stroke(Some(Keycode::KP_1), Some(Scancode::Kp1), Mod::NOMOD).unwrap();
        assert_eq!((keypad.virtual_key, keypad.scancode), (0x61, 0x4f));
        let function = key_stroke(Some(Keycode::F1), Some(Scancode::F1), Mod::NOMOD).unwrap();
        assert_eq!((function.virtual_key, function.scancode), (0x70, 0x3b));
    }

    #[test]
    fn keycode_only_function_keys_use_set1_scancodes() {
        let cases = [
            (Keycode::F1, 0x3b),
            (Keycode::F2, 0x3c),
            (Keycode::F3, 0x3d),
            (Keycode::F4, 0x3e),
            (Keycode::F5, 0x3f),
            (Keycode::F6, 0x40),
            (Keycode::F7, 0x41),
            (Keycode::F8, 0x42),
            (Keycode::F9, 0x43),
            (Keycode::F10, 0x44),
            (Keycode::F11, 0x57),
            (Keycode::F12, 0x58),
        ];
        for (index, (keycode, scancode)) in cases.into_iter().enumerate() {
            assert_eq!(
                keycode_key(keycode),
                Some((0x70 + index as u16, scancode))
            );
        }
    }

    #[test]
    fn scancode_can_translate_without_a_keycode() {
        let stroke = key_stroke(None, Some(Scancode::A), Mod::NOMOD).unwrap();
        assert_eq!((stroke.virtual_key, stroke.scancode), (b'A' as u16, 0x1e));
    }

    #[test]
    fn trigger_axis_is_clamped_to_wire_byte() {
        assert_eq!(trigger_byte(-32_768), 0);
        assert_eq!(trigger_byte(0), 0);
        assert_eq!(trigger_byte(32_767), 255);
        assert_eq!(trigger_byte(16_384), 128);
    }

    #[test]
    fn held_keys_suppress_duplicates_and_release_without_a_scancode() {
        let down = key_stroke(Some(Keycode::A), Some(Scancode::A), Mod::NOMOD).unwrap();
        let mut held = HeldKeys::default();
        assert!(held.press(down));
        assert!(!held.press(down));

        // Some synthetic SDL producers omit the scancode on key-up. The
        // fallback must find this one physical key and release it only once.
        let up = key_stroke(Some(Keycode::A), None, Mod::NOMOD).unwrap();
        assert_eq!(held.release(&up), Some((b'A' as u16, 0x1e)));
        assert!(held.release(&up).is_none());
    }
}
