//! A pipeline's translation inputs as bytes, for the pipeline record: a [`NativeProgram`] as its pipeline took it, a vertex program's fetched [`Attribute`]s and the [`Known`] words a
//! bind read, written field for field and read back the same, so a warm-up translates what a run translated with none
//! of the title's memory. Every field is named where it is written, so a field added to one of these types fails to
//! build here until it is recorded too. Bytes that don't read back as one whole value are `None`, never a panic. Plain
//! Rust.

use xsemu_shader::container::native::{
    ComputeIo, ExportFormat, ExportPatch, MeshIo, PsInput, ResourceKind, RootParam, RootType, Usage, UsedResource, VsInput, VsOutput,
};
use xsemu_shader::container::{HwStage, NativeProgram, StageIo, Wave};
use xsemu_shader::translate::{Attribute, BufferPlace, Known};

/// Bytes written in order, little-endian.
#[derive(Default)]
pub struct Writer(pub Vec<u8>);

impl Writer {
    pub fn u8(&mut self, v: u8) {
        self.0.push(v);
    }

    pub fn bool(&mut self, v: bool) {
        self.u8(u8::from(v));
    }

    pub fn u16(&mut self, v: u16) {
        self.0.extend_from_slice(&v.to_le_bytes());
    }

    pub fn u32(&mut self, v: u32) {
        self.0.extend_from_slice(&v.to_le_bytes());
    }

    pub fn u64(&mut self, v: u64) {
        self.0.extend_from_slice(&v.to_le_bytes());
    }

    pub fn bytes(&mut self, v: &[u8]) {
        self.u32(v.len() as u32);
        self.0.extend_from_slice(v);
    }

    pub fn words(&mut self, v: &[u32]) {
        self.u32(v.len() as u32);
        for &w in v {
            self.u32(w);
        }
    }

    /// `items`' count, then each written by `f`.
    pub fn list<T>(&mut self, items: &[T], mut f: impl FnMut(&mut Self, &T)) {
        self.u32(items.len() as u32);
        for item in items {
            f(self, item);
        }
    }
}

/// Bytes read in order, little-endian; every read past the end is `None`.
pub struct Reader<'a> {
    b: &'a [u8],
    at: usize,
}

impl<'a> Reader<'a> {
    pub fn new(b: &'a [u8]) -> Self {
        Reader { b, at: 0 }
    }

    /// Whether every byte was read.
    pub fn done(&self) -> bool {
        self.at == self.b.len()
    }

    pub fn take(&mut self, n: usize) -> Option<&'a [u8]> {
        let s = self.b.get(self.at..self.at.checked_add(n)?)?;
        self.at += n;
        Some(s)
    }

    pub fn u8(&mut self) -> Option<u8> {
        Some(self.take(1)?[0])
    }

    pub fn bool(&mut self) -> Option<bool> {
        match self.u8()? {
            0 => Some(false),
            1 => Some(true),
            _ => None,
        }
    }

    pub fn u16(&mut self) -> Option<u16> {
        Some(u16::from_le_bytes(self.take(2)?.try_into().ok()?))
    }

    pub fn u32(&mut self) -> Option<u32> {
        Some(u32::from_le_bytes(self.take(4)?.try_into().ok()?))
    }

    pub fn u64(&mut self) -> Option<u64> {
        Some(u64::from_le_bytes(self.take(8)?.try_into().ok()?))
    }

    pub fn bytes(&mut self) -> Option<&'a [u8]> {
        let n = self.u32()? as usize;
        self.take(n)
    }

    pub fn words(&mut self) -> Option<Vec<u32>> {
        let n = self.count(4)?;
        (0..n).map(|_| self.u32()).collect()
    }

    /// A count of items of at least `size` bytes each, no more than the bytes left hold.
    fn count(&mut self, size: usize) -> Option<usize> {
        let n = self.u32()? as usize;
        (n.checked_mul(size.max(1))? <= self.b.len() - self.at).then_some(n)
    }

    /// A count of items of at least `size` bytes, then each read by `f`.
    pub fn list<T>(&mut self, size: usize, mut f: impl FnMut(&mut Self) -> Option<T>) -> Option<Vec<T>> {
        let n = self.count(size)?;
        (0..n).map(|_| f(self)).collect()
    }
}

fn index_of<T: PartialEq>(all: &[T], v: &T) -> u8 {
    all.iter().position(|a| a == v).expect("in the list") as u8
}

