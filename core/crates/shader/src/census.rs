//! Counts over a set of shader containers. Runs against a title's shaders happen on the PC only, and bring back these
//! numbers and nothing else: no bytes, names or hashes of the title's shaders.

use std::collections::{BTreeMap, HashSet};
use std::fmt::{self, Write as _};
use std::hash::{DefaultHasher, Hasher};
use std::io::{self, Read};

use crate::container::{Dxbc, NativeProgram, Shader, Signature, StageIo, Wave};
use crate::ir::halves::{self, cross_half};
use crate::ir::{Program, effects::effects};
use crate::isa::{DecodeError, Decoder, Fields, Op};
use crate::translate::{APPEND_ALIGNED, LayoutElement};

#[derive(Clone, Debug, Default)]
pub struct Census {
    /// Containers found, counting each distinct one once.
    pub containers: u64,
    /// Containers found again with the same bytes.
    pub duplicates: u64,
    /// Containers that failed to parse, by reason.
    pub failed: BTreeMap<&'static str, u64>,
    /// `DXBC` magics whose container header doesn't hold (a broken container, or the four letters by chance), by reason.
    pub rejected: BTreeMap<&'static str, u64>,
    /// `DXBC` magics declaring more than [`MAX_CONTAINER`] bytes, which neither scan reads.
    pub oversized: u64,
    /// Serialized pipeline files ([`Census::add_pipeline`]), counting each distinct one once; those found again with the
    /// same bytes; and those that didn't parse, by reason with its numbers left out.
    pub pipelines: u64,
    pub pipeline_duplicates: u64,
    pub pipeline_failed: BTreeMap<String, u64>,
    /// Programs of serialized pipelines counted: those no container or pipeline before held.
    pub pipeline_programs: u64,
    /// Native programs found again, in a container or a pipeline, and not counted again: the same program with the same
    /// inputs to the translator (the translation cache's key), as a pixel program many pipelines share.
    pub program_duplicates: u64,
    pub forms: BTreeMap<&'static str, u64>,
    /// Native programs by hardware stage and wave size ("cs w64").
    pub programs: BTreeMap<String, u64>,
    /// `XDAT` entries by kind.
    pub index_kinds: BTreeMap<u32, u64>,
    /// Programs by their bitcode's size class.
    pub bitcode: BTreeMap<&'static str, u64>,
    /// Pixel programs whose exports carry patches, and how many render targets they patch.
    pub export_patches: BTreeMap<usize, u64>,
    pub native_dwords: u64,
    /// Instructions of each operation, and the programs that use it.
    pub ops: BTreeMap<&'static str, (u64, u64)>,
    /// Words that didn't decode, by encoding and opcode (or why), in instructions and programs.
    pub undecoded: BTreeMap<String, (u64, u64)>,
    /// Native programs whose every word decoded.
    pub decoded_programs: u64,
    /// Distinct native programs, from containers and pipelines alike ([`Census::program_duplicates`]).
    pub native_programs: u64,
    /// Native programs that didn't go into blocks, by reason.
    pub cfg_failed: BTreeMap<String, u64>,
    /// Native programs in blocks, with loops, and that index their registers.
    pub in_blocks: u64,
    pub with_loops: u64,
    pub indexed: u64,
    /// Native programs translated to DXIL, and the rest by every reason the translator gave: programs, and the
    /// instructions each reason stopped.
    pub translated: u64,
    /// Sample instructions in translated programs, and those programs: each reads an integer-format image as its
    /// nearest texel, clamped.
    pub samples: (u64, u64),
    /// Containers' vertex programs with inputs given a stand-in input layout ([`stand_in`]), as a container doesn't
    /// carry its pipeline's; each is counted as translated or refused like any other.
    pub stand_in_layouts: u64,
    pub refused: BTreeMap<String, u64>,
    pub refused_instructions: BTreeMap<String, u64>,
    /// The time translating took, in nanoseconds: in all and longest, for programs translated and refused; and for each
    /// reason, the time of the programs refused with it, in all and longest.
    pub translated_ns: (u64, u64),
    pub refused_ns: (u64, u64),
    pub refused_time: BTreeMap<String, (u64, u64)>,
    /// 64-lane programs in blocks by stage and the set of operations that reach across their halves ("ps: mask test +
    /// readfirstlane"), and by stage and each such operation alone.
    pub cross_half: BTreeMap<String, u64>,
    pub cross_kinds: BTreeMap<String, u64>,
    /// Descriptor operands by kind and where they came from ("image T#: s_load from a table, high half a constant"), in
    /// instructions.
    pub descriptors: BTreeMap<String, u64>,
    /// Hardware register reads and writes by operation, register, bit field and written constant
    /// ("s_setreg_imm32_b32 hwreg 1 [4:8] = 0x3"), in instructions.
    pub hwregs: BTreeMap<String, u64>,
    /// Programs that set the flat scratch base: how many, their memory instructions by operation, their buffer V#s by
    /// origin, and what the translator refuses them for.
    pub flat_scratch: BTreeMap<String, u64>,
    seen: HashSet<u64>,
    seen_programs: HashSet<[u8; 16]>,
}

