//! A small PE32+ image built byte by byte for the tests: four sections, two imported modules (by
//! name and by ordinal), one delay-loaded module, a TLS directory with one callback, an export
//! directory (a function, an empty slot and a forwarder), and the relocations for every absolute
//! address in it. Its code: the entry (a `DllMain` counting its calls by reason from
//! [`DLL_MAIN_CALLS`]), the TLS callback (counting by reason from [`TLS_CALLBACK_CALLS`]), and at
//! +0x1040 a function returning the first u32 of the calling thread's TLS block.

pub const BASE: u64 = 0x1_4000_0000;
/// The RVA of the `DllMain`'s call counts: a u32 per reason (1 process attach, 2 thread attach, 3
/// thread detach).
pub const DLL_MAIN_CALLS: u64 = 0x2110;
/// The RVA of the TLS callback's call counts, a u32 per reason.
pub const TLS_CALLBACK_CALLS: u64 = 0x2120;
/// With [`Builder::callback_reads_tls`], the RVA where the TLS callback stores the first u32 of the
/// calling thread's TLS block, each time it runs.
pub const TLS_CALLBACK_SAW: u64 = 0x2130;
/// The file offset of the `DllMain`'s return value: set it to 0 and the DLL refuses to start.
pub const DLL_MAIN_RESULT: usize = 0x40d;
const HEADERS: u32 = 0x400;
const SIZE_OF_IMAGE: u32 = 0x5000;

pub struct Builder {
    relocs: bool,
    tls: bool,
    callback_reads_tls: bool,
}

struct Image {
    file: Vec<u8>,
}

impl Image {
    fn u16(&mut self, at: u32, v: u16) {
        self.file[at as usize..at as usize + 2].copy_from_slice(&v.to_le_bytes());
    }
    fn u32(&mut self, at: u32, v: u32) {
        self.file[at as usize..at as usize + 4].copy_from_slice(&v.to_le_bytes());
    }
    fn u64(&mut self, at: u32, v: u64) {
        self.file[at as usize..at as usize + 8].copy_from_slice(&v.to_le_bytes());
    }
    fn bytes(&mut self, at: u32, v: &[u8]) {
        self.file[at as usize..at as usize + v.len()].copy_from_slice(v);
    }
}

/// (name, RVA, file offset, raw size, characteristics)
const SECTIONS: [(&str, u32, u32, u32, u32); 4] = [
    (".text", 0x1000, 0x400, 0x200, 0x6000_0020),
    (".data", 0x2000, 0x600, 0x200, 0xc000_0040),
    (".rdata", 0x3000, 0x800, 0x400, 0x4000_0040),
    (".reloc", 0x4000, 0xc00, 0x200, 0x4200_0040),
];

impl Builder {
    pub fn sample() -> Builder {
        Builder { relocs: true, tls: true, callback_reads_tls: false }
    }

    pub fn without_relocations(self) -> Builder {
        Builder { relocs: false, ..self }
    }

    /// The sample whose TLS callback also reads the calling thread's TLS block, as `thread_local`
    /// code in a callback does, and stores what it read at [`TLS_CALLBACK_SAW`]. It faults on a
    /// thread without the image's TLS.
    pub fn callback_reads_tls(self) -> Builder {
        Builder { callback_reads_tls: true, ..self }
    }

    /// The sample with no TLS directory.
    pub fn without_tls(self) -> Builder {
        Builder { tls: false, ..self }
    }

