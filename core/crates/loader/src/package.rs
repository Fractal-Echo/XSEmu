//! The title package: the folder that holds `MicrosoftGame.config`, what that file says about the
//! title, and which of its executables to start. The reading follows the launcher's
//! (`launcher/src/core/GameManifest.cpp`, `Library.cpp`), so both agree on what a game folder is:
//! UTF-8 or UTF-16 with a byte-order mark, comments ignored, attributes read by tag and name, and
//! the first listed executable that exists is the one to start.

use std::fmt;
use std::path::{Component, Path, PathBuf};

pub const CONFIG: &str = "MicrosoftGame.config";

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PackageError {
    NoConfig(PathBuf),
    Unreadable(PathBuf, String),
    NotText,
    NoExecutable,
    /// An executable named in the config is outside the package folder (`..`, a drive or root).
    OutsidePackage(String),
    Missing(Vec<String>),
}

impl fmt::Display for PackageError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            PackageError::NoConfig(dir) => write!(f, "{} has no {CONFIG}", dir.display()),
            PackageError::Unreadable(p, e) => write!(f, "can't read {}: {e}", p.display()),
            PackageError::NotText => write!(f, "{CONFIG} isn't UTF-8 or UTF-16 text"),
            PackageError::NoExecutable => write!(f, "{CONFIG} names no executable"),
            PackageError::OutsidePackage(name) => write!(f, "{CONFIG} names {name}, which is outside the game folder"),
            PackageError::Missing(names) => write!(f, "{CONFIG} names {}, but there is no such file in the game folder", names.join(", ")),
        }
    }
}

impl std::error::Error for PackageError {}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Package {
    pub folder: PathBuf,
    pub identity: String,
    pub version: String,
    pub display_name: String,
    /// The title id (`<TitleId>`), upper-case hex, or empty when the config names none.
    pub title_id: String,
    /// Every executable the config lists, as written there.
    pub executables: Vec<String>,
    /// The one to start: the first listed that exists.
    pub exe: PathBuf,
    /// Whether the config asks the Series S and the Series X for Advanced title memory (`XboxLockhartTitleMemory`,
    /// `XboxAnacondaTitleMemory`), not the default Standard.
    pub advanced_memory: [bool; 2],
}

impl Package {
    /// The name of the title's own folders in the sandbox (its saves, its pipeline record): its title id, else its
    /// identity's name; none when that isn't a plain file name.
    pub fn folder_id(&self) -> Option<&str> {
        let id = if self.title_id.is_empty() { &self.identity } else { &self.title_id };
        (!id.is_empty() && !id.starts_with('.') && id.chars().all(|c| c.is_ascii_alphanumeric() || "._-".contains(c))).then_some(id)
    }

    pub fn open(folder: &Path) -> Result<Package, PackageError> {
        let config = find_config(folder)?;
        let raw = std::fs::read(&config).map_err(|e| PackageError::Unreadable(config.clone(), e.to_string()))?;
        let xml = decode(&raw).ok_or(PackageError::NotText)?;
        let executables = attrs(&xml, "Executable", "Name");
        if executables.is_empty() {
            return Err(PackageError::NoExecutable);
        }
        let mut exe = None;
        for name in &executables {
            let path = folder.join(inside(name)?);
            if exe.is_none() && path.is_file() {
                exe = Some(path);
            }
        }
        let exe = exe.ok_or_else(|| PackageError::Missing(executables.clone()))?;
        let first = |tag, attr| attrs(&xml, tag, attr).into_iter().next().unwrap_or_default().trim().to_owned();
        Ok(Package {
            folder: folder.to_owned(),
            identity: first("Identity", "Name"),
            version: first("Identity", "Version"),
            display_name: first("ShellVisuals", "DefaultDisplayName"),
            title_id: text(&xml, "TitleId").map(|t| t.trim().to_ascii_uppercase()).unwrap_or_default(),
            executables,
            exe,
            advanced_memory: ["XboxLockhartTitleMemory", "XboxAnacondaTitleMemory"]
                .map(|tag| text(&xml, tag).is_some_and(|m| m.trim().eq_ignore_ascii_case("Advanced"))),
        })
    }
}

fn find_config(folder: &Path) -> Result<PathBuf, PackageError> {
    let entries = std::fs::read_dir(folder).map_err(|e| PackageError::Unreadable(folder.to_owned(), e.to_string()))?;
    entries
        .filter_map(Result::ok)
        .find(|e| e.file_name().to_str().is_some_and(|n| n.eq_ignore_ascii_case(CONFIG)) && e.path().is_file())
        .map(|e| e.path())
        .ok_or_else(|| PackageError::NoConfig(folder.to_owned()))
}

