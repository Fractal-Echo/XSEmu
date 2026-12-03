//! The console's GameInput ABI as values: the interface IDs, each interface's methods in slot
//! order, and the errors. Titles use the original GameInput API (`GameInputCreate`, by ordinal 1),
//! and the console's and the PC's are the same API: the GDK ships one header for both, so a PC
//! interface's table has the console's slots.

/// A COM interface ID, laid out as Windows lays out a `GUID`.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Guid {
    pub data1: u32,
    pub data2: u16,
    pub data3: u16,
    pub data4: [u8; 8],
}

impl Guid {
    /// Reads the registry form `XXXXXXXX-XXXX-XXXX-XXXX-XXXXXXXXXXXX`.
    pub const fn parse(s: &str) -> Guid {
        let b = s.as_bytes();
        assert!(b.len() == 36 && b[8] == b'-' && b[13] == b'-' && b[18] == b'-' && b[23] == b'-');
        let mut data4 = [0u8; 8];
        let mut i = 0;
        while i < 8 {
            let at = if i < 2 { 19 + i * 2 } else { 24 + (i - 2) * 2 };
            data4[i] = hex(b, at, 2) as u8;
            i += 1;
        }
        Guid { data1: hex(b, 0, 8) as u32, data2: hex(b, 9, 4) as u16, data3: hex(b, 14, 4) as u16, data4 }
    }
}

const fn hex(b: &[u8], at: usize, len: usize) -> u64 {
    let mut v = 0u64;
    let mut i = 0;
    while i < len {
        let c = b[at + i];
        let d = match c {
            b'0'..=b'9' => c - b'0',
            b'a'..=b'f' => c - b'a' + 10,
            b'A'..=b'F' => c - b'A' + 10,
            _ => panic!("not a hex digit"),
        };
        v = v << 4 | d as u64;
        i += 1;
    }
    v
}

/// An interface: its ID and its methods after `IUnknown`'s three, in slot order.
pub struct Interface {
    pub name: &'static str,
    pub iid: Guid,
    pub methods: &'static [&'static str],
}

impl Interface {
    /// The slot of `method` in the interface's table, counting `IUnknown`'s.
    pub const fn slot(&self, method: &str) -> usize {
        let mut i = 0;
        while i < self.methods.len() {
            if eq(self.methods[i], method) {
                return 3 + i;
            }
            i += 1;
        }
        panic!("no such method");
    }

    /// The number of slots in the interface's table.
    pub const fn slots(&self) -> usize {
        3 + self.methods.len()
    }
}

const fn eq(a: &str, b: &str) -> bool {
    let (a, b) = (a.as_bytes(), b.as_bytes());
    if a.len() != b.len() {
        return false;
    }
    let mut i = 0;
    while i < a.len() {
        if a[i] != b[i] {
            return false;
        }
        i += 1;
    }
    true
}

pub const IUNKNOWN: Guid = Guid::parse("00000000-0000-0000-C000-000000000046");

pub const GAME_INPUT: Interface = Interface {
    name: "IGameInput",
    iid: Guid::parse("11BE2A7E-4254-445A-9C09-FFC40F006918"),
    methods: &[
        "GetCurrentTimestamp",
        "GetCurrentReading",
        "GetNextReading",
        "GetPreviousReading",
        "GetTemporalReading",
        "RegisterReadingCallback",
        "RegisterDeviceCallback",
        "RegisterGuideButtonCallback",
        "RegisterKeyboardLayoutCallback",
        "StopCallback",
        "UnregisterCallback",
        "CreateDispatcher",
        "CreateAggregateDevice",
        "FindDeviceFromId",
        "FindDeviceFromObject",
        "FindDeviceFromPlatformHandle",
        "FindDeviceFromPlatformString",
        "EnableOemDeviceSupport",
        "SetFocusPolicy",
    ],
};

