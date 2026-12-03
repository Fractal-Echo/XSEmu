//! Scripted input: a plain-text script of key presses and gamepad buttons, played on the run's clock
//! into the Core's own GameInput devices (`scripted.rs`, Windows), so a run can get past menus with no
//! one at the PC and no input through the OS. This file parses a script and plays it as timed presses
//! and releases; it doesn't know GameInput.
//!
//! One step per line; `#` starts a comment:
//!
//! ```text
//! 5s pad A                     # 5 s into the run, press A
//! +2s pad dpad_down hold 0.5   # 2 s after the step before finished, hold d-pad down for half a second
//! present 900 key Enter        # once the title has presented 900 frames
//! frame 1200 +1s key F         # every condition holds: 1200 frames shown and 1 s after the step before
//! 60s key Shift hold 0.2
//! 80s text "abc"               # typed: each character pressed and released
//! 90s pad left_stick 0 1 hold 2
//! 95s                          # a wait with no input
//! ```
//!
//! When: `<s>s` is seconds from the run's start (the clock `--grab-at` counts), `+<s>s` seconds after the
//! step before finished (its last key released), `present <n>` the title's `PresentX` calls and
//! `frame <n>` the title's frames the Core has shown. A step fires when every condition it names holds,
//! never before the step before it has finished and at least [`GAP`] after that, so a release always
//! reaches the title before the next press. Once the title shows frames, each change also waits for
//! [`FRAMES_BETWEEN`] frames since the one before (at most [`FRAME_WAIT`]), so a title that reads once a
//! frame misses none.
//!
//! What: `key <name>`, `pad <control>`, `text "<characters>"`, each with `hold <s>` (default
//! [`HOLD`]; for `text`, each character's press and the gap after it, default [`TYPE_HOLD`]).

use std::time::Duration;

use crate::abi::{GamepadState, KeyState, buttons, ui};

/// How long a key or button is held unless the step says.
pub const HOLD: Duration = Duration::from_millis(200);
/// How long each character of `text` is held, and the gap after it.
pub const TYPE_HOLD: Duration = Duration::from_millis(100);

/// A key: its name in scripts, virtual key, scan code (set 1, `0xE000` for extended keys) and the
/// characters it gives without and with Shift (US layout; 0 for none).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Key {
    pub name: &'static str,
    pub vk: u8,
    pub scan: u32,
    pub plain: u32,
    pub shifted: u32,
}

const fn key(name: &'static str, vk: u8, scan: u32, plain: char, shifted: char) -> Key {
    Key { name, vk, scan, plain: plain as u32, shifted: shifted as u32 }
}

const NONE: char = '\0';

