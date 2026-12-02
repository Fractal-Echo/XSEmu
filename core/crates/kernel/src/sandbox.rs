//! Where a title's file paths land on the PC. The title's package is read-only, at its own path
//! and as the console's game drive, `G:`; every other drive's path goes under the sandbox, one
//! folder per drive letter (`D:\saves\1.dat` becomes `<sandbox>\D\saves\1.dat`). Paths already in the
//! sandbox stay where they are, so a path the Core handed out (the temporary folder) maps to itself.
//! Network shares, devices and paths that could climb out (`.` or `..` left in them) are refused.
//! Paths arrive absolute, as `GetFullPathNameW` makes them.

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Place {
    /// In the title's package: it can be read, never written.
    ReadOnly(String),
    /// In the sandbox.
    Writable(String),
    Denied,
}

#[derive(Clone, Debug)]
pub struct Sandbox {
    package: String,
    root: String,
}

impl Sandbox {
    /// `package` and `root` are absolute Windows paths.
    pub fn new(package: &str, root: &str) -> Sandbox {
        let trim = |p: &str| p.trim_end_matches(['\\', '/']).replace('/', "\\");
        Sandbox { package: trim(package), root: trim(root) }
    }

    pub fn package(&self) -> &str {
        &self.package
    }

    pub fn root(&self) -> &str {
        &self.root
    }

    /// The title's temporary folder, in the sandbox.
    pub fn temp(&self) -> String {
        format!("{}\\Temp\\", self.root)
    }

    pub fn place(&self, full: &str) -> Place {
        let path = full.replace('/', "\\");
        let path = match path.strip_prefix(r"\\?\") {
            Some(rest) if rest.get(..4).is_some_and(|p| p.eq_ignore_ascii_case("UNC\\")) => return Place::Denied,
            Some(rest) => rest.to_owned(),
            None => path,
        };
        let b = path.as_bytes();
        let drive_path = b.len() >= 2 && b[0].is_ascii_alphabetic() && b[1] == b':' && (b.len() == 2 || b[2] == b'\\');
        if !drive_path || path.split('\\').skip(1).any(|c| c == "." || c == "..") {
            return Place::Denied;
        }
        if within(&path, &self.root) {
            return Place::Writable(path);
        }
        if within(&path, &self.package) {
            return Place::ReadOnly(path);
        }
        let rest = path.get(3..).unwrap_or("");
        match b[0].to_ascii_uppercase() {
            b'G' => Place::ReadOnly(join(&self.package, rest)),
            drive => Place::Writable(join(&format!("{}\\{}", self.root, drive as char), rest)),
        }
    }
}

/// Whether `path` is `dir` or inside it, ignoring ASCII case as Windows does.
fn within(path: &str, dir: &str) -> bool {
    let (p, d) = (path.as_bytes(), dir.as_bytes());
    p.len() >= d.len() && p[..d.len()].eq_ignore_ascii_case(d) && (p.len() == d.len() || p[d.len()] == b'\\')
}

fn join(dir: &str, rest: &str) -> String {
    if rest.is_empty() { dir.to_owned() } else { format!("{dir}\\{rest}") }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sandbox() -> Sandbox {
        Sandbox::new(r"D:\Games\Title\", r"D:\core-next\run-sandbox")
    }

    #[test]
    fn the_package_is_read_only_and_every_other_drive_goes_under_the_sandbox() {
        let s = sandbox();
        assert_eq!(s.place(r"d:\games\title\data\a.pak"), Place::ReadOnly(r"d:\games\title\data\a.pak".into()));
        assert_eq!(s.place(r"G:\data\a.pak"), Place::ReadOnly(r"D:\Games\Title\data\a.pak".into()));
        assert_eq!(s.place(r"G:\"), Place::ReadOnly(r"D:\Games\Title".into()));
        assert_eq!(s.place(r"D:\saves\1.dat"), Place::Writable(r"D:\core-next\run-sandbox\D\saves\1.dat".into()));
        assert_eq!(s.place(r"c:\Windows\system32\x.dll"), Place::Writable(r"D:\core-next\run-sandbox\C\Windows\system32\x.dll".into()));
        assert_eq!(s.place(r"D:\Games\Title2\x"), Place::Writable(r"D:\core-next\run-sandbox\D\Games\Title2\x".into()));
        assert_eq!(s.place(r"T:"), Place::Writable(r"D:\core-next\run-sandbox\T".into()));
    }

    #[test]
    fn sandbox_paths_map_to_themselves() {
        let s = sandbox();
        assert_eq!(s.place(&format!("{}x.tmp", s.temp())), Place::Writable(r"D:\core-next\run-sandbox\Temp\x.tmp".into()));
        assert_eq!(s.place(r"\\?\D:\core-next\run-sandbox\D\a"), Place::Writable(r"D:\core-next\run-sandbox\D\a".into()));
    }

    #[test]
    fn shares_devices_and_climbing_paths_are_refused() {
        let s = sandbox();
        for p in [
            r"\\server\share\x",
            r"\\?\UNC\server\share\x",
            r"\\.\PhysicalDrive0",
            r"\\.\CON",
            r"\\?\D:\core-next\run-sandbox\..\..\Users\x",
            r"\\?\D:\core-next\run-sandbox\.\x",
            r"\\?\GLOBALROOT\Device\HarddiskVolume1\x",
            r"relative\x",
            r"",
        ] {
            assert_eq!(s.place(p), Place::Denied, "{p}");
        }
    }
}