/// A program of a serialized pipeline, with the parameters it links: `Some` for a graphics pipeline's vertex program.
pub type PipelineProgram = (NativeProgram, Option<Vec<(u8, u8)>>);

impl Census {
    /// Adds the one container at the start of `bytes`, and returns its size if it was one. A `DXBC` magic whose header
    /// doesn't hold is counted in [`Census::rejected`], and one declaring more than [`MAX_CONTAINER`] bytes in
    /// [`Census::oversized`], so a whole-buffer scan and a stream scan count the same containers.
    pub fn add(&mut self, bytes: &[u8]) -> Option<usize> {
        if crate::bytes::u32_at(bytes, 0x18).is_some_and(|size| size as usize > MAX_CONTAINER) {
            self.oversized += 1;
            return None;
        }
        let dxbc = match Dxbc::parse(bytes) {
            Ok(dxbc) => dxbc,
            Err(e) => {
                *self.rejected.entry(e.reason()).or_default() += 1;
                return None;
            }
        };
        let size = dxbc.bytes.len();
        let mut h = DefaultHasher::new();
        h.write(dxbc.bytes);
        if !self.seen.insert(h.finish()) {
            self.duplicates += 1;
            return Some(size);
        }
        self.containers += 1;
        match Shader::parse(dxbc.bytes) {
            Ok(shader) => self.tally(&shader),
            Err(e) => *self.failed.entry(e.reason()).or_default() += 1,
        }
        Some(size)
    }

    /// Adds every container embedded in `bytes` (a file of them, or a binary that carries some).
    pub fn scan(&mut self, bytes: &[u8]) {
        let mut at = 0;
        while let Some(found) = find(&bytes[at..], b"DXBC") {
            at += found;
            at += self.add(&bytes[at..]).unwrap_or(4);
        }
    }

    /// Adds every container in a stream, reading it in bounded windows so a large archive never has to fit in memory. A
    /// container that starts in one window and ends in the next is still read whole, up to [`MAX_CONTAINER`] bytes.
    pub fn scan_reader(&mut self, mut r: impl Read) -> io::Result<()> {
        let mut buf: Vec<u8> = Vec::new();
        let mut eof = false;
        loop {
            while !eof && buf.len() < WINDOW + MAX_CONTAINER {
                let have = buf.len();
                buf.resize(WINDOW + MAX_CONTAINER, 0);
                let n = r.read(&mut buf[have..])?;
                buf.truncate(have + n);
                eof = n == 0;
            }
            let limit = if eof { buf.len() } else { buf.len() - MAX_CONTAINER };
            let mut at = 0;
            while at < limit
                && let Some(found) = find(&buf[at..limit], b"DXBC")
            {
                at += found;
                at += self.add(&buf[at..]).unwrap_or(4);
            }
            if eof {
                return Ok(());
            }
            // Keep a magic that straddles the limit, and whatever a container read past it already covered.
            let keep = at.max(limit.saturating_sub(3)).min(buf.len());
            buf.drain(..keep);
        }
    }

    fn tally(&mut self, shader: &Shader<'_>) {
        *self.forms.entry(shader.form().label()).or_default() += 1;
        if let Some(p) = &shader.program {
            for e in &p.index {
                *self.index_kinds.entry(e.kind).or_default() += 1;
            }
            *self.bitcode.entry(size_class(p.bitcode.len())).or_default() += 1;
        }
        for n in &shader.native {
            self.native(n, None, Some(&shader.inputs));
        }
    }

    /// Counts a serialized pipeline's file that wasn't read, by why.
    pub fn pipeline_unread(&mut self, why: &str) {
        self.pipelines += 1;
        *self.pipeline_failed.entry(without_numbers(why)).or_default() += 1;
    }

    /// Adds a serialized pipeline's file once per distinct file: `parse` gives its programs, or why it holds none, which
    /// is counted in [`Census::pipeline_failed`]. Each program is counted and translated as a container's is, once per
    /// distinct program across every pipeline.
    pub fn add_pipeline(&mut self, file: &[u8], parse: impl FnOnce(&[u8]) -> Result<Vec<PipelineProgram>, String>) {
        let mut h = DefaultHasher::new();
        h.write(file);
        if !self.seen.insert(h.finish()) {
            self.pipeline_duplicates += 1;
            return;
        }
        self.pipelines += 1;
        match parse(file) {
            Ok(programs) => {
                for (n, params) in &programs {
                    self.pipeline_programs += u64::from(self.native(n, params.as_deref(), None));
                }
            }
            Err(why) => *self.pipeline_failed.entry(without_numbers(&why)).or_default() += 1,
        }
    }