/// Every key a script can press, by name.
pub const KEYS: &[Key] = &[
    key("A", b'A', 0x1E, 'a', 'A'),
    key("B", b'B', 0x30, 'b', 'B'),
    key("C", b'C', 0x2E, 'c', 'C'),
    key("D", b'D', 0x20, 'd', 'D'),
    key("E", b'E', 0x12, 'e', 'E'),
    key("F", b'F', 0x21, 'f', 'F'),
    key("G", b'G', 0x22, 'g', 'G'),
    key("H", b'H', 0x23, 'h', 'H'),
    key("I", b'I', 0x17, 'i', 'I'),
    key("J", b'J', 0x24, 'j', 'J'),
    key("K", b'K', 0x25, 'k', 'K'),
    key("L", b'L', 0x26, 'l', 'L'),
    key("M", b'M', 0x32, 'm', 'M'),
    key("N", b'N', 0x31, 'n', 'N'),
    key("O", b'O', 0x18, 'o', 'O'),
    key("P", b'P', 0x19, 'p', 'P'),
    key("Q", b'Q', 0x10, 'q', 'Q'),
    key("R", b'R', 0x13, 'r', 'R'),
    key("S", b'S', 0x1F, 's', 'S'),
    key("T", b'T', 0x14, 't', 'T'),
    key("U", b'U', 0x16, 'u', 'U'),
    key("V", b'V', 0x2F, 'v', 'V'),
    key("W", b'W', 0x11, 'w', 'W'),
    key("X", b'X', 0x2D, 'x', 'X'),
    key("Y", b'Y', 0x15, 'y', 'Y'),
    key("Z", b'Z', 0x2C, 'z', 'Z'),
    key("1", b'1', 0x02, '1', '!'),
    key("2", b'2', 0x03, '2', '@'),
    key("3", b'3', 0x04, '3', '#'),
    key("4", b'4', 0x05, '4', '$'),
    key("5", b'5', 0x06, '5', '%'),
    key("6", b'6', 0x07, '6', '^'),
    key("7", b'7', 0x08, '7', '&'),
    key("8", b'8', 0x09, '8', '*'),
    key("9", b'9', 0x0A, '9', '('),
    key("0", b'0', 0x0B, '0', ')'),
    key("-", 0xBD, 0x0C, '-', '_'),
    key("=", 0xBB, 0x0D, '=', '+'),
    key("[", 0xDB, 0x1A, '[', '{'),
    key("]", 0xDD, 0x1B, ']', '}'),
    key("\\", 0xDC, 0x2B, '\\', '|'),
    key(";", 0xBA, 0x27, ';', ':'),
    key("'", 0xDE, 0x28, '\'', '"'),
    key(",", 0xBC, 0x33, ',', '<'),
    key(".", 0xBE, 0x34, '.', '>'),
    key("/", 0xBF, 0x35, '/', '?'),
    key("\u{60}", 0xC0, 0x29, '\u{60}', '~'),
    key("Space", 0x20, 0x39, ' ', ' '),
    key("Enter", 0x0D, 0x1C, '\r', '\r'),
    key("Tab", 0x09, 0x0F, '\t', '\t'),
    key("Backspace", 0x08, 0x0E, '\u{8}', '\u{8}'),
    key("Escape", 0x1B, 0x01, '\u{1b}', '\u{1b}'),
    key("Shift", 0xA0, 0x2A, NONE, NONE),
    key("Ctrl", 0xA2, 0x1D, NONE, NONE),
    key("Alt", 0xA4, 0x38, NONE, NONE),
    key("CapsLock", 0x14, 0x3A, NONE, NONE),
    key("F1", 0x70, 0x3B, NONE, NONE),
    key("F2", 0x71, 0x3C, NONE, NONE),
    key("F3", 0x72, 0x3D, NONE, NONE),
    key("F4", 0x73, 0x3E, NONE, NONE),
    key("F5", 0x74, 0x3F, NONE, NONE),
    key("F6", 0x75, 0x40, NONE, NONE),
    key("F7", 0x76, 0x41, NONE, NONE),
    key("F8", 0x77, 0x42, NONE, NONE),
    key("F9", 0x78, 0x43, NONE, NONE),
    key("F10", 0x79, 0x44, NONE, NONE),
    key("F11", 0x7A, 0x57, NONE, NONE),
    key("F12", 0x7B, 0x58, NONE, NONE),
    key("Up", 0x26, 0xE048, NONE, NONE),
    key("Down", 0x28, 0xE050, NONE, NONE),
    key("Left", 0x25, 0xE04B, NONE, NONE),
    key("Right", 0x27, 0xE04D, NONE, NONE),
    key("Insert", 0x2D, 0xE052, NONE, NONE),
    key("Delete", 0x2E, 0xE053, NONE, NONE),
    key("Home", 0x24, 0xE047, NONE, NONE),
    key("End", 0x23, 0xE04F, NONE, NONE),
    key("PageUp", 0x21, 0xE049, NONE, NONE),
    key("PageDown", 0x22, 0xE051, NONE, NONE),
];

/// Other names for keys.
const KEY_ALIASES: &[(&str, &str)] = &[
    ("return", "Enter"),
    ("esc", "Escape"),
    ("control", "Ctrl"),
    ("pgup", "PageUp"),
    ("pgdn", "PageDown"),
    ("del", "Delete"),
    ("ins", "Insert"),
];

const SHIFT: usize = 52;

/// The key named `name`, any case.
pub fn find_key(name: &str) -> Option<&'static Key> {
    let name = KEY_ALIASES.iter().find(|(a, _)| a.eq_ignore_ascii_case(name)).map_or(name, |(_, k)| k);
    KEYS.iter().find(|k| k.name.eq_ignore_ascii_case(name))
}

/// The key that types `c` on a US layout, and whether it needs Shift.
fn typing(c: char) -> Option<(&'static Key, bool)> {
    let c = match c {
        '\n' => '\r',
        c => c,
    } as u32;
    KEYS.iter().find_map(|k| {
        if k.plain == c && c != 0 {
            Some((k, false))
        } else if k.shifted == c && c != 0 {
            Some((k, true))
        } else {
            None
        }
    })
}

/// A gamepad control a script presses.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Control {
    /// `GameInputGamepadButtons` bits.
    Button(u32),
    LeftTrigger,
    RightTrigger,
    LeftStick(f32, f32),
    RightStick(f32, f32),
}

const PAD_BUTTONS: &[(&str, u32)] = &[
    ("a", buttons::A),
    ("b", buttons::B),
    ("x", buttons::X),
    ("y", buttons::Y),
    ("menu", buttons::MENU),
    ("start", buttons::MENU),
    ("view", buttons::VIEW),
    ("back", buttons::VIEW),
    ("dpad_up", buttons::DPAD_UP),
    ("dpad_down", buttons::DPAD_DOWN),
    ("dpad_left", buttons::DPAD_LEFT),
    ("dpad_right", buttons::DPAD_RIGHT),
    ("lb", buttons::LEFT_SHOULDER),
    ("left_shoulder", buttons::LEFT_SHOULDER),
    ("rb", buttons::RIGHT_SHOULDER),
    ("right_shoulder", buttons::RIGHT_SHOULDER),
    ("ls", buttons::LEFT_THUMBSTICK),
    ("left_thumbstick", buttons::LEFT_THUMBSTICK),
    ("rs", buttons::RIGHT_THUMBSTICK),
    ("right_thumbstick", buttons::RIGHT_THUMBSTICK),
];