fn from_index<T: Copy>(all: &[T], i: u8) -> Option<T> {
    all.get(usize::from(i)).copied()
}

const WAVES: [Wave; 2] = [Wave::W32, Wave::W64];
const EXPORT_FORMATS: [ExportFormat; 10] = [
    ExportFormat::Zero,
    ExportFormat::R32,
    ExportFormat::Gr32,
    ExportFormat::Ar32,
    ExportFormat::Fp16,
    ExportFormat::Unorm16,
    ExportFormat::Snorm16,
    ExportFormat::Uint16,
    ExportFormat::Sint16,
    ExportFormat::Abgr32,
];

fn usage(w: &mut Writer, u: Usage) {
    match u {
        Usage::Generic => w.u16(0x100),
        Usage::ClipDistance => w.u16(0x101),
        Usage::Other(n) => w.u16(u16::from(n)),
    }
}

fn read_usage(r: &mut Reader<'_>) -> Option<Usage> {
    match r.u16()? {
        0x100 => Some(Usage::Generic),
        0x101 => Some(Usage::ClipDistance),
        n => Some(Usage::Other(u8::try_from(n).ok()?)),
    }
}

fn root_type(w: &mut Writer, t: RootType) {
    let (tag, n) = match t {
        RootType::Constants => (0, 0),
        RootType::Descriptor => (1, 0),
        RootType::Table => (2, 0),
        RootType::StaticSampler => (3, 0),
        RootType::ResourceHeap => (4, 0),
        RootType::SamplerHeap => (5, 0),
        RootType::VertexBuffers => (6, 0),
        RootType::BaseVertex => (7, 0),
        RootType::StartInstance => (8, 0),
        RootType::Other(n) => (9, n),
    };
    w.u8(tag);
    w.u32(n);
}

fn read_root_type(r: &mut Reader<'_>) -> Option<RootType> {
    let (tag, n) = (r.u8()?, r.u32()?);
    Some(match tag {
        0 => RootType::Constants,
        1 => RootType::Descriptor,
        2 => RootType::Table,
        3 => RootType::StaticSampler,
        4 => RootType::ResourceHeap,
        5 => RootType::SamplerHeap,
        6 => RootType::VertexBuffers,
        7 => RootType::BaseVertex,
        8 => RootType::StartInstance,
        9 => RootType::Other(n),
        _ => return None,
    })
}

fn resource_kind(w: &mut Writer, k: ResourceKind) {
    match k {
        ResourceKind::Srv => w.u16(0x100),
        ResourceKind::Sampler => w.u16(0x101),
        ResourceKind::Cbv => w.u16(0x102),
        ResourceKind::Uav => w.u16(0x103),
        ResourceKind::Other(n) => w.u16(u16::from(n)),
    }
}

fn read_resource_kind(r: &mut Reader<'_>) -> Option<ResourceKind> {
    Some(match r.u16()? {
        0x100 => ResourceKind::Srv,
        0x101 => ResourceKind::Sampler,
        0x102 => ResourceKind::Cbv,
        0x103 => ResourceKind::Uav,
        n => ResourceKind::Other(u8::try_from(n).ok()?),
    })
}

fn vs_output(w: &mut Writer, o: &VsOutput) {
    let VsOutput { usage: u, row, param, per_primitive, fp16, pack2 } = *o;
    usage(w, u);
    w.u8(row);
    w.u8(param);
    w.bool(per_primitive);
    w.bool(fp16);
    w.bool(pack2);
}

fn read_vs_output(r: &mut Reader<'_>) -> Option<VsOutput> {
    Some(VsOutput { usage: read_usage(r)?, row: r.u8()?, param: r.u8()?, per_primitive: r.bool()?, fp16: r.bool()?, pack2: r.bool()? })
}