    /// Counts, decodes and translates one native program, unless it was counted already, and returns whether it was new;
    /// `params` as [`crate::translate::translate_vertex`] takes them. A container's vertex program with inputs is
    /// translated with a stand-in for its pipeline's input layout from its container's input `signature` ([`stand_in`]).
    fn native(&mut self, n: &NativeProgram, params: Option<&[(u8, u8)]>, signature: Option<&Signature>) -> bool {
        let fetched = match (&n.io, params, signature) {
            (StageIo::Vs { inputs, .. }, None, Some(signature)) if !inputs.is_empty() => {
                crate::translate::attributes(signature, inputs, &stand_in(signature)).ok()
            }
            _ => None,
        };
        if !self.seen_programs.insert(crate::cache::key(n, params, fetched.as_deref().unwrap_or(&[]), &crate::translate::Known::default()))
        {
            self.program_duplicates += 1;
            return false;
        }
        *self.programs.entry(format!("{} w{}", n.stage.label(), n.wave.lanes())).or_default() += 1;
        self.native_dwords += n.code.len() as u64;
        self.native_programs += 1;
        self.decode(&n.code);
        let started = std::time::Instant::now();
        let translated = match (params, &fetched) {
            (Some(params), _) => crate::translate::translate_vertex(n, params, &[]),
            (None, Some(attributes)) => crate::translate::translate_fetching(n, attributes),
            (None, None) => crate::translate::translate(n),
        };
        self.stand_in_layouts += u64::from(fetched.is_some());
        let ns = started.elapsed().as_nanos() as u64;
        let time = if translated.is_ok() { &mut self.translated_ns } else { &mut self.refused_ns };
        *time = (time.0 + ns, time.1.max(ns));
        match Program::build(&n.code, n.stage, n.wave) {
            Ok(p) => {
                self.scratch(&p, n, &translated);
                self.in_blocks += 1;
                self.descriptors(&p, n);
                self.with_loops += u64::from(!p.loops().is_empty());
                self.indexed += u64::from(p.instructions().any(|i| effects(i, n.wave).indexed));
                if n.wave == Wave::W64 {
                    let set = cross_half(&p);
                    *self.cross_half.entry(format!("{}: {}", n.stage.label(), halves::label(&set))).or_default() += 1;
                    for c in set {
                        *self.cross_kinds.entry(format!("{} {c}", n.stage.label())).or_default() += 1;
                    }
                }
            }
            Err(e) => *self.cfg_failed.entry(cfg_key(e, &n.code)).or_default() += 1,
        }
        match translated {
            Ok(t) => {
                self.translated += 1;
                self.samples.0 += u64::from(t.samples);
                self.samples.1 += u64::from(t.samples > 0);
            }
            Err(e) => {
                for (r, n) in &e.0 {
                    *self.refused.entry(r.to_string()).or_default() += 1;
                    *self.refused_instructions.entry(r.to_string()).or_default() += u64::from(*n);
                    let time = self.refused_time.entry(r.to_string()).or_default();
                    *time = (time.0 + ns, time.1.max(ns));
                }
            }
        }
        if let StageIo::Ps { patches, .. } = &n.io {
            *self.export_patches.entry(patches.len()).or_default() += 1;
        }
        true
    }
}

impl Census {
    fn scratch(
        &mut self,
        p: &Program,
        n: &crate::container::native::NativeProgram,
        translated: &Result<crate::translate::Translated, crate::translate::Refusals>,
    ) {
        use crate::translate::hwreg::{FLAT_SCR_HI, FLAT_SCR_LO, written};
        if !p.instructions().any(|i| written(i).is_some_and(|(f, _)| matches!(f.id, FLAT_SCR_LO | FLAT_SCR_HI))) {
            return;
        }
        let mut add = |k: String| *self.flat_scratch.entry(k).or_default() += 1;
        add("programs".into());
        if let Err(e) = translated {
            for (r, _) in &e.0 {
                add(format!("refused, {r}"));
            }
        }
        let sources = crate::ir::sources::Sources::new(p);
        for (b, block) in p.blocks.iter().enumerate() {
            for (i, inst) in block.insts.iter().enumerate() {
                let name = inst.op.name();
                if ["scratch_", "flat_", "global_", "buffer_", "tbuffer_", "ds_"].iter().any(|s| name.starts_with(s)) {
                    add(format!("op {name}"));
                }
                if let Fields::Buf(buf) = &inst.fields {
                    let shape = crate::translate::descriptors::trace(&sources, n, b as u32, i, buf.srsrc, 4).shape();
                    add(format!("buffer V#: {shape}"));
                }
            }
        }
    }