pub const READING: Interface = Interface {
    name: "IGameInputReading",
    iid: Guid::parse("2156947A-E1FA-4DE0-A30B-D812931DBD8D"),
    methods: &[
        "GetInputKind",
        "GetSequenceNumber",
        "GetTimestamp",
        "GetDevice",
        "GetRawReport",
        "GetControllerAxisCount",
        "GetControllerAxisState",
        "GetControllerButtonCount",
        "GetControllerButtonState",
        "GetControllerSwitchCount",
        "GetControllerSwitchState",
        "GetKeyCount",
        "GetKeyState",
        "GetMouseState",
        "GetTouchCount",
        "GetTouchState",
        "GetMotionState",
        "GetArcadeStickState",
        "GetFlightStickState",
        "GetGamepadState",
        "GetRacingWheelState",
        "GetUiNavigationState",
    ],
};

pub const DEVICE: Interface = Interface {
    name: "IGameInputDevice",
    iid: Guid::parse("31DD86FB-4C1B-408A-868F-439B3CD47125"),
    methods: &[
        "GetDeviceInfo",
        "GetDeviceStatus",
        "GetBatteryState",
        "CreateForceFeedbackEffect",
        "IsForceFeedbackMotorPoweredOn",
        "SetForceFeedbackMotorGain",
        "SetHapticMotorState",
        "SetRumbleState",
        "SetInputSynchronizationState",
        "SendInputSynchronizationHint",
        "PowerOff",
        "CreateRawDeviceReport",
        "GetRawDeviceFeature",
        "SetRawDeviceFeature",
        "SendRawDeviceOutput",
        "SendRawDeviceOutputWithResponse",
        "ExecuteRawDeviceIoControl",
        "AcquireExclusiveRawDeviceAccess",
        "ReleaseExclusiveRawDeviceAccess",
    ],
};

pub const DISPATCHER: Interface = Interface {
    name: "IGameInputDispatcher",
    iid: Guid::parse("415EED2E-98CB-42C2-8F28-B94601074E31"),
    methods: &["Dispatch", "OpenWaitHandle"],
};

pub const S_OK: i32 = 0;
pub const E_NOTIMPL: i32 = 0x8000_4001_u32 as i32;
pub const E_NOINTERFACE: i32 = 0x8000_4002_u32 as i32;
pub const E_POINTER: i32 = 0x8000_4003_u32 as i32;

pub const DEVICE_DISCONNECTED: i32 = 0x838A_0001_u32 as i32;
pub const DEVICE_NOT_FOUND: i32 = 0x838A_0002_u32 as i32;
pub const READING_NOT_FOUND: i32 = 0x838A_0003_u32 as i32;
pub const REFERENCE_READING_TOO_OLD: i32 = 0x838A_0004_u32 as i32;
pub const TIMESTAMP_OUT_OF_RANGE: i32 = 0x838A_0005_u32 as i32;
pub const INSUFFICIENT_FORCE_FEEDBACK_RESOURCES: i32 = 0x838A_0006_u32 as i32;

/// `GameInputKind` bits.
pub const KIND_KEYBOARD: u32 = 0x0000_0010;
pub const KIND_GAMEPAD: u32 = 0x0004_0000;
pub const KIND_UI_NAVIGATION: u32 = 0x0100_0000;

/// `GameInputDeviceStatus` bits.
pub const STATUS_CONNECTED: u32 = 0x1;
pub const STATUS_INPUT_ENABLED: u32 = 0x2;

/// `GameInputEnumerationKind`.
pub const ENUMERATION_NONE: u32 = 0;
pub const ENUMERATION_ASYNC: u32 = 1;
pub const ENUMERATION_BLOCKING: u32 = 2;

/// `GameInputDeviceFamily`.
pub const FAMILY_XBOX_ONE: i32 = 1;
pub const FAMILY_HID: i32 = 3;

/// `GameInputGamepadButtons` bits.
pub mod buttons {
    pub const MENU: u32 = 0x0001;
    pub const VIEW: u32 = 0x0002;
    pub const A: u32 = 0x0004;
    pub const B: u32 = 0x0008;
    pub const X: u32 = 0x0010;
    pub const Y: u32 = 0x0020;
    pub const DPAD_UP: u32 = 0x0040;
    pub const DPAD_DOWN: u32 = 0x0080;
    pub const DPAD_LEFT: u32 = 0x0100;
    pub const DPAD_RIGHT: u32 = 0x0200;
    pub const LEFT_SHOULDER: u32 = 0x0400;
    pub const RIGHT_SHOULDER: u32 = 0x0800;
    pub const LEFT_THUMBSTICK: u32 = 0x1000;
    pub const RIGHT_THUMBSTICK: u32 = 0x2000;
}