impl Control {
    fn name(self) -> String {
        match self {
            Control::Button(b) => PAD_BUTTONS.iter().find(|(_, v)| *v == b).map_or_else(|| format!("{b:#x}"), |(n, _)| n.to_uppercase()),
            Control::LeftTrigger => "LT".into(),
            Control::RightTrigger => "RT".into(),
            Control::LeftStick(x, y) => format!("left_stick {x} {y}"),
            Control::RightStick(x, y) => format!("right_stick {x} {y}"),
        }
    }
}

/// What a step does.
#[derive(Clone, Debug, PartialEq)]
pub enum Action {
    Key {
        key: &'static Key,
        hold: Duration,
    },
    Pad {
        control: Control,
        hold: Duration,
    },
    /// Each character's key, with Shift where it needs it.
    Text {
        keys: Vec<(&'static Key, bool)>,
        hold: Duration,
    },
}

/// One line of a script: when it fires, and what it does (nothing for a wait).
#[derive(Clone, Debug, PartialEq)]
pub struct Step {
    pub line: usize,
    pub source: String,
    pub at: Duration,
    pub after: Duration,
    pub frame: u64,
    pub present: u64,
    pub action: Option<Action>,
}

impl Step {
    /// The press and release times of the step's input, from the moment it fires, in order.
    fn inputs(&self) -> Vec<(Duration, Input)> {
        match &self.action {
            None => Vec::new(),
            Some(Action::Key { key, hold }) => vec![(Duration::ZERO, Input::KeyDown(key)), (*hold, Input::KeyUp(key))],
            Some(Action::Pad { control, hold }) => vec![(Duration::ZERO, Input::PadDown(*control)), (*hold, Input::PadUp(*control))],
            Some(Action::Text { keys, hold }) => {
                let shift = &KEYS[SHIFT];
                let mut out = Vec::new();
                for (n, (key, shifted)) in keys.iter().enumerate() {
                    let down = *hold * 2 * n as u32;
                    if *shifted {
                        out.push((down, Input::KeyDown(shift)));
                    }
                    out.push((down, Input::KeyDown(key)));
                    out.push((down + *hold, Input::KeyUp(key)));
                    if *shifted {
                        out.push((down + *hold, Input::KeyUp(shift)));
                    }
                }
                out
            }
        }
    }
}

/// A parsed script.
#[derive(Clone, Debug, PartialEq)]
pub struct Script {
    pub steps: Vec<Step>,
}

impl Script {
    /// Whether any step presses keys, or gamepad controls: the devices the script needs.
    pub fn uses(&self) -> (bool, bool) {
        let keys = self.steps.iter().any(|s| matches!(s.action, Some(Action::Key { .. } | Action::Text { .. })));
        let pad = self.steps.iter().any(|s| matches!(s.action, Some(Action::Pad { .. })));
        (keys, pad)
    }
}

/// Reads a script; an error names the line and what is wrong with it.
pub fn parse(text: &str) -> Result<Script, String> {
    let mut steps = Vec::new();
    for (n, raw) in text.lines().enumerate() {
        let line = n + 1;
        let source = strip_comment(raw).trim();
        if source.is_empty() {
            continue;
        }
        let step = parse_step(line, source).map_err(|e| format!("line {line}: {e}: {source}"))?;
        steps.push(step);
    }
    if steps.is_empty() {
        return Err("no steps".into());
    }
    Ok(Script { steps })
}

/// The line up to a `#` outside quotes.
fn strip_comment(line: &str) -> &str {
    let mut quoted = false;
    let mut escaped = false;
    for (i, c) in line.char_indices() {
        match c {
            _ if escaped => escaped = false,
            '\\' if quoted => escaped = true,
            '"' => quoted = !quoted,
            '#' if !quoted => return &line[..i],
            _ => {}
        }
    }
    line
}

/// Words, with a quoted string as one word (its quotes kept, so `text` knows it was quoted).
fn words(line: &str) -> Result<Vec<String>, String> {
    let mut out = Vec::new();
    let mut chars = line.chars().peekable();
    while let Some(&c) = chars.peek() {
        if c.is_whitespace() {
            chars.next();
            continue;
        }
        let mut word = String::new();
        if c == '"' {
            word.push(chars.next().unwrap_or('"'));
            let mut closed = false;
            while let Some(c) = chars.next() {
                match c {
                    '\\' => match chars.next() {
                        Some('n') => word.push('\n'),
                        Some('t') => word.push('\t'),
                        Some(c @ ('"' | '\\')) => word.push(c),
                        Some(c) => return Err(format!("unknown escape \\{c}")),
                        None => return Err("unclosed quote".into()),
                    },
                    '"' => {
                        closed = true;
                        break;
                    }
                    c => word.push(c),
                }
            }
            if !closed {
                return Err("unclosed quote".into());
            }
        } else {
            while let Some(&c) = chars.peek() {
                if c.is_whitespace() {
                    break;
                }
                word.push(c);
                chars.next();
            }
        }
        out.push(word);
    }
    Ok(out)
}

fn seconds(word: &str) -> Option<Duration> {
    word.strip_suffix('s')
        .unwrap_or(word)
        .parse::<f64>()
        .ok()
        .filter(|v| v.is_finite() && *v >= 0.0)
        .and_then(|v| Duration::try_from_secs_f64(v).ok())
}

fn count(word: Option<&String>, what: &str) -> Result<u64, String> {
    word.and_then(|w| w.parse().ok()).ok_or_else(|| format!("{what} takes a count"))
}

fn axis(word: Option<&String>) -> Result<f32, String> {
    word.and_then(|w| w.parse::<f32>().ok()).filter(|v| (-1.0..=1.0).contains(v)).ok_or_else(|| "a stick takes x and y from -1 to 1".into())
}

fn parse_step(line: usize, source: &str) -> Result<Step, String> {
    let words = words(source)?;
    let mut step = Step { line, source: source.into(), at: Duration::ZERO, after: Duration::ZERO, frame: 0, present: 0, action: None };
    let mut i = 0;
    let mut when = false;
    while i < words.len() {
        let w = words[i].as_str();
        match w {
            "frame" => {
                step.frame = count(words.get(i + 1), "frame")?;
                i += 2;
            }
            "present" => {
                step.present = count(words.get(i + 1), "present")?;
                i += 2;
            }
            _ if w.starts_with('+') && w.ends_with('s') => {
                step.after = seconds(&w[1..]).ok_or_else(|| format!("{w} isn't seconds"))?;
                i += 1;
            }
            _ if w.ends_with('s') && w.as_bytes()[0].is_ascii_digit() => {
                step.at = seconds(w).ok_or_else(|| format!("{w} isn't seconds"))?;
                i += 1;
            }
            _ => break,
        }
        when = true;
    }
    if !when {
        return Err("a step starts with when: 5s, +2s, present 900 or frame 1200".into());
    }
    let Some(what) = words.get(i) else { return Ok(step) };
    let mut rest: Vec<&String> = words[i + 1..].iter().collect();
    let mut hold = None;
    if let Some(at) = rest.iter().position(|w| w.as_str() == "hold") {
        let value = rest.get(at + 1).ok_or("hold takes seconds")?;
        let held = seconds(value).filter(|d| !d.is_zero()).ok_or_else(|| format!("hold {value} isn't seconds above 0"))?;
        hold = Some(held);
        rest.drain(at..at + 2);
    }
    step.action = Some(match what.as_str() {
        "key" => {
            let [name] = rest[..] else { return Err("key takes one key name".into()) };
            let key = find_key(name).ok_or_else(|| format!("unknown key {name}"))?;
            Action::Key { key, hold: hold.unwrap_or(HOLD) }
        }
        "pad" => {
            let name = rest.first().ok_or("pad takes a control")?.to_ascii_lowercase();
            let control = match name.as_str() {
                "lt" | "left_trigger" => Control::LeftTrigger,
                "rt" | "right_trigger" => Control::RightTrigger,
                "left_stick" => Control::LeftStick(axis(rest.get(1).copied())?, axis(rest.get(2).copied())?),
                "right_stick" => Control::RightStick(axis(rest.get(1).copied())?, axis(rest.get(2).copied())?),
                n => Control::Button(PAD_BUTTONS.iter().find(|(b, _)| *b == n).ok_or_else(|| format!("unknown pad control {n}"))?.1),
            };
            let words = if matches!(control, Control::LeftStick(..) | Control::RightStick(..)) { 3 } else { 1 };
            if rest.len() != words {
                return Err(format!("pad {name} takes {} value(s)", words - 1));
            }
            Action::Pad { control, hold: hold.unwrap_or(HOLD) }
        }
        "text" => {
            let [quoted] = rest[..] else { return Err("text takes one quoted string".into()) };
            let chars = quoted.strip_prefix('"').ok_or("text takes a quoted string")?;
            if chars.is_empty() {
                return Err("text is empty".into());
            }
            let keys = chars.chars().map(|c| typing(c).ok_or_else(|| format!("no key types {c:?}"))).collect::<Result<_, _>>()?;
            Action::Text { keys, hold: hold.unwrap_or(TYPE_HOLD) }
        }
        other => return Err(format!("unknown input {other}: key, pad or text")),
    });
    Ok(step)
}

/// One press or release.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Input {
    KeyDown(&'static Key),
    KeyUp(&'static Key),
    PadDown(Control),
    PadUp(Control),
}

impl Input {
    pub fn is_key(self) -> bool {
        matches!(self, Input::KeyDown(_) | Input::KeyUp(_))
    }
}

impl std::fmt::Display for Input {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Input::KeyDown(k) => write!(f, "key {} down", k.name),
            Input::KeyUp(k) => write!(f, "key {} up", k.name),
            Input::PadDown(c) => write!(f, "pad {} down", c.name()),
            Input::PadUp(c) => write!(f, "pad {} up", c.name()),
        }
    }
}