    /// Where each image, sampler and buffer descriptor operand comes from.
    fn descriptors(&mut self, p: &Program, n: &crate::container::native::NativeProgram) {
        use crate::translate::descriptors::trace;
        let sources = crate::ir::sources::Sources::new(p);
        for (b, block) in p.blocks.iter().enumerate() {
            for (i, inst) in block.insts.iter().enumerate() {
                let mut add = |kind: &str, first: u8, dwords: u8| {
                    let shape = trace(&sources, n, b as u32, i, first, dwords).shape();
                    *self.descriptors.entry(format!("{kind}: {shape}")).or_default() += 1;
                };
                match &inst.fields {
                    Fields::Mimg(m) => {
                        add("image T#", m.srsrc, if m.r128 { 4 } else { 8 });
                        if crate::ir::effects::reads_sampler(inst.op) {
                            add("sampler S#", m.ssamp, 4);
                        }
                    }
                    Fields::Buf(buf) => add("buffer V#", buf.srsrc, 4),
                    Fields::Smem(s) if inst.op.name().starts_with("s_buffer_") => add("scalar buffer V#", s.sbase, 4),
                    Fields::Sopk { simm16, imm32, .. } if inst.op.name().contains("etreg") => {
                        let (id, offset, size) = (simm16 & 0x3F, simm16 >> 6 & 0x1F, (simm16 >> 11 & 0x1F) + 1);
                        let value = imm32.map_or(String::new(), |v| format!(" = {v:#x}"));
                        let key = format!("{} hwreg {id} [{offset}:{}]{value}", inst.op.name(), offset + size);
                        *self.hwregs.entry(key).or_default() += 1;
                    }
                    Fields::Sopp { simm16 } if matches!(inst.op.name(), "s_denorm_mode" | "s_round_mode") => {
                        *self.hwregs.entry(format!("{} {simm16:#x}", inst.op.name())).or_default() += 1;
                    }
                    _ => {}
                }
            }
        }
    }

    fn decode(&mut self, code: &[u32]) {
        let mut ops: BTreeMap<&'static str, u64> = BTreeMap::new();
        let mut bad: BTreeMap<String, u64> = BTreeMap::new();
        for (_, r) in Decoder::new(code) {
            match r {
                Ok(i) => *ops.entry(i.op.name()).or_default() += 1,
                Err(e) => *bad.entry(undecoded_key(e)).or_default() += 1,
            }
        }
        if bad.is_empty() {
            self.decoded_programs += 1;
        }
        for (op, n) in ops {
            let e = self.ops.entry(op).or_default();
            e.0 += n;
            e.1 += 1;
        }
        for (k, n) in bad {
            let e = self.undecoded.entry(k).or_default();
            e.0 += n;
            e.1 += 1;
        }
    }
}

fn cfg_key(e: crate::ir::cfg::CfgError, code: &[u32]) -> String {
    use crate::ir::cfg::CfgError;
    match e {
        CfgError::Decode(at, e) => format!("undecoded {}, {}", undecoded_key(e), where_in(code, at as usize)),
        CfgError::BadTarget(_) => "a branch into no instruction".into(),
        CfgError::Indirect(op) => format!("indirect {}", op.name()),
        e => e.to_string(),
    }
}

/// Where a reachable word that didn't decode sits, for telling a missing operation from a wrong turn: the operation a
/// linear sweep from the start decodes just before it (or that the word falls inside of), and the quarter of the code.
fn where_in(code: &[u32], at: usize) -> String {
    let (mut pos, mut prev) = (0, None);
    while pos < at {
        match crate::isa::decode(code, pos) {
            Ok(i) => {
                prev = Some(i.op.name());
                pos += usize::from(i.words);
            }
            Err(_) => {
                prev = None;
                pos += 1;
            }
        }
    }
    let before = prev.unwrap_or("an undecoded word");
    let inside = if pos == at { "after" } else { "inside" };
    format!("{inside} {before}, quarter {}", 1 + 4 * at / code.len().max(1))
}

/// A parse failure's text with each number in it as `n`, so failures alike count together and no value is shown; a
/// number that is part of a name (`VS_RSRC1`, `GFX10`) stays.
/// An input layout standing in for a container's vertex program's pipeline's: each element of its input `signature`,
/// appended in slot 0 per vertex, as four 32-bit channels of its component type (uint, sint, else float).
fn stand_in(signature: &Signature) -> Vec<LayoutElement> {
    signature
        .elements
        .iter()
        .map(|e| LayoutElement {
            name: e.name.clone(),
            index: e.semantic_index,
            format: match e.component_type {
                1 => 3,
                2 => 4,
                _ => 2,
            },
            slot: 0,
            offset: APPEND_ALIGNED,
            per_instance: false,
            step_rate: 0,
        })
        .collect()
}

