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