/// Where the run is, as the script's conditions read it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Now {
    pub elapsed: Duration,
    pub frames: u64,
    pub presents: u64,
}

/// One input the script gives now, with the step it came from.
#[derive(Clone, Debug, PartialEq)]
pub struct Fired {
    pub input: Input,
    pub line: usize,
}

/// The least time between one step's last input and the next step's first, so the title sees a
/// release before the next press, however soon the next step is due.
pub const GAP: Duration = HOLD;
/// Once the title shows frames, each change waits until this many more have been shown since the
/// change before, so a title that reads its devices once a frame sees every change...
pub const FRAMES_BETWEEN: u64 = 2;
/// ...for at most this long, so input never sticks while the title shows no frames.
pub const FRAME_WAIT: Duration = Duration::from_secs(1);

/// Plays a script: each poll gives at most one change, the inputs due together, so each change is
/// a reading of its own.
pub struct Player {
    steps: Vec<Step>,
    next: usize,
    /// When the latest inputs were given, and the frames shown then.
    given: Option<(Duration, u64)>,
    /// Inputs given a time and not yet due, in time order, with their step's line.
    pending: Vec<(Duration, Input, usize)>,
}

impl Player {
    pub fn new(script: Script) -> Player {
        Player { steps: script.steps, next: 0, given: None, pending: Vec::new() }
    }