fn without_numbers(why: &str) -> String {
    let mut out = String::with_capacity(why.len());
    let mut chars = why.chars().peekable();
    let mut in_name = false;
    while let Some(c) = chars.next() {
        if !c.is_ascii_digit() || in_name {
            in_name = c.is_ascii_alphanumeric() || c == '_';
            out.push(c);
            continue;
        }
        let hex = c == '0' && chars.peek() == Some(&'x');
        if hex {
            chars.next();
        }
        while chars.next_if(|d| if hex { d.is_ascii_hexdigit() } else { d.is_ascii_digit() }).is_some() {}
        out.push('n');
    }
    out
}

fn undecoded_key(e: DecodeError) -> String {
    match e {
        DecodeError::Unknown(f, code) => format!("{} {code:#x}", f.label()),
        DecodeError::Invalid(f, what) => format!("{} {what}", f.label()),
        DecodeError::Encoding(top) => format!("encoding {top:#04x}"),
        DecodeError::Truncated => "truncated".into(),
    }
}

/// Bytes a stream scan looks at before moving on, and the largest container it reads across a window's end.
const WINDOW: usize = 64 << 20;
pub const MAX_CONTAINER: usize = 16 << 20;

/// Why the translator doesn't take an operation alone in its plain form, or `None` when it does.
fn coverage(name: &str) -> Option<String> {
    let op = Op::ALL.iter().find(|op| op.name() == name)?;
    crate::translate::coverage::coverage(*op).err().map(|e| e.to_string())
}

fn size_class(len: usize) -> &'static str {
    match len {
        0 => "none",
        1..crate::container::STUB_BITCODE_BYTES => "stub",
        crate::container::STUB_BITCODE_BYTES..16384 => "under 16 KiB",
        16384..262144 => "16-256 KiB",
        _ => "256 KiB or more",
    }
}

fn find(hay: &[u8], needle: &[u8]) -> Option<usize> {
    hay.windows(needle.len()).position(|w| w == needle)
}