/// The config's name for a file, as a path relative to the package folder. Backslashes are
/// separators, as on the console.
fn inside(name: &str) -> Result<PathBuf, PackageError> {
    let rel = PathBuf::from(name.replace('\\', "/"));
    let plain = rel.components().all(|c| matches!(c, Component::Normal(_) | Component::CurDir));
    if !plain || name.contains(':') || rel.as_os_str().is_empty() {
        return Err(PackageError::OutsidePackage(name.to_owned()));
    }
    Ok(rel)
}

/// The config as text: UTF-16 (either order) with a byte-order mark, else UTF-8, comments removed.
pub fn decode(raw: &[u8]) -> Option<String> {
    let text = match raw {
        [0xff, 0xfe, body @ ..] | [0xfe, 0xff, body @ ..] => {
            if body.len() % 2 != 0 {
                return None;
            }
            let le = raw[0] == 0xff;
            let units = body.as_chunks::<2>().0.iter().map(|&c| if le { u16::from_le_bytes(c) } else { u16::from_be_bytes(c) });
            char::decode_utf16(units).collect::<Result<String, _>>().ok()?
        }
        _ => std::str::from_utf8(raw.strip_prefix(b"\xef\xbb\xbf").unwrap_or(raw)).ok()?.to_owned(),
    };
    let mut out = String::with_capacity(text.len());
    let mut rest = text.as_str();
    while let Some(i) = rest.find("<!--") {
        out.push_str(&rest[..i]);
        match rest[i + 4..].find("-->") {
            Some(j) => rest = &rest[i + 4 + j + 3..],
            None => return Some(out),
        }
    }
    out.push_str(rest);
    Some(out)
}

/// The value of `attr` on every `<tag ...>` in document order, entities decoded.
pub fn attrs(xml: &str, tag: &str, attr: &str) -> Vec<String> {
    let open = format!("<{tag}");
    let key = format!("{attr}=\"");
    let mut out = Vec::new();
    let mut from = 0;
    while let Some(i) = xml[from..].find(&open) {
        from += i + open.len();
        let Some(next) = xml[from..].chars().next() else { break };
        if !(next.is_whitespace() || next == '/' || next == '>') {
            continue;
        }
        let Some(end) = xml[from..].find('>') else { break };
        let t = &xml[from..from + end];
        let mut pos = 0;
        while let Some(k) = t[pos..].find(&key) {
            let k = pos + k;
            if k == 0 || t[..k].ends_with(char::is_whitespace) {
                let a = k + key.len();
                if let Some(b) = t[a..].find('"') {
                    out.push(unescape(&t[a..a + b]));
                }
                break;
            }
            pos = k + key.len();
        }
    }
    out
}

/// The text of the first `<tag>...</tag>`, entities decoded.
pub fn text(xml: &str, tag: &str) -> Option<String> {
    let open = format!("<{tag}>");
    let start = xml.find(&open)? + open.len();
    let end = xml[start..].find("</")?;
    Some(unescape(&xml[start..start + end]))
}