fn io(w: &mut Writer, io: &StageIo) {
    match io {
        StageIo::Vs { inputs, outputs, clip_cntl } => {
            w.u8(0);
            w.list(inputs, |w, i| {
                let VsInput { usage: u, row, mask, vgpr } = *i;
                usage(w, u);
                w.u8(row);
                w.u8(mask);
                w.u8(vgpr);
            });
            w.list(outputs, vs_output);
            w.bool(clip_cntl.is_some());
            w.u32(clip_cntl.unwrap_or(0));
        }
        StageIo::Ps { inputs, input_addr, db_shader_control, patches, exports } => {
            w.u8(1);
            w.list(inputs, |w, i| {
                let PsInput { usage: u, row, mask, attr, flat, linear, fp16, pack2, row2 } = *i;
                usage(w, u);
                w.u8(row);
                w.u8(mask);
                w.u8(attr);
                w.bool(flat);
                w.bool(linear);
                w.bool(fp16);
                w.bool(pack2);
                w.u8(row2);
            });
            w.u32(*input_addr);
            w.u32(*db_shader_control);
            w.list(patches, |w, p| {
                let ExportPatch { render_target, at, variants } = p;
                w.u8(*render_target);
                w.u32(*at);
                w.list(variants, |w, v| w.words(v));
            });
            w.list(exports, |w, e| w.u8(index_of(&EXPORT_FORMATS, e)));
        }
        StageIo::Cs(ComputeIo { rsrc2, threads }) => {
            w.u8(2);
            w.u32(*rsrc2);
            threads.iter().for_each(|&t| w.u32(t));
        }
        StageIo::Ms(MeshIo { outputs, clip_cntl, threads, max_vertices, max_primitives, topology }) => {
            w.u8(3);
            w.list(outputs, vs_output);
            w.u32(*clip_cntl);
            w.u32(*threads);
            w.u32(*max_vertices);
            w.u32(*max_primitives);
            w.u8(*topology);
        }
        StageIo::Merged => w.u8(4),
    }
}

fn read_io(r: &mut Reader<'_>) -> Option<StageIo> {
    Some(match r.u8()? {
        0 => {
            let inputs = r.list(5, |r| Some(VsInput { usage: read_usage(r)?, row: r.u8()?, mask: r.u8()?, vgpr: r.u8()? }))?;
            let outputs = r.list(7, read_vs_output)?;
            let (some, clip) = (r.bool()?, r.u32()?);
            StageIo::Vs { inputs, outputs, clip_cntl: some.then_some(clip) }
        }
        1 => {
            let inputs = r.list(10, |r| {
                Some(PsInput {
                    usage: read_usage(r)?,
                    row: r.u8()?,
                    mask: r.u8()?,
                    attr: r.u8()?,
                    flat: r.bool()?,
                    linear: r.bool()?,
                    fp16: r.bool()?,
                    pack2: r.bool()?,
                    row2: r.u8()?,
                })
            })?;
            let (input_addr, db_shader_control) = (r.u32()?, r.u32()?);
            let patches = r.list(9, |r| {
                let (render_target, at) = (r.u8()?, r.u32()?);
                let variants = r.list(4, Reader::words)?.try_into().ok()?;
                Some(ExportPatch { render_target, at, variants })
            })?;
            let exports = r.list(1, |r| from_index(&EXPORT_FORMATS, r.u8()?))?.try_into().ok()?;
            StageIo::Ps { inputs, input_addr, db_shader_control, patches, exports }
        }
        2 => StageIo::Cs(ComputeIo { rsrc2: r.u32()?, threads: [r.u32()?, r.u32()?, r.u32()?] }),
        3 => StageIo::Ms(MeshIo {
            outputs: r.list(7, read_vs_output)?,
            clip_cntl: r.u32()?,
            threads: r.u32()?,
            max_vertices: r.u32()?,
            max_primitives: r.u32()?,
            topology: r.u8()?,
        }),
        4 => StageIo::Merged,
        _ => return None,
    })
}

/// Writes `p`, every field of it.
pub fn program(w: &mut Writer, p: &NativeProgram) {
    let NativeProgram { stage, wave, vgprs, sgprs, lds_bytes, layout, used, io: stage_io, code } = p;
    w.u8(index_of(&HwStage::ALL, stage));
    w.u8(index_of(&WAVES, wave));
    w.u16(*vgprs);
    w.u16(*sgprs);
    w.u32(*lds_bytes);
    w.list(layout, |w, p| {
        let RootParam { root, table_offset_dwords, sgprs, base_register, user_data, slot } = *p;
        root_type(w, root);
        w.u32(table_offset_dwords);
        w.u32(sgprs);
        w.u32(base_register);
        w.u8(user_data);
        w.u8(slot);
    });
    w.list(used, |w, u| {
        let UsedResource { kind, root, table_offset_dwords, lower_bound, stride, dwords, user_data, slot } = *u;
        resource_kind(w, kind);
        root_type(w, root);
        w.u32(table_offset_dwords);
        w.u32(lower_bound);
        w.u32(stride);
        w.u8(dwords);
        w.u8(user_data);
        w.u8(slot);
    });
    io(w, stage_io);
    w.words(code);
}

