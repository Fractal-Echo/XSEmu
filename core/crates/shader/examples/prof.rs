use std::time::Instant;
use xsemu_shader::container::Wave;
use xsemu_shader::testing::generate;

fn main() {
    let n: u64 = std::env::args().nth(1).map_or(100, |a| a.parse().unwrap());
    let cases: Vec<_> = (0..n)
        .flat_map(|s| [generate::any(s, Wave::W64, 64), generate::lane_local(s, Wave::W32, 64)])
        .chain(xsemu_shader::testing::suite())
        .collect();
    let s = Instant::now();
    let mut bytes = 0;
    let mut all = Vec::new();
    for c in &cases {
        if let Ok(t) = xsemu_shader::translate::translate(&c.native()) {
            bytes += t.container.len();
            all.extend_from_slice(&t.container);
        }
    }
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    all.hash(&mut h);
    println!("digest {:x}", h.finish());
    println!("{} programs, {} KiB, {:.1} ms", cases.len(), bytes / 1024, s.elapsed().as_secs_f64() * 1e3);
}
