//! The frame grab: PNGs of the Core's window as presented, the title's frame with the overlay drawn
//! over it, read back from the Core's own swap chain, into a folder of the sandbox (the only place
//! the confined process may write). `--grab <folder>` (or `telemetry.grab`, into `xsemu-grabs`)
//! turns it on; it grabs at the `--grab-at` times, when the run stops, and
//! at a crash. A crash on another thread asks the present thread for the newest finished frame and
//! waits for it a short while; the crashing thread itself never touches the GPU.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU8, Ordering};
use std::time::{Duration, Instant};

use xsemu_telemetry::Owner;
use xsemu_telemetry::alloc::owner_scope;

pub struct Grab {
    dir: PathBuf,
    at: Vec<Duration>,
    next: usize,
}

impl Grab {
    pub fn new(dir: PathBuf, mut at: Vec<Duration>) -> Grab {
        at.sort();
        Grab { dir, at, next: 0 }
    }

    /// The name of the grab due `elapsed` into the run, if one is: the last `--grab-at` time it
    /// reached and not yet [`Grab::taken`]; earlier ones it passed are skipped.
    pub fn due(&self, elapsed: Duration) -> Option<String> {
        let reached = self.reached(elapsed);
        if reached == 0 {
            return None;
        }
        let t = self.at[self.next + reached - 1];
        Some(match t.subsec_millis() {
            0 => format!("at-{:04}s", t.as_secs()),
            ms => format!("at-{:04}.{ms:03}s", t.as_secs()),
        })
    }

    /// Marks every time reached by `elapsed` taken.
    pub fn taken(&mut self, elapsed: Duration) {
        self.next += self.reached(elapsed);
    }

    fn reached(&self, elapsed: Duration) -> usize {
        self.at[self.next..].iter().take_while(|t| **t <= elapsed).count()
    }

    /// Writes `<dir>/<name>.png` (through a temporary file, so a crash mid-write leaves no partial
    /// picture) and returns its path.
    pub fn write(&self, name: &str, width: u32, height: u32, rgba: &[u8]) -> std::io::Result<PathBuf> {
        let _scope = owner_scope(Owner::Telemetry);
        let png = png(width, height, rgba).ok_or_else(|| std::io::Error::new(std::io::ErrorKind::InvalidInput, "not a whole picture"))?;
        std::fs::create_dir_all(&self.dir)?;
        let path = self.dir.join(format!("{name}.png"));
        let partial = self.dir.join(format!("{name}.png.partial"));
        std::fs::write(&partial, png)?;
        std::fs::rename(&partial, &path)?;
        Ok(path)
    }
}

/// An 8-bit RGB PNG of RGBA rows (alpha dropped: the swap chain ignores it), each row filtered
/// with Sub and deflated at the fastest level, so a 4K grab at a crash takes well under its wait;
/// none when `rgba` isn't `width` × `height` pixels.
pub fn png(width: u32, height: u32, rgba: &[u8]) -> Option<Vec<u8>> {
    let row = width as usize * 4;
    if width == 0 || height == 0 || rgba.len() != row * height as usize {
        return None;
    }
    let mut raw = Vec::with_capacity((width as usize * 3 + 1) * height as usize);
    for line in rgba.chunks_exact(row) {
        raw.push(1);
        let mut left = [0u8; 3];
        for &[r, g, b, _] in line.as_chunks::<4>().0 {
            raw.extend([r.wrapping_sub(left[0]), g.wrapping_sub(left[1]), b.wrapping_sub(left[2])]);
            left = [r, g, b];
        }
    }
    let mut out = b"\x89PNG\r\n\x1a\n".to_vec();
    let mut header = Vec::with_capacity(13);
    header.extend(width.to_be_bytes());
    header.extend(height.to_be_bytes());
    header.extend([8, 2, 0, 0, 0]);
    chunk(&mut out, b"IHDR", &header);
    chunk(&mut out, b"IDAT", &miniz_oxide::deflate::compress_to_vec_zlib(&raw, 1));
    chunk(&mut out, b"IEND", &[]);
    Some(out)
}