/// `GameInputUiNavigationButtons` bits.
pub mod ui {
    pub const MENU: u32 = 0x0000_0001;
    pub const VIEW: u32 = 0x0000_0002;
    pub const ACCEPT: u32 = 0x0000_0004;
    pub const CANCEL: u32 = 0x0000_0008;
    pub const UP: u32 = 0x0000_0010;
    pub const DOWN: u32 = 0x0000_0020;
    pub const LEFT: u32 = 0x0000_0040;
    pub const RIGHT: u32 = 0x0000_0080;
    pub const CONTEXT1: u32 = 0x0000_0100;
    pub const CONTEXT2: u32 = 0x0000_0200;
    pub const CONTEXT3: u32 = 0x0000_0400;
    pub const CONTEXT4: u32 = 0x0000_0800;
    pub const PAGE_UP: u32 = 0x0000_1000;
    pub const PAGE_DOWN: u32 = 0x0000_2000;
    pub const PAGE_LEFT: u32 = 0x0000_4000;
    pub const PAGE_RIGHT: u32 = 0x0000_8000;
    pub const SCROLL_UP: u32 = 0x0001_0000;
    pub const SCROLL_DOWN: u32 = 0x0002_0000;
    pub const SCROLL_LEFT: u32 = 0x0004_0000;
    pub const SCROLL_RIGHT: u32 = 0x0008_0000;
}

/// `GameInputKeyState`: one key held, as a keyboard reading lists it.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct KeyState {
    /// The key's scan code (set 1), with `0xE000` for the extended keys.
    pub scan_code: u32,
    /// The character the key gives with the modifiers held, 0 for none.
    pub code_point: u32,
    pub virtual_key: u8,
    pub is_dead_key: bool,
}

/// `GameInputGamepadState`.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct GamepadState {
    pub buttons: u32,
    pub left_trigger: f32,
    pub right_trigger: f32,
    pub left_thumbstick_x: f32,
    pub left_thumbstick_y: f32,
    pub right_thumbstick_x: f32,
    pub right_thumbstick_y: f32,
}

/// `GameInputString`.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct GameInputString {
    pub size_in_bytes: u32,
    pub code_point_count: u32,
    /// UTF-8, nul-terminated.
    pub data: usize,
    /// The code points, with a 0 after them.
    pub code_points: usize,
}

/// `GameInputKeyboardInfo`.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct KeyboardInfo {
    pub kind: i32,
    pub layout: u32,
    pub key_count: u32,
    pub function_key_count: u32,
    pub max_simultaneous_keys: u32,
    pub platform_type: u32,
    pub platform_subtype: u32,
    /// A [`GameInputString`].
    pub native_language: usize,
}

/// `GameInputGamepadInfo`: each button's label (`GameInputLabel`), menu to right thumbstick.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct GamepadInfo {
    pub labels: [i32; 14],
}

/// `GameInputLabelUnknown`.
pub const LABEL_UNKNOWN: i32 = -1;

/// `GameInputDeviceInfo`; the pointers are addresses, 0 for none.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct DeviceInfo {
    pub info_size: u32,
    pub vendor_id: u16,
    pub product_id: u16,
    pub revision_number: u16,
    pub interface_number: u8,
    pub collection_number: u8,
    /// `GameInputUsage`: page, then id.
    pub usage: [u16; 2],
    /// `GameInputVersion`s: major, minor, build, revision.
    pub hardware_version: [u16; 4],
    pub firmware_version: [u16; 4],
    /// `APP_LOCAL_DEVICE_ID`s.
    pub device_id: [u8; 32],
    pub device_root_id: [u8; 32],
    pub device_family: i32,
    pub capabilities: u32,
    pub supported_input: u32,
    pub supported_rumble_motors: u32,
    pub input_report_count: u32,
    pub output_report_count: u32,
    pub feature_report_count: u32,
    pub controller_axis_count: u32,
    pub controller_button_count: u32,
    pub controller_switch_count: u32,
    pub touch_point_count: u32,
    pub touch_sensor_count: u32,
    pub force_feedback_motor_count: u32,
    pub haptic_feedback_motor_count: u32,
    pub device_string_count: u32,
    pub device_descriptor_size: u32,
    pub input_report_info: usize,
    pub output_report_info: usize,
    pub feature_report_info: usize,
    pub controller_axis_info: usize,
    pub controller_button_info: usize,
    pub controller_switch_info: usize,
    pub keyboard_info: usize,
    pub mouse_info: usize,
    pub touch_sensor_info: usize,
    pub motion_info: usize,
    pub arcade_stick_info: usize,
    pub flight_stick_info: usize,
    pub gamepad_info: usize,
    pub racing_wheel_info: usize,
    pub ui_navigation_info: usize,
    pub force_feedback_motor_info: usize,
    pub haptic_feedback_motor_info: usize,
    pub display_name: usize,
    pub device_strings: usize,
    pub device_descriptor_data: usize,
}