    pub fn build(&self) -> Vec<u8> {
        let mut i = Image { file: vec![0; 0xe00] };
        let file_of = |rva: u32| SECTIONS.iter().find(|s| rva >= s.1 && rva < s.1 + 0x1000).map(|s| rva - s.1 + s.2).unwrap();

        i.bytes(0, b"MZ");
        i.u32(0x3c, 0x80);
        i.bytes(0x80, b"PE\0\0");
        i.u16(0x84, 0x8664);
        i.u16(0x86, SECTIONS.len() as u16);
        i.u16(0x94, 240);
        i.u16(0x96, if self.relocs { 0x0022 } else { 0x0023 });
        let o = 0x98;
        i.u16(o, 0x20b);
        i.u32(o + 16, 0x1000);
        i.u64(o + 24, BASE);
        i.u32(o + 32, 0x1000);
        i.u32(o + 36, 0x200);
        i.u32(o + 56, SIZE_OF_IMAGE);
        i.u32(o + 60, HEADERS);
        i.u16(o + 68, 3);
        i.u16(o + 70, 0x0160);
        i.u64(o + 72, 0x10_0000);
        i.u64(o + 80, 0x1000);
        i.u32(o + 108, 16);
        let dir = |i: &mut Image, n: u32, rva: u32, size: u32| {
            i.u32(o + 112 + n * 8, rva);
            i.u32(o + 116 + n * 8, size);
        };
        dir(&mut i, 0, 0x3280, 0xa0);
        dir(&mut i, 1, 0x3000, 60);
        if self.tls {
            dir(&mut i, 9, 0x3080, 40);
        }
        dir(&mut i, 13, 0x3040, 64);
        if self.relocs {
            dir(&mut i, 5, 0x4000, 32);
        }
        for (n, (name, rva, raw, size, ch)) in SECTIONS.iter().enumerate() {
            let s = 0x188 + n as u32 * 40;
            i.bytes(s, name.as_bytes());
            i.u32(s + 8, *size);
            i.u32(s + 12, *rva);
            i.u32(s + 16, *size);
            i.u32(s + 20, *raw);
            i.u32(s + 36, *ch);
        }

        let at = file_of;
        // Code is padded with int3 between functions, as compilers pad it.
        i.bytes(0x400, &[0xcc; 0x200]);
        // The entry, a DllMain: counts its calls by reason (mov edx, edx; lea rax, [0x2110];
        // inc dword [rax + rdx * 4]) and returns TRUE.
        i.bytes(at(0x1000), &[0x89, 0xd2, 0x48, 0x8d, 0x05, 0x07, 0x11, 0, 0, 0xff, 0x04, 0x90, 0xb8, 1, 0, 0, 0, 0xc3]);
        // The TLS callback: counts its calls by reason from 0x2120.
        i.bytes(at(0x1020), &[0x89, 0xd2, 0x48, 0x8d, 0x05, 0xf7, 0x10, 0, 0, 0xff, 0x04, 0x90, 0xc3]);
        if self.callback_reads_tls {
            // In place of the `ret`: call the TLS reader at 0x1040, store its value at 0x2130
            // (mov [rip + 0x10f9], eax), then return.
            i.bytes(at(0x102c), &[0xe8, 0x0f, 0, 0, 0, 0x89, 0x05, 0xf9, 0x10, 0, 0, 0xc3]);
        }
        // Reads the first u32 of this thread's TLS block: the TLS index from 0x2100, then gs:[0x58].
        i.bytes(
            at(0x1040),
            &[0x8b, 0x05, 0xba, 0x10, 0, 0, 0x65, 0x48, 0x8b, 0x0c, 0x25, 0x58, 0, 0, 0, 0x48, 0x8b, 0x04, 0xc1, 0x8b, 0x00, 0xc3],
        );
        i.u64(at(0x2000), BASE + 0x1010);

        let names = [(0x3200, "kernel.dll"), (0x3210, "gfx.dll"), (0x3220, "late.dll")];
        for (rva, n) in names {
            i.bytes(at(rva), n.as_bytes());
        }
        for (rva, n) in [(0x3230, "Implemented"), (0x3250, "Missing"), (0x3260, "LateOne")] {
            i.bytes(at(rva) + 2, n.as_bytes());
        }
        for (desc, names_rva, name, iat) in [(0x3000, 0x3160, 0x3200, 0x3180), (0x3014, 0x31a0, 0x3210, 0x31b0)] {
            i.u32(at(desc), names_rva);
            i.u32(at(desc + 12), name);
            i.u32(at(desc + 16), iat);
        }
        for table in [0x3160, 0x3180] {
            i.u64(at(table), 0x3230);
            i.u64(at(table + 8), 0x3250);
        }
        for table in [0x31a0, 0x31b0] {
            i.u64(at(table), (1 << 63) | 7);
        }
        i.u32(at(0x3040), 1);
        i.u32(at(0x3044), 0x3220);
        i.u32(at(0x304c), 0x31d0);
        i.u32(at(0x3050), 0x31c0);
        i.u64(at(0x31c0), 0x3260);

        i.u64(at(0x3080), BASE + 0x3100);
        i.u64(at(0x3088), BASE + 0x3110);
        i.u64(at(0x3090), BASE + 0x2100);
        i.u64(at(0x3098), BASE + 0x3140);
        i.u32(at(0x30a0), 0x20);
        i.bytes(at(0x3100), &[7; 16]);
        i.u64(at(0x3140), BASE + 0x1020);

        i.u32(at(0x3280 + 12), 0x32d0);
        i.u32(at(0x3280 + 16), 5);
        i.u32(at(0x3280 + 20), 3);
        i.u32(at(0x3280 + 24), 2);
        i.u32(at(0x3280 + 28), 0x32b0);
        i.u32(at(0x3280 + 32), 0x32c0);
        i.u32(at(0x3280 + 36), 0x32c8);
        for (k, rva) in [0x1000u32, 0, 0x3300].iter().enumerate() {
            i.u32(at(0x32b0 + k as u32 * 4), *rva);
        }
        i.u32(at(0x32c0), 0x32e0);
        i.u32(at(0x32c4), 0x32f0);
        i.u16(at(0x32c8), 0);
        i.u16(at(0x32ca), 2);
        for (rva, n) in [(0x32d0, "sample.dll"), (0x32e0, "Entry"), (0x32f0, "Forwarded"), (0x3300, "kernel.Implemented")] {
            i.bytes(at(rva), n.as_bytes());
        }

        let r = at(0x4000);
        i.u32(r, 0x2000);
        i.u32(r + 4, 12);
        i.u16(r + 8, 0xa000);
        i.u32(r + 12, 0x3000);
        i.u32(r + 16, 20);
        for (k, off) in [0x080u16, 0x088, 0x090, 0x098, 0x140].iter().enumerate() {
            i.u16(r + 20 + k as u32 * 2, 0xa000 | off);
        }
        i.file
    }
}