fn unescape(v: &str) -> String {
    let mut out = String::with_capacity(v.len());
    let mut rest = v;
    while let Some(i) = rest.find('&') {
        out.push_str(&rest[..i]);
        rest = &rest[i..];
        let decoded = rest.find(';').and_then(|end| {
            let name = &rest[1..end];
            let ch = match name {
                "amp" => Some('&'),
                "lt" => Some('<'),
                "gt" => Some('>'),
                "quot" => Some('"'),
                "apos" => Some('\''),
                _ => match name.strip_prefix("#x").or_else(|| name.strip_prefix("#X")) {
                    Some(hex) => u32::from_str_radix(hex, 16).ok().and_then(char::from_u32),
                    None => name.strip_prefix('#').and_then(|d| d.parse().ok()).and_then(char::from_u32),
                },
            };
            ch.filter(|&c| c != '\0').map(|c| (c, end))
        });
        match decoded {
            Some((c, end)) => {
                out.push(c);
                rest = &rest[end + 1..];
            }
            None => {
                out.push('&');
                rest = &rest[1..];
            }
        }
    }
    out.push_str(rest);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = r#"<?xml version="1.0" encoding="utf-8"?>
<Game configVersion="1">
  <Identity Name="Studio.Title" Publisher="CN=Studio" Version="1.2.3.0"/>
  <TitleId>1a2b3c4d</TitleId>
  <!-- <Executable Name="Commented.exe"/> -->
  <ExecutableList>
    <Executable Name="Bin\Missing.exe" TargetDeviceFamily="Scarlett" Id="A"/>
    <Executable Name="Bin\Title.exe" TargetDeviceFamily="Scarlett" Id="Game"/>
  </ExecutableList>
  <ShellVisuals DefaultDisplayName="Title &amp; Sequel &#x2122;" PublisherDisplayName="Studio"/>
  <VirtualMachine>
    <!-- <XboxLockhartTitleMemory>Advanced</XboxLockhartTitleMemory> -->
    <XboxAnacondaTitleMemory> advanced </XboxAnacondaTitleMemory>
  </VirtualMachine>
</Game>"#;

    struct Folder(PathBuf);

    impl Folder {
        fn new(tag: &str) -> Folder {
            let p = std::env::temp_dir().join(format!("xsemu-package-{tag}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&p);
            std::fs::create_dir_all(p.join("Bin")).unwrap();
            Folder(p)
        }
    }

    impl Drop for Folder {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn a_package_names_its_title_and_the_first_executable_that_exists() {
        let f = Folder::new("ok");
        std::fs::write(f.0.join("microsoftgame.CONFIG"), SAMPLE).unwrap();
        std::fs::write(f.0.join("Bin/Title.exe"), b"MZ").unwrap();
        let p = Package::open(&f.0).unwrap();
        assert_eq!((p.identity.as_str(), p.version.as_str()), ("Studio.Title", "1.2.3.0"));
        assert_eq!(p.display_name, "Title & Sequel \u{2122}");
        assert_eq!(p.title_id, "1A2B3C4D");
        assert_eq!(p.executables, [r"Bin\Missing.exe", r"Bin\Title.exe"]);
        assert_eq!(p.exe, f.0.join("Bin/Title.exe"));
        assert_eq!(p.advanced_memory, [false, true], "Standard unless asked for, per console");
        assert_eq!(p.folder_id(), Some("1A2B3C4D"));
        let named = |title_id: &str, identity: &str| Package { title_id: title_id.into(), identity: identity.into(), ..p.clone() };
        assert_eq!(named("", "Studio.Title").folder_id(), Some("Studio.Title"), "the identity without a title id");
        for bad in ["", ".hidden", "a/b", r"a\b", "a b"] {
            assert_eq!(named("", bad).folder_id(), None, "{bad}");
        }
    }

    #[test]
    fn a_broken_package_says_what_is_wrong() {
        let f = Folder::new("bad");
        assert_eq!(Package::open(&f.0), Err(PackageError::NoConfig(f.0.clone())));
        std::fs::write(f.0.join(CONFIG), SAMPLE).unwrap();
        assert_eq!(Package::open(&f.0), Err(PackageError::Missing(vec![r"Bin\Missing.exe".into(), r"Bin\Title.exe".into()])));
        std::fs::write(f.0.join(CONFIG), r#"<Executable Name="..\..\Other.exe"/>"#).unwrap();
        assert_eq!(Package::open(&f.0), Err(PackageError::OutsidePackage(r"..\..\Other.exe".into())));
        std::fs::write(f.0.join(CONFIG), r#"<Executable Name="C:\Other.exe"/>"#).unwrap();
        assert!(matches!(Package::open(&f.0), Err(PackageError::OutsidePackage(_))));
        std::fs::write(f.0.join(CONFIG), "<Game/>").unwrap();
        assert_eq!(Package::open(&f.0), Err(PackageError::NoExecutable));
    }

    #[test]
    fn utf16_configs_decode_in_either_byte_order() {
        let text = r#"<Executable Name="Ti&lt;tle.exe"/>"#;
        let mut le = vec![0xff, 0xfe];
        let mut be = vec![0xfe, 0xff];
        for u in text.encode_utf16() {
            le.extend(u.to_le_bytes());
            be.extend(u.to_be_bytes());
        }
        for raw in [le, be, text.as_bytes().to_vec()] {
            assert_eq!(attrs(&decode(&raw).unwrap(), "Executable", "Name"), ["Ti<tle.exe"]);
        }
        assert_eq!(decode(&[0xff, 0xfe, 0x41]), None);
        assert_eq!(decode(&[0xc3, 0x28]), None);
    }

    #[test]
    fn attributes_match_whole_tags_and_names() {
        let xml = r#"<ExecutableList><Executable Name="a.exe" OtherName="no"/><Executable
            Id="x" Name="b.exe"></Executable><ExecutableX Name="c.exe"/>"#;
        assert_eq!(attrs(xml, "Executable", "Name"), ["a.exe", "b.exe"]);
        assert_eq!(unescape("&bogus; &#0; &#65;&"), "&bogus; &#0; A&");
    }
}