fn chunk(out: &mut Vec<u8>, kind: &[u8; 4], data: &[u8]) {
    out.extend((data.len() as u32).to_be_bytes());
    let start = out.len();
    out.extend(kind);
    out.extend(data);
    let crc = crc32(&out[start..]);
    out.extend(crc.to_be_bytes());
}

fn crc32(bytes: &[u8]) -> u32 {
    !bytes.iter().fold(!0u32, |c, &b| (0..8).fold(c ^ u32::from(b), |c, _| (c >> 1) ^ (0xedb8_8320 & (c & 1).wrapping_neg())))
}

const IDLE: u8 = 0;
const WANTED: u8 = 1;
const BUSY: u8 = 2;
const SERVED: u8 = 3;
static CRASH: AtomicU8 = AtomicU8::new(IDLE);
static ON: AtomicU8 = AtomicU8::new(0);

thread_local! {
    static PRESENT: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Called on the present thread once grabs are on: a crash on any other thread then waits for it.
pub fn serve_crashes() {
    PRESENT.with(|p| p.set(true));
    ON.store(1, Ordering::SeqCst);
}

/// Called on the present thread when its loop has ended: a crash from then on doesn't wait.
pub fn stop_serving() {
    ON.store(0, Ordering::SeqCst);
}

/// Whether a crash asked for a grab; it is the present thread's to write from then on.
pub fn crash_wanted() -> bool {
    CRASH.compare_exchange(WANTED, BUSY, Ordering::SeqCst, Ordering::SeqCst).is_ok()
}

/// Tells the crashing thread the grab is written, or couldn't be.
pub fn crash_served() {
    CRASH.store(SERVED, Ordering::SeqCst);
}

/// From the crash handler: asks the present thread for a grab, waits up to `pickup` for it to
/// start and then up to `write` for it to be written. Returns at once when grabs are off or the
/// present thread is the one that crashed.
pub fn at_crash(pickup: Duration, write: Duration) -> bool {
    if ON.load(Ordering::SeqCst) == 0 || PRESENT.try_with(|p| p.get()).unwrap_or(true) {
        return false;
    }
    if CRASH.compare_exchange(IDLE, WANTED, Ordering::SeqCst, Ordering::SeqCst).is_err() {
        return false;
    }
    let mut end = Instant::now() + pickup;
    let mut picked = false;
    while Instant::now() < end {
        match CRASH.load(Ordering::SeqCst) {
            SERVED => return true,
            BUSY if !picked => {
                picked = true;
                end = Instant::now() + write;
            }
            _ => {}
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    fn decode(png: &[u8]) -> (u32, u32, Vec<u8>) {
        assert_eq!(&png[..8], b"\x89PNG\r\n\x1a\n");
        let mut at = 8;
        let (mut w, mut h, mut idat) = (0, 0, Vec::new());
        let mut kinds = Vec::new();
        while at < png.len() {
            let len = u32::from_be_bytes(png[at..at + 4].try_into().unwrap()) as usize;
            let body = &png[at + 4..at + 8 + len];
            assert_eq!(u32::from_be_bytes(png[at + 8 + len..at + 12 + len].try_into().unwrap()), crc32(body));
            let (kind, data) = body.split_at(4);
            kinds.push(String::from_utf8(kind.to_vec()).unwrap());
            if kind == b"IHDR" {
                w = u32::from_be_bytes(data[0..4].try_into().unwrap());
                h = u32::from_be_bytes(data[4..8].try_into().unwrap());
                assert_eq!(&data[8..], &[8, 2, 0, 0, 0]);
            } else if kind == b"IDAT" {
                idat.extend_from_slice(data);
            }
            at += 12 + len;
        }
        assert_eq!(kinds, ["IHDR", "IDAT", "IEND"]);
        let raw = miniz_oxide::inflate::decompress_to_vec_zlib(&idat).unwrap();
        let mut rgb = Vec::new();
        for line in raw.chunks_exact(w as usize * 3 + 1) {
            assert_eq!(line[0], 1);
            let mut left = [0u8; 3];
            for &[r, g, b] in line[1..].as_chunks::<3>().0 {
                left = [r.wrapping_add(left[0]), g.wrapping_add(left[1]), b.wrapping_add(left[2])];
                rgb.extend(left);
            }
        }
        (w, h, rgb)
    }

    #[test]
    fn a_png_holds_the_picture_without_alpha() {
        let (w, h) = (7u32, 5u32);
        let rgba: Vec<u8> = (0..w * h * 4).map(|i| (i * 37 % 251) as u8).collect();
        let (dw, dh, rgb) = decode(&png(w, h, &rgba).unwrap());
        assert_eq!((dw, dh), (w, h));
        let want: Vec<u8> = rgba.as_chunks::<4>().0.iter().flat_map(|&[r, g, b, _]| [r, g, b]).collect();
        assert_eq!(rgb, want);
    }

    #[test]
    fn a_png_needs_a_whole_picture() {
        assert!(png(2, 2, &[0; 15]).is_none());
        assert!(png(0, 1, &[]).is_none());
    }

    #[test]
    fn the_crc_is_pngs() {
        assert_eq!(crc32(b"IEND"), 0xae42_6082);
    }

    #[test]
    fn grabs_come_at_their_times_once() {
        let mut g = Grab::new(PathBuf::from("g"), vec![Duration::from_secs(30), Duration::from_secs(5), Duration::from_secs(10)]);
        let mut take = |s: u64| {
            let name = g.due(Duration::from_secs(s));
            g.taken(Duration::from_secs(s));
            name
        };
        assert_eq!(take(4), None);
        assert_eq!(take(5).as_deref(), Some("at-0005s"));
        assert_eq!(take(6), None);
        assert_eq!(take(40).as_deref(), Some("at-0030s"));
        assert_eq!(take(400), None);
        let g = Grab::new(PathBuf::from("g"), vec![Duration::from_millis(200), Duration::from_millis(800)]);
        assert_eq!(g.due(Duration::from_millis(300)).as_deref(), Some("at-0000.200s"));
        assert_eq!(g.due(Duration::from_secs(1)).as_deref(), Some("at-0000.800s"), "a grab not taken stays due");
    }

    #[test]
    fn grabs_are_written_where_asked() {
        let dir = std::env::temp_dir().join(format!("xsemu-grab-test-{}", std::process::id()));
        let g = Grab::new(dir.clone(), Vec::new());
        let path = g.write("stop", 1, 1, &[1, 2, 3, 4]).unwrap();
        assert_eq!(path, dir.join("stop.png"));
        assert_eq!(decode(&std::fs::read(&path).unwrap()).2, [1, 2, 3]);
        assert!(g.write("bad", 2, 1, &[0; 4]).is_err());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_crash_waits_for_the_present_thread() {
        let ms = Duration::from_millis;
        assert!(!at_crash(ms(10), ms(10)));
        serve_crashes();
        assert!(!at_crash(ms(10), ms(10)), "the present thread never waits on itself");
        let other = xsemu_telemetry::thread::spawn("test-crash", xsemu_telemetry::thread::Role::Title, move || at_crash(ms(300), ms(5000)))
            .unwrap();
        while !crash_wanted() {
            std::thread::yield_now();
        }
        std::thread::sleep(ms(600));
        crash_served();
        assert!(other.join().unwrap(), "once picked up, the write gets its own wait");
        stop_serving();
        let late = xsemu_telemetry::thread::spawn("test-late", xsemu_telemetry::thread::Role::Title, move || at_crash(ms(5000), ms(5000)));
        let started = Instant::now();
        assert!(!late.unwrap().join().unwrap());
        assert!(started.elapsed() < ms(1000), "no wait once the loop has ended");
    }
}