    /// The steps fired so far, and all of them.
    pub fn progress(&self) -> (usize, usize) {
        (self.next, self.steps.len())
    }

    /// The next step to fire, as written.
    pub fn next_step(&self) -> Option<&str> {
        self.steps.get(self.next).map(|s| s.source.as_str())
    }

    /// Every step fired and every input given.
    pub fn done(&self) -> bool {
        self.next == self.steps.len() && self.pending.is_empty()
    }

    /// Whether the title has had the frames to see the latest change.
    fn seen(&self, now: Now) -> bool {
        self.given.is_none_or(|(at, frames)| now.frames == 0 || now.frames >= frames + FRAMES_BETWEEN || now.elapsed >= at + FRAME_WAIT)
    }

    /// When the step before finished: its last input given (the start for the first step).
    fn finished(&self) -> Duration {
        self.given.map_or(Duration::ZERO, |(at, _)| at)
    }

    fn ready(&self, step: &Step, now: Now) -> bool {
        let gap = if self.given.is_some() { step.after.max(GAP) } else { step.after };
        self.pending.is_empty()
            && now.elapsed >= step.at
            && now.elapsed >= self.finished() + gap
            && now.frames >= step.frame
            && now.presents >= step.present
            && self.seen(now)
    }

    /// The next change due by `now`, if one is: the next inputs already timed, else the first of a
    /// step whose conditions now hold. A step fires only once the step before has given all its
    /// inputs.
    pub fn poll(&mut self, now: Now) -> Vec<Fired> {
        loop {
            if let Some(&(first, ..)) = self.pending.first() {
                if first > now.elapsed || !self.seen(now) {
                    return Vec::new();
                }
                let together = self.pending.iter().take_while(|(t, ..)| *t == first).count();
                self.given = Some((now.elapsed, now.frames));
                return self.pending.drain(..together).map(|(_, input, line)| Fired { input, line }).collect();
            }
            let Some(step) = self.steps.get(self.next) else { return Vec::new() };
            if !self.ready(step, now) {
                return Vec::new();
            }
            let fired = now.elapsed;
            self.pending = step.inputs().into_iter().map(|(t, input)| (fired + t, input, step.line)).collect();
            self.next += 1;
            if self.pending.is_empty() {
                self.given = Some((now.elapsed, now.frames));
            }
        }
    }

    /// The next time a poll could give something, if the next thing waits only on the clock;
    /// None when it waits on frames or presents too, or nothing is left.
    pub fn wake(&self) -> Option<Duration> {
        if let Some((t, ..)) = self.pending.first() {
            return Some(*t);
        }
        let step = self.steps.get(self.next)?;
        let gap = if self.given.is_some() { step.after.max(GAP) } else { step.after };
        (step.frame == 0 && step.present == 0).then(|| step.at.max(self.finished() + gap))
    }
}

/// What the script's devices hold: keys down, and the gamepad's controls.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Held {
    /// Keys down, in the order pressed, each with how many presses hold it.
    keys: Vec<(&'static Key, u32)>,
    /// Each button bit's presses holding it.
    buttons: [u32; 16],
    pad: GamepadState,
}

impl Held {
    /// Applies `input`.
    pub fn apply(&mut self, input: Input) {
        match input {
            Input::KeyDown(k) => match self.keys.iter_mut().find(|(h, _)| h.name == k.name) {
                Some((_, n)) => *n += 1,
                None => self.keys.push((k, 1)),
            },
            Input::KeyUp(k) => {
                if let Some(at) = self.keys.iter().position(|(h, _)| h.name == k.name) {
                    self.keys[at].1 -= 1;
                    if self.keys[at].1 == 0 {
                        self.keys.remove(at);
                    }
                }
            }
            Input::PadDown(c) => match c {
                Control::Button(b) => {
                    self.buttons[b.trailing_zeros() as usize & 15] += 1;
                    self.pad.buttons |= b;
                }
                Control::LeftTrigger => self.pad.left_trigger = 1.0,
                Control::RightTrigger => self.pad.right_trigger = 1.0,
                Control::LeftStick(x, y) => (self.pad.left_thumbstick_x, self.pad.left_thumbstick_y) = (x, y),
                Control::RightStick(x, y) => (self.pad.right_thumbstick_x, self.pad.right_thumbstick_y) = (x, y),
            },
            Input::PadUp(c) => match c {
                Control::Button(b) => {
                    let n = &mut self.buttons[b.trailing_zeros() as usize & 15];
                    *n = n.saturating_sub(1);
                    if *n == 0 {
                        self.pad.buttons &= !b;
                    }
                }
                Control::LeftTrigger => self.pad.left_trigger = 0.0,
                Control::RightTrigger => self.pad.right_trigger = 0.0,
                Control::LeftStick(..) => (self.pad.left_thumbstick_x, self.pad.left_thumbstick_y) = (0.0, 0.0),
                Control::RightStick(..) => (self.pad.right_thumbstick_x, self.pad.right_thumbstick_y) = (0.0, 0.0),
            },
        }
    }