impl fmt::Display for Census {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut out = String::new();
        let failed: u64 = self.failed.values().sum();
        writeln!(
            out,
            "containers {} ({} duplicates), parsed {}, failed {}",
            self.containers,
            self.duplicates,
            self.containers - failed,
            failed
        )?;
        let line = |out: &mut String, title: &str, items: Vec<(String, u64)>| -> fmt::Result {
            if !items.is_empty() {
                let items: Vec<String> = items.into_iter().map(|(k, n)| format!("{k} {n}")).collect();
                writeln!(out, "{title}: {}", items.join(", "))?;
            }
            Ok(())
        };
        let pipelines_failed: u64 = self.pipeline_failed.values().sum();
        writeln!(
            out,
            "serialized pipelines {} ({} duplicates), parsed {}, failed {}; new programs in them {}",
            self.pipelines,
            self.pipeline_duplicates,
            self.pipelines - pipelines_failed,
            pipelines_failed,
            self.pipeline_programs,
        )?;
        line(&mut out, "serialized pipelines failed", self.pipeline_failed.iter().map(|(k, n)| (k.clone(), *n)).collect())?;
        line(&mut out, "forms", self.forms.iter().map(|(k, n)| (k.to_string(), *n)).collect())?;
        line(&mut out, "native programs", self.programs.iter().map(|(k, n)| (k.clone(), *n)).collect())?;
        line(&mut out, "bitcode", self.bitcode.iter().map(|(k, n)| (k.to_string(), *n)).collect())?;
        line(&mut out, "index kinds", self.index_kinds.iter().map(|(k, n)| (format!("{k:#04x}"), *n)).collect())?;
        line(&mut out, "pixel programs by patched render targets", self.export_patches.iter().map(|(k, n)| (k.to_string(), *n)).collect())?;
        line(&mut out, "failed", self.failed.iter().map(|(k, n)| (k.to_string(), *n)).collect())?;
        line(&mut out, "DXBC magic without a readable container", self.rejected.iter().map(|(k, n)| (k.to_string(), *n)).collect())?;
        if self.oversized > 0 {
            writeln!(out, "containers declaring over 16 MiB, not read: {}", self.oversized)?;
        }
        writeln!(out, "native programs found again with the same inputs to the translator, counted once: {}", self.program_duplicates)?;
        writeln!(out, "native code {} KiB", self.native_dwords * 4 / 1024)?;
        writeln!(out, "decoded: {} of {} native programs entirely", self.decoded_programs, self.native_programs)?;
        writeln!(out, "in blocks: {} ({} with loops, {} indexing registers)", self.in_blocks, self.with_loops, self.indexed)?;
        for (k, n) in &self.cfg_failed {
            writeln!(out, "  not in blocks, {k}: {n}")?;
        }
        writeln!(out, "translated: {} of {} native programs", self.translated, self.native_programs)?;
        if self.stand_in_layouts > 0 {
            writeln!(out, "  vertex programs with inputs given a stand-in input layout, translated or not: {}", self.stand_in_layouts)?;
        }
        let mut refused: Vec<_> = self.refused.iter().collect();
        refused.sort_by(|a, b| b.1.cmp(a.1).then(a.0.cmp(b.0)));
        for (k, n) in refused {
            writeln!(out, "  refused, {k}: {n} programs, {} instructions", self.refused_instructions.get(k).copied().unwrap_or(0))?;
        }
        let ms = |ns: u64| ns as f64 / 1e6;
        writeln!(
            out,
            "translation time: translated {:.0} ms (longest {:.1} ms), refused {:.0} ms (longest {:.1} ms)",
            ms(self.translated_ns.0),
            ms(self.translated_ns.1),
            ms(self.refused_ns.0),
            ms(self.refused_ns.1)
        )?;
        let mut slow: Vec<_> = self.refused_time.iter().collect();
        slow.sort_by(|a, b| b.1.0.cmp(&a.1.0).then(a.0.cmp(b.0)));
        for (k, (all, longest)) in slow.into_iter().take(30) {
            writeln!(
                out,
                "  refused time, {k}: {:.0} ms (longest {:.1} ms; a program counts under each of its reasons)",
                ms(*all),
                ms(*longest)
            )?;
        }
        if self.samples.0 > 0 {
            writeln!(
                out,
                "  samples translated: {} instructions in {} programs, an integer-format image read as its nearest texel, clamped",
                self.samples.0, self.samples.1
            )?;
        }
        let mut cross: Vec<_> = self.cross_half.iter().collect();
        cross.sort_by(|a, b| b.1.cmp(a.1).then(a.0.cmp(b.0)));
        if !cross.is_empty() {
            writeln!(out, "64-lane programs in blocks by what reaches across their halves:")?;
        }
        for (k, n) in cross {
            writeln!(out, "  {k}: {n}")?;
        }
        line(&mut out, "  each alone", self.cross_kinds.iter().map(|(k, n)| (k.clone(), *n)).collect())?;
        line(&mut out, "descriptor operands by origin", self.descriptors.iter().map(|(k, n)| (k.clone(), *n)).collect())?;
        line(&mut out, "hardware register accesses", self.hwregs.iter().map(|(k, n)| (k.clone(), *n)).collect())?;
        line(&mut out, "programs setting the flat scratch base", self.flat_scratch.iter().map(|(k, n)| (k.clone(), *n)).collect())?;
        let mut bad: Vec<_> = self.undecoded.iter().collect();
        bad.sort_by(|a, b| b.1.cmp(a.1).then(a.0.cmp(b.0)));
        for (k, (n, p)) in bad {
            writeln!(out, "  undecoded {k}: {n} words in {p} programs")?;
        }
        let mut ops: Vec<_> = self.ops.iter().collect();
        ops.sort_by(|a, b| b.1.cmp(a.1).then(a.0.cmp(b.0)));
        let verdicts: Vec<_> = ops.iter().map(|(name, _)| coverage(name)).collect();
        let total: u64 = ops.iter().map(|(_, (n, _))| n).sum();
        let taken: u64 = ops.iter().zip(&verdicts).filter(|(_, v)| v.is_none()).map(|((_, (n, _)), _)| n).sum();
        writeln!(
            out,
            "operations {} (instructions, programs, and whether the translator takes it alone): {} translated, {taken} of {total} \
             instructions",
            ops.len(),
            verdicts.iter().filter(|v| v.is_none()).count(),
        )?;
        for ((op, (n, p)), verdict) in ops.into_iter().zip(verdicts) {
            writeln!(out, "  {op} {n} {p} {}", verdict.as_deref().unwrap_or("translated"))?;
        }
        f.write_str(&out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::container::native::build::{Stage, fssm_blob, xbch};
    use crate::container::{HwStage, build, program};

    fn native_container(code: &[u32]) -> Vec<u8> {
        let packed = xbch(&fssm_blob(&[Stage::new(HwStage::Cs, code)]));
        let part = program::build::part(5, (6, 5), &program::build::bitcode(64), &[(0x0d, &packed)]);
        build::dxbc(&[(b"DXIL", &part)])
    }

    /// The census's text without its times, which differ from run to run.
    fn untimed(mut c: Census) -> String {
        c.translated_ns = (0, 0);
        c.refused_ns = (0, 0);
        c.refused_time.values_mut().for_each(|t| *t = (0, 0));
        c.to_string()
    }
    #[test]
    fn a_scan_finds_containers_between_other_bytes_and_counts_each_once() {
        let a = native_container(&[0xBF81_0000]);
        let b = native_container(&[0xC000_0000]);
        let pc = build::dxbc(&[(b"DXIL", &program::build::part(0, (6, 0), &program::build::bitcode(400), &[]))]);
        let mut file = b"header DXBC but not a container ".to_vec();
        for c in [&a, &b, &a, &pc] {
            file.extend_from_slice(c);
            file.extend_from_slice(b"padding");
        }
        let mut census = Census::default();
        census.scan(&file);
        assert_eq!((census.containers, census.duplicates), (3, 1));
        assert_eq!(census.forms.get("native"), Some(&2));
        assert_eq!(census.forms.get("dxil"), Some(&1));
        assert_eq!(census.programs.get("cs w64"), Some(&2));
        assert_eq!(census.index_kinds.get(&0x0d), Some(&2));
        assert_eq!(census.bitcode.get("stub"), Some(&2));
        assert_eq!(census.native_dwords, 2);
        assert_eq!((census.native_programs, census.decoded_programs), (2, 1));
        assert_eq!(census.cross_half.get("cs: none"), Some(&1));
        assert_eq!(census.ops.get("s_endpgm"), Some(&(1, 1)));
        assert_eq!(census.undecoded.get("encoding 0x30"), Some(&(1, 1)));
        assert_eq!(census.in_blocks, 1);
        assert_eq!(census.cfg_failed.get("undecoded encoding 0x30, after an undecoded word, quarter 1"), Some(&1));
        assert_eq!((census.translated, census.refused.values().sum::<u64>()), (1, 1));
        let text = census.to_string();
        assert!(
            text.contains("operations 1 (instructions, programs, and whether the translator takes it alone): 1 translated, 1 of 1"),
            "{text}"
        );
        assert!(text.contains("  s_endpgm 1 1 translated"), "{text}");
        assert!(text.starts_with("containers 3 (1 duplicates), parsed 3, failed 0"), "{text}");
    }

    #[test]
    fn serialized_pipelines_count_each_distinct_program_once_and_failures_by_reason() {
        let program = |code: &[u32]| Shader::parse(&native_container(code)).unwrap().native.remove(0);
        let (a, b) = (program(&[0xBF81_0000]), program(&[0xBF80_0000, 0xBF81_0000]));
        let mut census = Census::default();
        census.add_pipeline(b"one", |_| Ok(vec![(a.clone(), None)]));
        census.add_pipeline(b"one", |_| panic!("a file seen already isn't parsed again"));
        census.add_pipeline(b"two", |_| Ok(vec![(a.clone(), None), (b.clone(), None)]));
        census.add_pipeline(b"three", |_| Ok(vec![(a.clone(), Some(vec![(0, 0)]))]));
        census.add_pipeline(b"four", |_| Err("registers of 0x20 bytes, not 0x1c".into()));
        census.add_pipeline(b"five", |_| Err("registers of 0x24 bytes, not 0x1c".into()));
        census.pipeline_unread("a file over 16 MiB");
        assert_eq!((census.pipelines, census.pipeline_duplicates), (6, 1));
        assert_eq!((census.pipeline_programs, census.program_duplicates), (3, 1), "a with other links is its own");
        assert_eq!((census.native_programs, census.translated), (3, 3));
        assert_eq!(census.programs.get("cs w64"), Some(&3));
        census.scan(&native_container(&[0xBF81_0000]));
        census.scan(&native_container(&[0xBF81_0000, 0]));
        assert_eq!((census.containers, census.native_programs, census.program_duplicates), (2, 4, 2), "{census}");
        let text = census.to_string();
        assert!(text.contains("serialized pipelines 6 (1 duplicates), parsed 3, failed 3; new programs in them 3"), "{text}");
        assert!(text.contains("serialized pipelines failed: a file over n MiB 1, registers of n bytes, not n 2"), "{text}");
        assert!(text.contains("found again with the same inputs to the translator, counted once: 2"), "{text}");
        assert_eq!(without_numbers("a thread group of [0, 8, 1] at 0x1fA, 12"), "a thread group of [n, n, n] at n, n");
        assert_eq!(without_numbers("VS_RSRC1 = 0x3, GFX10 x2"), "VS_RSRC1 = n, GFX10 x2");
    }

    #[test]
    fn a_containers_vertex_program_with_inputs_fetches_through_a_stand_in_layout() {
        use crate::container::native::{Usage, VsInput, VsOutput};
        use crate::container::signature::Element;
        let inputs = (0..2).map(|k| VsInput { usage: Usage::Generic, row: k, mask: 0xF, vgpr: 4 + 4 * k }).collect();
        let outputs = vec![VsOutput { usage: Usage::Generic, row: 0, param: 0, per_primitive: false, fp16: false, pack2: false }];
        let n = NativeProgram {
            stage: crate::container::HwStage::Vs,
            wave: Wave::W64,
            vgprs: 256,
            sgprs: 106,
            lds_bytes: 0,
            layout: Vec::new(),
            used: Vec::new(),
            io: StageIo::Vs { inputs, outputs, clip_cntl: None },
            code: crate::testing::draw::console_fetch(1),
        };
        let element = |name: &str, register: u32, component_type: u32| Element {
            stream: 0,
            name: name.into(),
            semantic_index: 0,
            system_value: 0,
            component_type,
            register,
            mask: 0xF,
            rw_mask: 0xF,
            min_precision: 0,
        };
        let signature = Signature { elements: vec![element("POSITION", 0, 3), element("TEXCOORD", 1, 1)] };
        assert_eq!(stand_in(&signature).iter().map(|e| e.format).collect::<Vec<_>>(), [2, 3]);
        let mut census = Census::default();
        census.native(&n, None, Some(&signature));
        assert_eq!((census.translated, census.stand_in_layouts), (1, 1), "{census}");
        assert!(census.to_string().contains("vertex programs with inputs given a stand-in input layout, translated or not: 1"));
        let mut census = Census::default();
        census.native(&n, None, Some(&Signature::default()));
        assert_eq!((census.translated, census.stand_in_layouts), (0, 0), "{census}");
        assert!(census.refused.keys().any(|r| r.contains("no input layout")), "{census}");
        assert!(census.native(&n, None, Some(&signature)), "the same program with a layout is another translation");
        assert!(!census.native(&n, None, Some(&signature)));
        assert_eq!((census.translated, census.stand_in_layouts, census.program_duplicates), (1, 1, 1), "{census}");
    }

    #[test]
    fn a_lod_query_counts_its_sampler() {
        let mut a = crate::testing::Asm::new();
        a.image("image_get_lod", 0, 2, 8, 16, 3, 1);
        let mut census = Census::default();
        census.scan(&native_container(&a.finish()));
        let count = |kind: &str| census.descriptors.iter().filter(|(k, _)| k.starts_with(kind)).map(|(_, n)| n).sum::<u64>();
        assert_eq!((count("image T#"), count("sampler S#")), (1, 1), "{:?}", census.descriptors);
    }

    #[test]
    fn a_shell_is_its_own_form_and_a_wrong_turn_names_its_place() {
        let shell = build::dxbc(&[(b"DXIL", &program::build::part(0, (6, 6), b"NOBC", &[]))]);
        let mut census = Census::default();
        census.scan(&shell);
        assert_eq!((census.forms.get("shell"), census.failed.len()), (Some(&1), 0), "{census}");
        let nop = 0xBF80_0000;
        census.scan(&native_container(&[nop, nop, nop, 0xBE80_0300, 0xC000_0000, 0xBF81_0000]));
        assert!(census.cfg_failed.keys().any(|k| k.ends_with("after s_mov_b32, quarter 3")), "{:?}", census.cfg_failed);
    }

    #[test]
    fn containers_that_break_are_counted_by_reason() {
        let mut bad = native_container(&[1]);
        let at = bad.windows(4).position(|w| w == b"XBCH").unwrap();
        bad[at + 4] = 9;
        let mut census = Census::default();
        census.scan(&bad);
        assert_eq!(census.failed.get("XBCH version"), Some(&1));
    }

    #[test]
    fn a_broken_container_header_is_counted_not_dropped() {
        let mut bad = native_container(&[1]);
        bad[0x20] = 0xF0;
        let mut census = Census::default();
        census.scan(&bad);
        assert_eq!(census.containers, 0);
        assert_eq!(census.rejected.values().sum::<u64>(), 1, "{:?}", census.rejected);
        assert!(census.to_string().contains("DXBC magic without a readable container"));
    }

    #[test]
    fn a_stream_scan_finds_containers_across_window_ends() {
        let a = native_container(&[1, 2]);
        let b = native_container(&[3]);
        let mut data = vec![0u8; WINDOW - 5];
        data.extend_from_slice(&a);
        data.resize(2 * WINDOW + MAX_CONTAINER - 2, 0);
        data.extend_from_slice(&b);
        data.extend_from_slice(&[0; 17]);
        let mut streamed = Census::default();
        streamed.scan_reader(&data[..]).unwrap();
        let mut whole = Census::default();
        whole.scan(&data);
        assert_eq!(streamed.containers, 2);
        assert_eq!(untimed(streamed), untimed(whole));
    }

    #[test]
    fn a_container_over_the_limit_counts_the_same_streamed_or_whole() {
        let mut big = native_container(&[1]);
        let size = MAX_CONTAINER + 1;
        big[0x18..0x1c].copy_from_slice(&(size as u32).to_le_bytes());
        big.resize(size, 0);
        let mut data = vec![0u8; 100];
        data.extend_from_slice(&big);
        data.resize(WINDOW + MAX_CONTAINER + 100, 0);
        let mut streamed = Census::default();
        streamed.scan_reader(&data[..]).unwrap();
        let mut whole = Census::default();
        whole.scan(&data);
        assert_eq!((streamed.oversized, streamed.containers), (1, 0));
        assert!(streamed.rejected.is_empty());
        assert!(streamed.to_string().contains("containers declaring over 16 MiB, not read: 1"));
        assert_eq!(untimed(streamed), untimed(whole));
    }
}