/// A program [`program`] wrote.
pub fn read_program(r: &mut Reader<'_>) -> Option<NativeProgram> {
    Some(NativeProgram {
        stage: from_index(&HwStage::ALL, r.u8()?)?,
        wave: from_index(&WAVES, r.u8()?)?,
        vgprs: r.u16()?,
        sgprs: r.u16()?,
        lds_bytes: r.u32()?,
        layout: r.list(19, |r| {
            Some(RootParam {
                root: read_root_type(r)?,
                table_offset_dwords: r.u32()?,
                sgprs: r.u32()?,
                base_register: r.u32()?,
                user_data: r.u8()?,
                slot: r.u8()?,
            })
        })?,
        used: r.list(22, |r| {
            Some(UsedResource {
                kind: read_resource_kind(r)?,
                root: read_root_type(r)?,
                table_offset_dwords: r.u32()?,
                lower_bound: r.u32()?,
                stride: r.u32()?,
                dwords: r.u8()?,
                user_data: r.u8()?,
                slot: r.u8()?,
            })
        })?,
        io: read_io(r)?,
        code: r.words()?,
    })
}

/// Writes `attributes`.
pub fn attributes(w: &mut Writer, attributes: &[Attribute]) {
    w.list(attributes, |w, a| {
        let Attribute { slot, offset, format, select, instance_rate } = *a;
        w.u8(slot);
        w.u32(offset);
        w.u8(format);
        select.iter().for_each(|&s| w.u8(s));
        w.bool(instance_rate.is_some());
        w.u32(instance_rate.unwrap_or(0));
    });
}

/// Attributes [`attributes`] wrote.
pub fn read_attributes(r: &mut Reader<'_>) -> Option<Vec<Attribute>> {
    r.list(15, |r| {
        let (slot, offset, format) = (r.u8()?, r.u32()?, r.u8()?);
        let select = [r.u8()?, r.u8()?, r.u8()?, r.u8()?];
        let (some, rate) = (r.bool()?, r.u32()?);
        Some(Attribute { slot, offset, format, select, instance_rate: some.then_some(rate) })
    })
}

fn place(w: &mut Writer, p: &BufferPlace) {
    let BufferPlace { param, offset } = *p;
    w.u32(param);
    w.u32(offset);
}

fn read_place(r: &mut Reader<'_>) -> Option<BufferPlace> {
    Some(BufferPlace { param: r.u32()?, offset: r.u32()? })
}

/// Writes `k`.
pub fn known(w: &mut Writer, k: &Known) {
    let Known { buffer_word3, buffer_runs, buffer_guarded, image_classes, image_guarded, images_apart } = k;
    w.list(buffer_word3, |w, (p, word)| {
        place(w, p);
        w.u32(*word);
    });
    w.list(buffer_runs, |w, (p, run)| {
        place(w, p);
        w.u8(*run);
    });
    w.list(buffer_guarded, place);
    w.list(image_classes, |w, &((k, offset), class)| {
        w.u32(k);
        w.u64(offset as u64);
        w.u8(class);
    });
    w.list(image_guarded, |w, &(k, offset)| {
        w.u32(k);
        w.u64(offset as u64);
    });
    w.bool(*images_apart);
}