/// The bit that marks a callback token as the Core's own (a registration the Core answers itself);
/// the PC's GameInput hands out tokens below it.
pub const CORE_TOKEN: u64 = 1 << 63;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn interface_ids_are_read_from_their_registry_form() {
        assert_eq!(IUNKNOWN, Guid { data1: 0, data2: 0, data3: 0, data4: [0xc0, 0, 0, 0, 0, 0, 0, 0x46] });
        let g = GAME_INPUT.iid;
        assert_eq!((g.data1, g.data2, g.data3), (0x11be_2a7e, 0x4254, 0x445a));
        assert_eq!(g.data4, [0x9c, 0x09, 0xff, 0xc4, 0x0f, 0x00, 0x69, 0x18]);
        assert_eq!(std::mem::size_of::<Guid>(), 16);
    }

    #[test]
    fn structs_have_the_consoles_layout() {
        use std::mem::{offset_of, size_of};
        assert_eq!(size_of::<KeyState>(), 12);
        assert_eq!(size_of::<GamepadState>(), 28);
        assert_eq!(size_of::<GameInputString>(), 24);
        assert_eq!((size_of::<KeyboardInfo>(), offset_of!(KeyboardInfo, native_language)), (40, 32));
        assert_eq!(size_of::<GamepadInfo>(), 56);
        assert_eq!(offset_of!(DeviceInfo, usage), 12);
        assert_eq!(offset_of!(DeviceInfo, device_id), 32);
        assert_eq!(offset_of!(DeviceInfo, device_family), 96);
        assert_eq!(offset_of!(DeviceInfo, supported_input), 104);
        assert_eq!(offset_of!(DeviceInfo, input_report_info), 160);
        assert_eq!(offset_of!(DeviceInfo, keyboard_info), 208);
        assert_eq!(offset_of!(DeviceInfo, gamepad_info), 256);
        assert_eq!(size_of::<DeviceInfo>(), 320);
    }

    #[test]
    fn slots_are_in_the_consoles_order() {
        assert_eq!(GAME_INPUT.slots(), 22);
        assert_eq!(READING.slots(), 25);
        assert_eq!(DEVICE.slots(), 22);
        assert_eq!(DISPATCHER.slots(), 5);
        assert_eq!(GAME_INPUT.slot("GetCurrentTimestamp") * 8, 0x18);
        assert_eq!(GAME_INPUT.slot("RegisterReadingCallback") * 8, 0x40);
        assert_eq!(GAME_INPUT.slot("CreateDispatcher") * 8, 0x70);
        assert_eq!(GAME_INPUT.slot("SetFocusPolicy") * 8, 0xa8);
        assert_eq!(READING.slot("GetKeyState") * 8, 0x78);
        assert_eq!(READING.slot("GetGamepadState") * 8, 0xb0);
        assert_eq!(DEVICE.slot("SetRumbleState") * 8, 0x50);
        assert_eq!(DEVICE.slot("ReleaseExclusiveRawDeviceAccess") * 8, 0xa8);
        for i in [&GAME_INPUT, &READING, &DEVICE, &DISPATCHER] {
            let mut names = i.methods.to_vec();
            names.sort_unstable();
            names.dedup();
            assert_eq!(names.len(), i.methods.len(), "{} names each method once", i.name);
        }
    }
}