    /// The keys down, as a keyboard reading lists them: each with the character it gives with the
    /// Shift held now.
    pub fn key_states(&self) -> Vec<KeyState> {
        let shift = self.keys.iter().any(|(k, _)| k.name == "Shift");
        self.keys
            .iter()
            .map(|(k, _)| KeyState {
                scan_code: k.scan,
                code_point: if shift { k.shifted } else { k.plain },
                virtual_key: k.vk,
                is_dead_key: false,
            })
            .collect()
    }

    pub fn gamepad(&self) -> GamepadState {
        self.pad
    }
}

/// How far a stick or trigger goes before it counts as a direction or a press in UI navigation.
const UI_THRESHOLD: f32 = 0.5;

/// A gamepad state as the UI navigation an Xbox controller gives: menu and view, A to accept, B to
/// cancel, X and Y and the stick clicks as the four contexts, the d-pad and left stick as
/// directions, the shoulders and triggers as pages, the right stick as scrolling.
pub fn ui_navigation(pad: &GamepadState) -> u32 {
    let mut out = 0;
    let pairs = [
        (buttons::MENU, ui::MENU),
        (buttons::VIEW, ui::VIEW),
        (buttons::A, ui::ACCEPT),
        (buttons::B, ui::CANCEL),
        (buttons::X, ui::CONTEXT1),
        (buttons::Y, ui::CONTEXT2),
        (buttons::LEFT_THUMBSTICK, ui::CONTEXT3),
        (buttons::RIGHT_THUMBSTICK, ui::CONTEXT4),
        (buttons::DPAD_UP, ui::UP),
        (buttons::DPAD_DOWN, ui::DOWN),
        (buttons::DPAD_LEFT, ui::LEFT),
        (buttons::DPAD_RIGHT, ui::RIGHT),
        (buttons::LEFT_SHOULDER, ui::PAGE_LEFT),
        (buttons::RIGHT_SHOULDER, ui::PAGE_RIGHT),
    ];
    for (b, u) in pairs {
        if pad.buttons & b != 0 {
            out |= u;
        }
    }
    let past = |v: f32, bit: u32| if v >= UI_THRESHOLD { bit } else { 0 };
    out |= past(pad.left_trigger, ui::PAGE_UP) | past(pad.right_trigger, ui::PAGE_DOWN);
    out |= past(pad.left_thumbstick_y, ui::UP) | past(-pad.left_thumbstick_y, ui::DOWN);
    out |= past(-pad.left_thumbstick_x, ui::LEFT) | past(pad.left_thumbstick_x, ui::RIGHT);
    out |= past(pad.right_thumbstick_y, ui::SCROLL_UP) | past(-pad.right_thumbstick_y, ui::SCROLL_DOWN);
    out |= past(-pad.right_thumbstick_x, ui::SCROLL_LEFT) | past(pad.right_thumbstick_x, ui::SCROLL_RIGHT);
    out
}

/// Where the script is, for the log and the overlay.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Status {
    pub source: String,
    pub fired: usize,
    pub steps: usize,
    pub inputs: u64,
    pub next: Option<String>,
    pub last: Option<String>,
    pub done: bool,
}

static STATUS: std::sync::Mutex<Option<Status>> = std::sync::Mutex::new(None);

/// The script's state, once one is playing.
pub fn status() -> Option<Status> {
    STATUS.lock().unwrap_or_else(|e| e.into_inner()).clone()
}

#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn set_status(status: Status) {
    *STATUS.lock().unwrap_or_else(|e| e.into_inner()) = Some(status);
}

