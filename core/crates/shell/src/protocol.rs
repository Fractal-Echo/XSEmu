//! docs/launcher-protocol.md: one JSON object per line. Launcher lines have `cmd`, Core lines
//! have `ev`. Unknown fields and messages are ignored on both sides, so v2's settings messages
//! never confuse a v1 launcher.

use serde_json::{Value, json};

pub const PROTO: u32 = 2;

#[derive(Clone, Debug, PartialEq)]
pub enum Command {
    Pause,
    Resume,
    Stop,
    /// `None` toggles.
    Overlay(Option<bool>),
    Focus,
    /// v2: set one setting.
    Set {
        id: String,
        value: Value,
    },
    /// v2: send the schema and values again.
    Settings,
    Unknown(String),
}

pub fn parse(line: &str) -> Result<Command, String> {
    let v: Value = serde_json::from_str(line).map_err(|e| e.to_string())?;
    let cmd = v.get("cmd").and_then(Value::as_str).ok_or("no cmd")?;
    Ok(match cmd {
        "pause" => Command::Pause,
        "resume" => Command::Resume,
        "stop" => Command::Stop,
        "overlay" => Command::Overlay(v.get("on").and_then(Value::as_bool)),
        "focus" => Command::Focus,
        "set" => Command::Set {
            id: v.get("id").and_then(Value::as_str).ok_or("set without id")?.to_owned(),
            value: v.get("value").cloned().ok_or("set without value")?,
        },
        "settings" => Command::Settings,
        other => Command::Unknown(other.to_owned()),
    })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum State {
    Booting,
    Running,
    Paused,
    Stopping,
}

impl State {
    pub fn label(self) -> &'static str {
        match self {
            State::Booting => "booting",
            State::Running => "running",
            State::Paused => "paused",
            State::Stopping => "stopping",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExitReason {
    Stopped,
    TitleExit,
    Crash,
    DeviceRemoved,
    Error,
}

impl ExitReason {
    pub fn label(self) -> &'static str {
        match self {
            ExitReason::Stopped => "stopped",
            ExitReason::TitleExit => "title_exit",
            ExitReason::Crash => "crash",
            ExitReason::DeviceRemoved => "device_removed",
            ExitReason::Error => "error",
        }
    }
}

/// The once-a-second line. Fields the Core can't measure are left out, never invented.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Stats {
    pub fps: f32,
    pub frame_ms: f32,
    pub worst_ms: f32,
    pub stalls: usize,
    pub ram_free_mb: Option<u64>,
    pub vram_used_mb: Option<u64>,
    pub vram_budget_mb: Option<u64>,
}

fn line(v: Value) -> String {
    let mut s = v.to_string();
    s.push('\n');
    s
}

pub fn hello(pid: u32, version: &str, title: &str, device_type: &str, hwnd: Option<isize>) -> String {
    let mut v = json!({"ev": "hello", "proto": PROTO, "pid": pid, "version": version, "title": title, "device_type": device_type});
    if let (Some(h), Some(o)) = (hwnd, v.as_object_mut()) {
        o.insert("hwnd".into(), Value::String(format!("{:x}", h as usize)));
    }
    line(v)
}

pub fn state(s: State) -> String {
    line(json!({"ev": "state", "state": s.label()}))
}

pub fn stats(s: &Stats) -> String {
    let mut v = json!({
        "ev": "stats",
        "fps": round1(s.fps),
        "frame_ms": round1(s.frame_ms),
        "worst_ms": round1(s.worst_ms),
        "stalls": s.stalls,
    });
    if let Some(o) = v.as_object_mut() {
        for (k, x) in [("ram_free_mb", s.ram_free_mb), ("vram_used_mb", s.vram_used_mb), ("vram_budget_mb", s.vram_budget_mb)] {
            if let Some(x) = x {
                o.insert(k.into(), json!(x));
            }
        }
    }
    line(v)
}

fn round1(x: f32) -> f64 {
    (f64::from(x) * 10.0).round() / 10.0
}

pub fn key(name: &str) -> String {
    line(json!({"ev": "key", "key": name}))
}

pub fn exit(code: i32, reason: ExitReason, message: &str) -> String {
    line(json!({"ev": "exit", "code": code, "reason": reason.label(), "message": message}))
}

/// v2: the schema and every value, sent on connect and on `{"cmd":"settings"}`.
pub fn settings(schema: Value, values: Value) -> String {
    line(json!({"ev": "settings", "schema": schema, "values": values}))
}

/// v2: one value changed, with who changed it. The launcher saves it in the game's profile.
pub fn setting(id: &str, value: Value, source: &str) -> String {
    line(json!({"ev": "setting", "id": id, "value": value, "source": source}))
}

/// v2: a `set` the Core refused.
pub fn setting_error(id: &str, message: &str) -> String {
    line(json!({"ev": "setting_error", "id": id, "message": message}))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn v1_commands_parse() {
        assert_eq!(parse(r#"{"cmd":"pause"}"#), Ok(Command::Pause));
        assert_eq!(parse(r#"{"cmd":"overlay","on":true}"#), Ok(Command::Overlay(Some(true))));
        assert_eq!(parse(r#"{"cmd":"overlay"}"#), Ok(Command::Overlay(None)));
        assert_eq!(parse(r#"{"cmd":"focus","extra":1}"#), Ok(Command::Focus));
        assert_eq!(parse(r#"{"cmd":"later"}"#), Ok(Command::Unknown("later".into())));
        assert!(parse("not json").is_err());
        assert!(parse(r#"{"ev":"hello"}"#).is_err());
    }

    #[test]
    fn v2_set_carries_any_json_value() {
        assert_eq!(
            parse(r#"{"cmd":"set","id":"present.vsync","value":false}"#),
            Ok(Command::Set { id: "present.vsync".into(), value: json!(false) })
        );
        assert!(parse(r#"{"cmd":"set","value":1}"#).is_err());
    }

    #[test]
    fn lines_are_single_json_objects() {
        let h = hello(42, "0.1.0", "harness", "lockhart", Some(0x1a2b));
        assert!(h.ends_with('\n') && h.matches('\n').count() == 1);
        let v: Value = serde_json::from_str(&h).unwrap();
        assert_eq!(v["hwnd"], "1a2b");
        assert_eq!(v["proto"], 2);
        let s: Value =
            serde_json::from_str(&stats(&Stats { fps: 59.94, frame_ms: 16.68, ram_free_mb: Some(9000), ..Stats::default() })).unwrap();
        assert_eq!(s["fps"], 59.9);
        assert_eq!(s["ram_free_mb"], 9000);
        assert!(s.get("vram_used_mb").is_none(), "unmeasured fields are left out");
        let e: Value = serde_json::from_str(&exit(0, ExitReason::Stopped, "")).unwrap();
        assert_eq!(e["reason"], "stopped");
    }
}
