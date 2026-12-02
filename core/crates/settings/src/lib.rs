//! Live settings (docs/core/ARCHITECTURE.md, section 2.2).
//!
//! Each module declares its settings as [`Def`]s, and the binary builds one [`Store`] from all of
//! them. Hot paths read a value through a typed [`Key`], which costs one relaxed atomic load.
//! Writes come from the overlay or the launcher, are clamped to the setting's range, and are
//! queued as [`Change`]s so the shell can echo them to the launcher, which owns persistence.

use std::marker::PhantomData;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Kind {
    Bool { default: bool },
    Int { min: i64, max: i64, default: i64, unit: &'static str },
    Float { min: f64, max: f64, default: f64, unit: &'static str },
    Choice { options: &'static [&'static str], default: u32 },
}

/// When a change takes effect.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Apply {
    /// From the next frame.
    Live,
    /// When the title next starts: the title reads it once, at boot.
    Restart,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Def {
    pub id: &'static str,
    pub group: &'static str,
    pub label: &'static str,
    pub help: &'static str,
    pub kind: Kind,
    pub apply: Apply,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Value {
    Bool(bool),
    Int(i64),
    Float(f64),
    Choice(u32),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Source {
    Overlay,
    Launcher,
    File,
}

impl Source {
    pub fn label(self) -> &'static str {
        match self {
            Source::Overlay => "overlay",
            Source::Launcher => "launcher",
            Source::File => "file",
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Change {
    pub id: &'static str,
    pub value: Value,
    pub source: Source,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Error {
    DuplicateId(&'static str),
    BadDefault(&'static str),
    UnknownId(String),
    WrongType { id: &'static str },
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Error::DuplicateId(id) => write!(f, "setting {id} is declared twice"),
            Error::BadDefault(id) => write!(f, "setting {id} has a default outside its range"),
            Error::UnknownId(id) => write!(f, "no setting is called {id}"),
            Error::WrongType { id } => write!(f, "wrong value type for setting {id}"),
        }
    }
}

impl std::error::Error for Error {}

impl Def {
    fn default_value(&self) -> Value {
        match self.kind {
            Kind::Bool { default } => Value::Bool(default),
            Kind::Int { default, .. } => Value::Int(default),
            Kind::Float { default, .. } => Value::Float(default),
            Kind::Choice { default, .. } => Value::Choice(default),
        }
    }

    /// The value this setting would hold: clamped into range, or an error for the wrong type.
    fn accept(&self, v: Value) -> Result<Value, Error> {
        match (self.kind, v) {
            (Kind::Bool { .. }, Value::Bool(b)) => Ok(Value::Bool(b)),
            (Kind::Int { min, max, .. }, Value::Int(i)) => Ok(Value::Int(i.clamp(min, max))),
            (Kind::Int { min, max, .. }, Value::Float(x)) if x.is_finite() => Ok(Value::Int((x.round() as i64).clamp(min, max))),
            (Kind::Float { min, max, .. }, Value::Float(x)) if x.is_finite() => Ok(Value::Float(x.clamp(min, max))),
            (Kind::Float { min, max, .. }, Value::Int(i)) => Ok(Value::Float((i as f64).clamp(min, max))),
            (Kind::Choice { options, .. }, Value::Choice(c)) if (c as usize) < options.len() => Ok(Value::Choice(c)),
            _ => Err(Error::WrongType { id: self.id }),
        }
    }

    fn encode(v: Value) -> u64 {
        match v {
            Value::Bool(b) => u64::from(b),
            Value::Int(i) => i as u64,
            Value::Float(x) => x.to_bits(),
            Value::Choice(c) => u64::from(c),
        }
    }

    fn decode(&self, bits: u64) -> Value {
        match self.kind {
            Kind::Bool { .. } => Value::Bool(bits != 0),
            Kind::Int { .. } => Value::Int(bits as i64),
            Kind::Float { .. } => Value::Float(f64::from_bits(bits)),
            Kind::Choice { .. } => Value::Choice(bits as u32),
        }
    }
}

/// A setting's type as hot paths read it.
pub trait Type: Copy {
    fn matches(kind: &Kind) -> bool;
    fn from_bits(bits: u64) -> Self;
}

impl Type for bool {
    fn matches(kind: &Kind) -> bool {
        matches!(kind, Kind::Bool { .. })
    }
    fn from_bits(bits: u64) -> bool {
        bits != 0
    }
}

impl Type for i64 {
    fn matches(kind: &Kind) -> bool {
        matches!(kind, Kind::Int { .. })
    }
    fn from_bits(bits: u64) -> i64 {
        bits as i64
    }
}

impl Type for f64 {
    fn matches(kind: &Kind) -> bool {
        matches!(kind, Kind::Float { .. })
    }
    fn from_bits(bits: u64) -> f64 {
        f64::from_bits(bits)
    }
}

/// A choice, as the index of its option.
impl Type for u32 {
    fn matches(kind: &Kind) -> bool {
        matches!(kind, Kind::Choice { .. })
    }
    fn from_bits(bits: u64) -> u32 {
        bits as u32
    }
}

/// A typed handle to one setting, checked once when it's made.
pub struct Key<T> {
    index: usize,
    _t: PhantomData<fn() -> T>,
}

impl<T> Clone for Key<T> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<T> Copy for Key<T> {}

impl<T> std::fmt::Debug for Key<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Key({})", self.index)
    }
}

pub struct Store {
    defs: Vec<Def>,
    cells: Vec<AtomicU64>,
    changes: Mutex<Vec<Change>>,
    generation: AtomicU64,
}

impl Store {
    pub fn new(defs: Vec<Def>) -> Result<Store, Error> {
        for (i, d) in defs.iter().enumerate() {
            if defs[..i].iter().any(|e| e.id == d.id) {
                return Err(Error::DuplicateId(d.id));
            }
            if d.accept(d.default_value()) != Ok(d.default_value()) {
                return Err(Error::BadDefault(d.id));
            }
        }
        let cells = defs.iter().map(|d| AtomicU64::new(Def::encode(d.default_value()))).collect();
        Ok(Store { defs, cells, changes: Mutex::new(Vec::new()), generation: AtomicU64::new(0) })
    }

    pub fn defs(&self) -> &[Def] {
        &self.defs
    }

    pub fn index(&self, id: &str) -> Option<usize> {
        self.defs.iter().position(|d| d.id == id)
    }

    pub fn key<T: Type>(&self, id: &str) -> Result<Key<T>, Error> {
        let index = self.index(id).ok_or_else(|| Error::UnknownId(id.to_owned()))?;
        if !T::matches(&self.defs[index].kind) {
            return Err(Error::WrongType { id: self.defs[index].id });
        }
        Ok(Key { index, _t: PhantomData })
    }

    pub fn get<T: Type>(&self, key: Key<T>) -> T {
        T::from_bits(self.cells[key.index].load(Ordering::Relaxed))
    }

    pub fn value(&self, index: usize) -> Value {
        self.defs[index].decode(self.cells[index].load(Ordering::Relaxed))
    }

    /// Bumped on every change, so a reader can notice a change without diffing values.
    pub fn generation(&self) -> u64 {
        self.generation.load(Ordering::Relaxed)
    }

    /// Sets a value and returns what was applied (clamped into range).
    pub fn set(&self, id: &str, value: Value, source: Source) -> Result<Value, Error> {
        let index = self.index(id).ok_or_else(|| Error::UnknownId(id.to_owned()))?;
        self.set_index(index, value, source)
    }

    pub fn set_index(&self, index: usize, value: Value, source: Source) -> Result<Value, Error> {
        let def = &self.defs[index];
        let applied = def.accept(value)?;
        let previous = self.cells[index].swap(Def::encode(applied), Ordering::Relaxed);
        if previous != Def::encode(applied) {
            self.generation.fetch_add(1, Ordering::Relaxed);
            self.changes.lock().unwrap_or_else(|e| e.into_inner()).push(Change { id: def.id, value: applied, source });
        }
        Ok(applied)
    }

    /// The changes since the last call, oldest first.
    pub fn take_changes(&self) -> Vec<Change> {
        std::mem::take(&mut *self.changes.lock().unwrap_or_else(|e| e.into_inner()))
    }

    pub fn set_json(&self, id: &str, value: &serde_json::Value, source: Source) -> Result<Value, Error> {
        let index = self.index(id).ok_or_else(|| Error::UnknownId(id.to_owned()))?;
        let v = from_json(&self.defs[index], value)?;
        self.set_index(index, v, source)
    }

    pub fn value_json(&self, index: usize) -> serde_json::Value {
        to_json(&self.defs[index], self.value(index))
    }

    /// Every value, by id, in the launcher's form.
    pub fn values_json(&self) -> serde_json::Value {
        serde_json::Value::Object(self.defs.iter().enumerate().map(|(i, d)| (d.id.to_owned(), self.value_json(i))).collect())
    }

    pub fn schema_json(&self) -> serde_json::Value {
        use serde_json::json;
        serde_json::Value::Array(
            self.defs
                .iter()
                .map(|d| {
                    let mut o = json!({
                        "id": d.id, "group": d.group, "label": d.label, "help": d.help,
                        "apply": match d.apply { Apply::Live => "live", Apply::Restart => "restart" },
                        "default": to_json(d, d.default_value()),
                    });
                    let extra = match d.kind {
                        Kind::Bool { .. } => json!({"type": "bool"}),
                        Kind::Int { min, max, unit, .. } => json!({"type": "int", "min": min, "max": max, "unit": unit}),
                        Kind::Float { min, max, unit, .. } => json!({"type": "float", "min": min, "max": max, "unit": unit}),
                        Kind::Choice { options, .. } => json!({"type": "choice", "options": options}),
                    };
                    if let (Some(o), serde_json::Value::Object(e)) = (o.as_object_mut(), extra) {
                        o.extend(e);
                    }
                    o
                })
                .collect(),
        )
    }

    /// Applies a TOML profile (`[gpu] raytracing = false` or `"gpu.raytracing" = false`). Returns a
    /// line per entry it couldn't use; a bad entry never stops the rest.
    pub fn load_toml(&self, text: &str) -> Vec<String> {
        let table: toml::Table = match text.parse() {
            Ok(t) => t,
            Err(e) => return vec![format!("settings file: {e}")],
        };
        let mut flat = Vec::new();
        flatten("", &toml::Value::Table(table), &mut flat);
        let mut problems = Vec::new();
        for (id, v) in flat {
            let json = match v {
                toml::Value::Boolean(b) => serde_json::Value::Bool(b),
                toml::Value::Integer(i) => serde_json::Value::from(i),
                toml::Value::Float(x) => serde_json::Value::from(x),
                toml::Value::String(s) => serde_json::Value::String(s),
                _ => {
                    problems.push(format!("{id}: unsupported value"));
                    continue;
                }
            };
            if let Err(e) = self.set_json(&id, &json, Source::File) {
                problems.push(e.to_string());
            }
        }
        self.take_changes();
        problems
    }
}

fn flatten(prefix: &str, v: &toml::Value, out: &mut Vec<(String, toml::Value)>) {
    match v {
        toml::Value::Table(t) => {
            for (k, v) in t {
                let id = if prefix.is_empty() { k.clone() } else { format!("{prefix}.{k}") };
                flatten(&id, v, out);
            }
        }
        other => out.push((prefix.to_owned(), other.clone())),
    }
}

fn to_json(def: &Def, v: Value) -> serde_json::Value {
    match (def.kind, v) {
        (Kind::Choice { options, .. }, Value::Choice(c)) => serde_json::Value::from(options.get(c as usize).copied().unwrap_or("")),
        (_, Value::Bool(b)) => serde_json::Value::Bool(b),
        (_, Value::Int(i)) => serde_json::Value::from(i),
        (_, Value::Float(x)) => serde_json::Value::from(x),
        (_, Value::Choice(c)) => serde_json::Value::from(c),
    }
}

fn from_json(def: &Def, v: &serde_json::Value) -> Result<Value, Error> {
    let wrong = Error::WrongType { id: def.id };
    match (def.kind, v) {
        (Kind::Bool { .. }, serde_json::Value::Bool(b)) => Ok(Value::Bool(*b)),
        (Kind::Choice { options, .. }, serde_json::Value::String(s)) => {
            options.iter().position(|o| o == s).map(|i| Value::Choice(i as u32)).ok_or(wrong)
        }
        (Kind::Int { .. } | Kind::Float { .. }, serde_json::Value::Number(n)) => {
            if let Some(i) = n.as_i64() {
                Ok(Value::Int(i))
            } else {
                n.as_f64().map(Value::Float).ok_or(wrong)
            }
        }
        _ => Err(wrong),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const DEFS: &[Def] = &[
        Def {
            id: "gpu.raytracing",
            group: "GPU",
            label: "Ray tracing",
            help: "",
            kind: Kind::Bool { default: false },
            apply: Apply::Restart,
        },
        Def {
            id: "present.frame_cap",
            group: "Present",
            label: "Frame cap",
            help: "",
            kind: Kind::Int { min: 0, max: 240, default: 0, unit: "fps" },
            apply: Apply::Live,
        },
        Def {
            id: "overlay.scale",
            group: "Overlay",
            label: "Scale",
            help: "",
            kind: Kind::Float { min: 0.5, max: 2.0, default: 1.0, unit: "x" },
            apply: Apply::Live,
        },
        Def {
            id: "overlay.corner",
            group: "Overlay",
            label: "Corner",
            help: "",
            kind: Kind::Choice { options: &["left", "right"], default: 0 },
            apply: Apply::Live,
        },
    ];

    fn store() -> Store {
        Store::new(DEFS.to_vec()).unwrap()
    }

    #[test]
    fn keys_are_typed_and_read_defaults() {
        let s = store();
        let rt: Key<bool> = s.key("gpu.raytracing").unwrap();
        assert!(!s.get(rt));
        assert_eq!(s.key::<i64>("gpu.raytracing").unwrap_err(), Error::WrongType { id: "gpu.raytracing" });
        assert!(matches!(s.key::<bool>("nope"), Err(Error::UnknownId(_))));
        assert_eq!(s.get(s.key::<f64>("overlay.scale").unwrap()), 1.0);
    }

    #[test]
    fn sets_clamp_queue_one_change_and_bump_the_generation() {
        let s = store();
        let cap: Key<i64> = s.key("present.frame_cap").unwrap();
        assert_eq!(s.set("present.frame_cap", Value::Int(1000), Source::Overlay), Ok(Value::Int(240)));
        assert_eq!(s.get(cap), 240);
        assert_eq!(s.generation(), 1);
        s.set("present.frame_cap", Value::Int(240), Source::Launcher).unwrap();
        assert_eq!(s.generation(), 1, "an unchanged value isn't a change");
        assert_eq!(s.take_changes(), vec![Change { id: "present.frame_cap", value: Value::Int(240), source: Source::Overlay }]);
        assert!(s.take_changes().is_empty());
        assert!(s.set("present.frame_cap", Value::Bool(true), Source::Overlay).is_err());
    }

    #[test]
    fn the_schema_rejects_duplicates_and_bad_defaults() {
        let mut d = DEFS.to_vec();
        d.push(DEFS[0]);
        assert_eq!(Store::new(d).err(), Some(Error::DuplicateId("gpu.raytracing")));
        let bad = Def { kind: Kind::Int { min: 0, max: 10, default: 11, unit: "" }, ..DEFS[1] };
        assert_eq!(Store::new(vec![bad]).err(), Some(Error::BadDefault("present.frame_cap")));
    }

    #[test]
    fn json_round_trips_choices_by_name() {
        let s = store();
        s.set_json("overlay.corner", &serde_json::json!("right"), Source::Launcher).unwrap();
        assert_eq!(s.values_json()["overlay.corner"], "right");
        assert!(s.set_json("overlay.corner", &serde_json::json!("middle"), Source::Launcher).is_err());
        s.set_json("overlay.scale", &serde_json::json!(2), Source::Launcher).unwrap();
        assert_eq!(s.values_json()["overlay.scale"], 2.0);
        let schema = s.schema_json();
        assert_eq!(schema[1]["type"], "int");
        assert_eq!(schema[0]["apply"], "restart");
        assert_eq!(schema[3]["options"][1], "right");
    }

    #[test]
    fn a_toml_profile_applies_known_entries_and_reports_the_rest() {
        let s = store();
        let problems = s.load_toml("[gpu]\nraytracing = true\n[present]\nframe_cap = 60\nbogus = 1\n");
        assert_eq!(problems, vec!["no setting is called present.bogus".to_owned()]);
        assert!(s.get(s.key::<bool>("gpu.raytracing").unwrap()));
        assert_eq!(s.get(s.key::<i64>("present.frame_cap").unwrap()), 60);
        assert!(s.take_changes().is_empty(), "a profile loaded at start isn't echoed");
    }
}