/// What [`known`] wrote.
pub fn read_known(r: &mut Reader<'_>) -> Option<Known> {
    Some(Known {
        buffer_word3: r.list(12, |r| Some((read_place(r)?, r.u32()?)))?,
        buffer_runs: r.list(9, |r| Some((read_place(r)?, r.u8()?)))?,
        buffer_guarded: r.list(8, read_place)?,
        image_classes: r.list(13, |r| Some(((r.u32()?, r.u64()? as i64), r.u8()?)))?,
        image_guarded: r.list(12, |r| Some((r.u32()?, r.u64()? as i64)))?,
        images_apart: r.bool()?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn every_kind_of_program() -> Vec<NativeProgram> {
        let base = NativeProgram {
            stage: HwStage::Vs,
            wave: Wave::W64,
            vgprs: 37,
            sgprs: 90,
            lds_bytes: 4096,
            layout: vec![
                RootParam { root: RootType::Table, table_offset_dwords: 3, sgprs: 2, base_register: 7, user_data: 4, slot: 1 },
                RootParam { root: RootType::Other(0x1234_5678), table_offset_dwords: 0, sgprs: 1, base_register: 0, user_data: 0, slot: 9 },
            ],
            used: vec![UsedResource {
                kind: ResourceKind::Other(200),
                root: RootType::StaticSampler,
                table_offset_dwords: 1,
                lower_bound: 2,
                stride: 3,
                dwords: 8,
                user_data: 5,
                slot: 6,
            }],
            io: StageIo::Vs {
                inputs: vec![VsInput { usage: Usage::Other(3), row: 1, mask: 0xF, vgpr: 4 }],
                outputs: vec![VsOutput { usage: Usage::ClipDistance, row: 2, param: 3, per_primitive: true, fp16: false, pack2: true }],
                clip_cntl: Some(0xABCD),
            },
            code: vec![0xBF81_0000, 1, 2, 3],
        };
        let ps = StageIo::Ps {
            inputs: vec![PsInput {
                usage: Usage::Generic,
                row: 1,
                mask: 3,
                attr: 2,
                flat: true,
                linear: false,
                fp16: true,
                pack2: true,
                row2: 9,
            }],
            input_addr: 0x55,
            db_shader_control: 0x66,
            patches: vec![ExportPatch { render_target: 2, at: 17, variants: std::array::from_fn(|k| vec![k as u32; 2]) }],
            exports: std::array::from_fn(|k| EXPORT_FORMATS[k % EXPORT_FORMATS.len()]),
        };
        let ms = StageIo::Ms(MeshIo {
            outputs: vec![VsOutput { usage: Usage::Generic, row: 0, param: 0, per_primitive: false, fp16: true, pack2: false }],
            clip_cntl: 3,
            threads: 128,
            max_vertices: 64,
            max_primitives: 126,
            topology: 2,
        });
        let cs = StageIo::Cs(ComputeIo { rsrc2: 0x8_1234, threads: [8, 8, 1] });
        let mut all: Vec<NativeProgram> = [StageIo::Vs { inputs: vec![], outputs: vec![], clip_cntl: None }, ps, ms, cs, StageIo::Merged]
            .into_iter()
            .zip([HwStage::Vs, HwStage::Ps, HwStage::Ms, HwStage::Cs, HwStage::Gs])
            .map(|(io, stage)| NativeProgram { stage, io, ..base.clone() })
            .collect();
        all.push(base);
        all
    }

    #[test]
    fn every_program_reads_back_as_written() {
        for p in every_kind_of_program() {
            let mut w = Writer::default();
            program(&mut w, &p);
            let mut r = Reader::new(&w.0);
            assert_eq!(read_program(&mut r).as_ref(), Some(&p));
            assert!(r.done());
        }
    }

    #[test]
    fn attributes_and_known_words_read_back_as_written() {
        let a = vec![
            Attribute { slot: 1, offset: 12, format: 77, select: [4, 5, 6, 1], instance_rate: Some(2) },
            Attribute { slot: 0, offset: 0, format: 1, select: [4, 0, 0, 1], instance_rate: None },
        ];
        let k = Known {
            buffer_word3: vec![(BufferPlace { param: 2, offset: 16 }, 0x3004_DFAC)],
            buffer_runs: vec![(BufferPlace { param: 1, offset: 0 }, 3)],
            buffer_guarded: vec![BufferPlace { param: 3, offset: 32 }],
            image_classes: vec![((2, -16), 1), ((0, 64), 0)],
            image_guarded: vec![(2, -16)],
            images_apart: true,
        };
        let mut w = Writer::default();
        attributes(&mut w, &a);
        known(&mut w, &k);
        known(&mut w, &Known::default());
        let mut r = Reader::new(&w.0);
        assert_eq!(read_attributes(&mut r), Some(a));
        assert_eq!(read_known(&mut r), Some(k));
        assert_eq!(read_known(&mut r), Some(Known::default()));
        assert!(r.done());
    }

    #[test]
    fn cut_or_altered_bytes_never_panic_and_cuts_never_read() {
        for p in every_kind_of_program() {
            let mut w = Writer::default();
            program(&mut w, &p);
            for cut in 0..w.0.len() {
                assert_eq!(read_program(&mut Reader::new(&w.0[..cut])), None, "cut at {cut}");
            }
            for at in 0..w.0.len() {
                let mut b = w.0.clone();
                b[at] ^= 0xFF;
                let _ = read_program(&mut Reader::new(&b));
            }
        }
    }

    #[test]
    fn a_count_past_the_bytes_left_is_refused_before_anything_is_allocated() {
        let mut w = Writer::default();
        w.u32(u32::MAX);
        assert_eq!(Reader::new(&w.0).words(), None);
    }
}