#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn update_status(f: impl FnOnce(&mut Status)) {
    if let Some(s) = STATUS.lock().unwrap_or_else(|e| e.into_inner()).as_mut() {
        f(s);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(s: f64) -> Now {
        Now { elapsed: Duration::from_secs_f64(s), ..Now::default() }
    }

    fn names(fired: &[Fired]) -> Vec<String> {
        fired.iter().map(|f| f.input.to_string()).collect()
    }

    #[test]
    fn steps_read_their_conditions_and_input() {
        let s = parse("# menus\n60s key F\n62.5s key Shift hold 0.2\n\n70s pad A  # confirm\n75s pad dpad_down\n80s text \"aB #\"\npresent 900 frame 12 +1.5s pad left_stick -1 0.5 hold 2\n90s\n").unwrap();
        assert_eq!(s.steps.len(), 7);
        assert_eq!((s.steps[0].line, s.steps[0].at), (2, Duration::from_secs(60)));
        assert_eq!(s.steps[0].action, Some(Action::Key { key: find_key("f").unwrap(), hold: HOLD }));
        assert_eq!(s.steps[1].action, Some(Action::Key { key: find_key("shift").unwrap(), hold: Duration::from_millis(200) }));
        assert_eq!(s.steps[2].action, Some(Action::Pad { control: Control::Button(buttons::A), hold: HOLD }));
        assert_eq!(s.steps[3].action, Some(Action::Pad { control: Control::Button(buttons::DPAD_DOWN), hold: HOLD }));
        let Some(Action::Text { keys, hold }) = &s.steps[4].action else { panic!("text") };
        let typed: Vec<(&str, bool)> = keys.iter().map(|(k, s)| (k.name, *s)).collect();
        assert_eq!(
            (typed, *hold),
            (vec![("A", false), ("B", true), ("Space", false), ("3", true)], TYPE_HOLD),
            "a # inside quotes is typed"
        );
        let s5 = &s.steps[5];
        assert_eq!((s5.present, s5.frame, s5.after, s5.at), (900, 12, Duration::from_millis(1500), Duration::ZERO));
        assert_eq!(s5.action, Some(Action::Pad { control: Control::LeftStick(-1.0, 0.5), hold: Duration::from_secs(2) }));
        assert_eq!((s.steps[6].at, s.steps[6].action.clone()), (Duration::from_secs(90), None));
        assert_eq!(s.uses(), (true, true));
    }

    #[test]
    fn errors_name_the_line_and_the_problem() {
        let err = |t: &str| parse(t).unwrap_err();
        assert_eq!(err(""), "no steps");
        assert!(err("1s key F\n2s key Fx").starts_with("line 2: unknown key Fx"), "{}", err("1s key F\n2s key Fx"));
        assert!(err("key F").contains("a step starts with when"));
        assert!(err("1s pad Q").contains("unknown pad control q"));
        assert!(err("1s pad left_stick 2 0").contains("from -1 to 1"));
        assert!(err("1s key F hold 0").contains("above 0"));
        assert!(err("1s text \"abc").contains("unclosed quote"));
        assert!(err("1s text \"\u{e9}\"").contains("no key types"));
        assert!(err("1s jump").contains("unknown input jump"));
        assert!(err("present x key F").contains("present takes a count"));
        assert!(err("1s key F G").contains("key takes one key name"));
    }

    #[test]
    fn a_press_is_released_after_its_hold_and_the_next_step_waits_for_it() {
        let mut p = Player::new(parse("1s key F hold 0.5\n+1s pad A\n").unwrap());
        assert!(p.poll(at(0.9)).is_empty());
        assert_eq!(p.wake(), Some(Duration::from_secs(1)));
        assert_eq!(names(&p.poll(at(1.0))), ["key F down"]);
        assert_eq!(p.wake(), Some(Duration::from_millis(1500)));
        assert_eq!(names(&p.poll(at(1.6))), ["key F up"]);
        assert_eq!(p.wake(), Some(Duration::from_millis(2600)), "+1s counts from the release as given");
        assert!(p.poll(at(2.5)).is_empty());
        let fired = p.poll(at(2.6));
        assert_eq!((names(&fired), fired[0].line), (vec!["pad A down".to_string()], 2));
        assert_eq!(names(&p.poll(at(10.0))), ["pad A up"]);
        assert!(p.done() && p.wake().is_none());
    }

    #[test]
    fn a_late_poll_gives_one_change_and_the_next_press_waits_out_the_gap() {
        let mut p = Player::new(parse("1s key A\n1.1s key B\n").unwrap());
        assert_eq!(names(&p.poll(at(5.0))), ["key A down"], "a late press is still held for its whole hold");
        assert_eq!(names(&p.poll(at(5.2))), ["key A up"], "one change a poll: the release is a reading of its own");
        assert!(p.poll(at(5.3)).is_empty(), "B was due long ago, and waits the gap after the release");
        assert_eq!(names(&p.poll(at(5.4))), ["key B down"]);
        assert_eq!(names(&p.poll(at(5.6))), ["key B up"]);
        assert!(p.done());
    }

    #[test]
    fn the_same_button_twice_is_two_presses_with_a_release_between() {
        let mut p = Player::new(parse("1s pad A\n1.1s pad A\n+0s pad A").unwrap());
        let mut held = Held::default();
        let mut changes = Vec::new();
        for ms in (0..4000).step_by(10) {
            let fired = p.poll(at(ms as f64 / 1000.0));
            for f in &fired {
                held.apply(f.input);
            }
            if !fired.is_empty() {
                changes.push((ms, held.gamepad().buttons));
            }
        }
        let a = buttons::A;
        assert_eq!(changes, [(1000, a), (1200, 0), (1400, a), (1600, 0), (1800, a), (2000, 0)]);
    }

    #[test]
    fn once_frames_show_each_change_waits_for_two_of_them() {
        let mut p = Player::new(parse("0s pad A hold 0.1\n").unwrap());
        let frames = |s: f64, frames| Now { elapsed: Duration::from_secs_f64(s), frames, presents: 0 };
        assert_eq!(names(&p.poll(frames(0.0, 5))), ["pad A down"]);
        assert!(p.poll(frames(0.2, 6)).is_empty(), "one frame since the press: the title may not have read it");
        assert_eq!(names(&p.poll(frames(0.25, 7))), ["pad A up"]);
        let mut p = Player::new(parse("0s pad A hold 0.1\n").unwrap());
        p.poll(frames(0.0, 5));
        assert!(p.poll(frames(0.9, 5)).is_empty());
        assert_eq!(names(&p.poll(frames(1.0, 5))), ["pad A up"], "never stuck while no frames come");
    }

    #[test]
    fn frame_and_present_waits_hold_with_the_clock() {
        let mut p = Player::new(parse("present 3 frame 2 key Enter\n").unwrap());
        assert_eq!(p.wake(), None, "a count wait isn't on the clock");
        assert!(p.poll(Now { elapsed: Duration::from_secs(9), frames: 5, presents: 2 }).is_empty());
        assert!(p.poll(Now { elapsed: Duration::from_secs(9), frames: 1, presents: 3 }).is_empty());
        assert_eq!(names(&p.poll(Now { elapsed: Duration::from_secs(9), frames: 2, presents: 3 })), ["key Enter down"]);
        assert_eq!(p.progress(), (1, 1));
    }

    #[test]
    fn text_types_each_character_with_shift_where_it_needs_it() {
        let mut p = Player::new(parse("0s text \"aB\"").unwrap());
        let mut held = Held::default();
        let mut seen = Vec::new();
        for ms in (0..=500).step_by(50) {
            for f in p.poll(at(ms as f64 / 1000.0)) {
                held.apply(f.input);
                seen.push(format!("{ms} {}", f.input));
                if f.input == Input::KeyDown(find_key("B").unwrap()) {
                    let keys = held.key_states();
                    assert_eq!(keys.iter().map(|k| k.code_point).collect::<Vec<_>>(), [0, 'B' as u32], "Shift first, then B as a capital");
                }
            }
        }
        assert_eq!(seen, ["0 key A down", "100 key A up", "200 key Shift down", "200 key B down", "300 key B up", "300 key Shift up"]);
        assert!(held.key_states().is_empty() && p.done());
    }

    #[test]
    fn held_state_is_what_a_reading_lists() {
        let mut h = Held::default();
        let f = find_key("F").unwrap();
        h.apply(Input::KeyDown(f));
        h.apply(Input::KeyDown(f));
        h.apply(Input::KeyUp(f));
        assert_eq!(h.key_states(), [KeyState { scan_code: 0x21, code_point: 'f' as u32, virtual_key: b'F', is_dead_key: false }]);
        h.apply(Input::KeyUp(f));
        assert!(h.key_states().is_empty());
        assert_eq!(find_key("up").unwrap().scan, 0xE048, "extended keys carry 0xE000");
        h.apply(Input::PadDown(Control::Button(buttons::A)));
        h.apply(Input::PadDown(Control::RightTrigger));
        h.apply(Input::PadDown(Control::LeftStick(0.0, -1.0)));
        let g = h.gamepad();
        assert_eq!((g.buttons, g.right_trigger, g.left_thumbstick_y), (buttons::A, 1.0, -1.0));
        h.apply(Input::PadUp(Control::Button(buttons::A)));
        h.apply(Input::PadUp(Control::LeftStick(0.0, -1.0)));
        assert_eq!((h.gamepad().buttons, h.gamepad().left_thumbstick_y), (0, 0.0));
    }

    #[test]
    fn the_pad_gives_ui_navigation_as_a_controller_does() {
        let pad = |buttons, lx, ly, rt| GamepadState {
            buttons,
            left_thumbstick_x: lx,
            left_thumbstick_y: ly,
            right_trigger: rt,
            ..GamepadState::default()
        };
        assert_eq!(ui_navigation(&pad(buttons::A | buttons::DPAD_DOWN, 0.0, 0.0, 0.0)), ui::ACCEPT | ui::DOWN);
        assert_eq!(ui_navigation(&pad(buttons::B | buttons::MENU, 0.0, 0.0, 0.0)), ui::CANCEL | ui::MENU);
        assert_eq!(ui_navigation(&pad(0, -1.0, 0.3, 1.0)), ui::LEFT | ui::PAGE_DOWN, "past half way counts, under doesn't");
        assert_eq!(ui_navigation(&GamepadState::default()), 0);
    }

    #[test]
    fn every_key_has_one_name_and_shift_is_where_text_finds_it() {
        assert_eq!(KEYS[SHIFT].name, "Shift");
        let mut names: Vec<String> = KEYS.iter().map(|k| k.name.to_ascii_lowercase()).collect();
        names.sort();
        names.dedup();
        assert_eq!(names.len(), KEYS.len());
        assert_eq!(find_key("ESC").unwrap().name, "Escape");
        assert_eq!(typing('\n').unwrap().0.name, "Enter");
    }
}
