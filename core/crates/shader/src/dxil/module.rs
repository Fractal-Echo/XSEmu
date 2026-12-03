//! The LLVM 3.7 module DXIL is written in: interned types and constants, global variables, functions with bodies of
//! basic blocks, function attributes and metadata. Only what the emitter produces is modelled; [`super::bitcode`] writes
//! it.

use crate::hash::FxMap;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct TypeId(pub(super) u32);

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Type {
    Void,
    Int(u32),
    Half,
    Float,
    Double,
    Label,
    Metadata,
    Pointer(TypeId, u32),
    /// A named struct (`%dx.types.Handle`) or, without a name, a literal one.
    Struct(Option<String>, Vec<TypeId>),
    Array(u64, TypeId),
    Vector(u32, TypeId),
    Function(TypeId, Vec<TypeId>),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ConstId(pub(super) u32);
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct GlobalId(pub(super) u32);
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct FuncId(pub(super) u32);
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct InstId(pub(super) u32);
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct BlockId(pub(super) u32);
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct MdId(pub(super) u32);
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct AttrsId(pub(super) u32);

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Const {
    /// The value's bits, sign-extended from the type's width.
    Int(TypeId, i64),
    /// The value's IEEE bits at the type's width.
    Float(TypeId, u64),
    Null(TypeId),
    Undef(TypeId),
    Aggregate(TypeId, Vec<ConstId>),
}

/// An operand: anything with a value number.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Value {
    Global(GlobalId),
    Func(FuncId),
    Const(ConstId),
    Arg(u32),
    Inst(InstId),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BinOp {
    Add = 0,
    Sub = 1,
    Mul = 2,
    UDiv = 3,
    SDiv = 4,
    URem = 5,
    SRem = 6,
    Shl = 7,
    LShr = 8,
    AShr = 9,
    And = 10,
    Or = 11,
    Xor = 12,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CastOp {
    Trunc = 0,
    ZExt = 1,
    SExt = 2,
    FPToUI = 3,
    FPToSI = 4,
    UIToFP = 5,
    SIToFP = 6,
    FPTrunc = 7,
    FPExt = 8,
    BitCast = 11,
}

/// Comparison predicates with LLVM's numbers: floating ones below 16, integer ones from 32.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Pred {
    FFalse = 0,
    FOeq = 1,
    FOgt = 2,
    FOge = 3,
    FOlt = 4,
    FOle = 5,
    FOne = 6,
    FOrd = 7,
    FUno = 8,
    FUeq = 9,
    FUgt = 10,
    FUge = 11,
    FUlt = 12,
    FUle = 13,
    FUne = 14,
    FTrue = 15,
    IEq = 32,
    INe = 33,
    IUgt = 34,
    IUge = 35,
    IUlt = 36,
    IUle = 37,
    ISgt = 38,
    ISge = 39,
    ISlt = 40,
    ISle = 41,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RmwOp {
    Xchg = 0,
    Add = 1,
    Sub = 2,
    And = 3,
    Or = 5,
    Xor = 6,
    Max = 7,
    Min = 8,
    UMax = 9,
    UMin = 10,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Op {
    /// `flags`: nuw 1 and nsw 2 on integer operations, exact 1 on divisions and right shifts, fast-math bits on floating
    /// ones.
    Bin(BinOp, Value, Value, u8),
    Cast(CastOp, Value),
    Cmp(Pred, Value, Value),
    Select {
        cond: Value,
        then: Value,
        other: Value,
    },
    ExtractValue(Value, Vec<u32>),
    Call(FuncId, Vec<Value>),
    Alloca {
        ty: TypeId,
        count: Value,
        align: u32,
    },
    Load {
        ptr: Value,
        align: u32,
    },
    Store {
        ptr: Value,
        value: Value,
        align: u32,
    },
    Gep {
        inbounds: bool,
        ptr: Value,
        indices: Vec<Value>,
    },
    AtomicRmw {
        op: RmwOp,
        ptr: Value,
        value: Value,
    },
    CmpXchg {
        ptr: Value,
        cmp: Value,
        new: Value,
    },
    Phi(Vec<(Value, BlockId)>),
    Br(BlockId),
    CondBr {
        cond: Value,
        then: BlockId,
        other: BlockId,
    },
    Switch {
        value: Value,
        default: BlockId,
        cases: Vec<(ConstId, BlockId)>,
    },
    Ret(Option<Value>),
    Unreachable,
}

impl Op {
    pub fn is_terminator(&self) -> bool {
        matches!(self, Op::Br(_) | Op::CondBr { .. } | Op::Switch { .. } | Op::Ret(_) | Op::Unreachable)
    }
}

#[derive(Clone, Debug)]
pub struct Inst {
    pub op: Op,
    /// The result's type; void for instructions without one.
    pub ty: TypeId,
}

#[derive(Clone, Debug, Default)]
pub struct Body {
    pub insts: Vec<Inst>,
    /// Each block's instructions in order, the last its terminator. Block 0 is the entry.
    pub blocks: Vec<Vec<InstId>>,
}

#[derive(Clone, Debug)]
pub struct Function {
    pub name: String,
    /// The function type.
    pub ty: TypeId,
    pub attrs: Option<AttrsId>,
    pub body: Option<Body>,
}

#[derive(Clone, Debug)]
pub struct Global {
    pub name: String,
    pub ty: TypeId,
    pub addrspace: u32,
    pub constant: bool,
    pub init: Option<ConstId>,
    pub align: u32,
    pub internal: bool,
}

/// Function attributes with LLVM's attribute kind numbers, and DXIL's string attributes.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Attr {
    NoDuplicate = 12,
    NoInline = 14,
    NoUnwind = 18,
    ReadNone = 20,
    ReadOnly = 21,
    /// `waveops-include-helper-lanes` (shader model 6.7): a pixel shader's wave operations count its helper lanes.
    WaveOpsIncludeHelperLanes = 0x100,
    /// `fp32-denorm-mode` (shader model 6.2): fp32 denormals kept, or flushed to zero on input and output.
    Fp32DenormPreserve = 0x101,
    Fp32DenormFtz = 0x102,
}

impl Attr {
    /// The attribute's name and value, for one written as a string.
    pub fn string(self) -> Option<(&'static str, Option<&'static str>)> {
        match self {
            Attr::WaveOpsIncludeHelperLanes => Some(("waveops-include-helper-lanes", None)),
            Attr::Fp32DenormPreserve => Some(("fp32-denorm-mode", Some("preserve"))),
            Attr::Fp32DenormFtz => Some(("fp32-denorm-mode", Some("ftz"))),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Md {
    Str(String),
    /// A constant, global or function.
    Value(Value),
    Node(Vec<Option<MdId>>),
}

#[derive(Debug)]
pub struct Module {
    pub(super) types: Vec<Type>,
    type_ids: FxMap<Type, TypeId>,
    pub(super) consts: Vec<Const>,
    const_ids: FxMap<Const, ConstId>,
    pub(super) globals: Vec<Global>,
    pub(super) functions: Vec<Function>,
    function_ids: FxMap<String, FuncId>,
    pub(super) attrs: Vec<Vec<Attr>>,
    pub(super) metadata: Vec<Md>,
    md_ids: FxMap<Md, MdId>,
    pub(super) named: Vec<(String, Vec<MdId>)>,
}

pub const TRIPLE: &str = "dxil-ms-dx";
pub const DATALAYOUT: &str = "e-m:e-p:32:32-i1:32-i8:32-i16:32-i32:32-i64:64-f16:32-f32:32-f64:64-n8:16:32:64";

impl Default for Module {
    fn default() -> Self {
        Self::new()
    }
}

impl Module {
    pub fn new() -> Self {
        Module {
            types: Vec::new(),
            type_ids: FxMap::default(),
            consts: Vec::new(),
            const_ids: FxMap::default(),
            globals: Vec::new(),
            functions: Vec::new(),
            function_ids: FxMap::default(),
            attrs: Vec::new(),
            metadata: Vec::new(),
            md_ids: FxMap::default(),
            named: Vec::new(),
        }
    }

    pub fn ty(&mut self, ty: Type) -> TypeId {
        if let Some(&id) = self.type_ids.get(&ty) {
            return id;
        }
        let id = TypeId(self.types.len() as u32);
        self.types.push(ty.clone());
        self.type_ids.insert(ty, id);
        id
    }

    pub fn type_of_id(&self, id: TypeId) -> &Type {
        &self.types[id.0 as usize]
    }

    pub fn void(&mut self) -> TypeId {
        self.ty(Type::Void)
    }
    pub fn int(&mut self, bits: u32) -> TypeId {
        self.ty(Type::Int(bits))
    }
    pub fn float(&mut self) -> TypeId {
        self.ty(Type::Float)
    }
    pub fn pointer(&mut self, to: TypeId, addrspace: u32) -> TypeId {
        self.ty(Type::Pointer(to, addrspace))
    }

    pub fn constant(&mut self, c: Const) -> ConstId {
        if let Some(&id) = self.const_ids.get(&c) {
            return id;
        }
        let id = ConstId(self.consts.len() as u32);
        self.consts.push(c.clone());
        self.const_ids.insert(c, id);
        id
    }

    pub fn const_type(&self, id: ConstId) -> TypeId {
        match &self.consts[id.0 as usize] {
            Const::Int(t, _) | Const::Float(t, _) | Const::Null(t) | Const::Undef(t) | Const::Aggregate(t, _) => *t,
        }
    }

    /// An integer constant of `bits` bits.
    pub fn int_const(&mut self, bits: u32, v: i64) -> Value {
        let ty = self.int(bits);
        let v = if bits < 64 { (v << (64 - bits)) >> (64 - bits) } else { v };
        Value::Const(self.constant(Const::Int(ty, v)))
    }
    pub fn i32(&mut self, v: i64) -> Value {
        self.int_const(32, v)
    }
    pub fn i8(&mut self, v: i64) -> Value {
        self.int_const(8, v)
    }
    pub fn i1(&mut self, v: bool) -> Value {
        self.int_const(1, v.into())
    }
    pub fn f32(&mut self, v: f32) -> Value {
        let ty = self.float();
        Value::Const(self.constant(Const::Float(ty, v.to_bits().into())))
    }
    pub fn undef(&mut self, ty: TypeId) -> Value {
        Value::Const(self.constant(Const::Undef(ty)))
    }

    pub fn attrs(&mut self, set: &[Attr]) -> AttrsId {
        if let Some(i) = self.attrs.iter().position(|a| a == set) {
            return AttrsId(i as u32);
        }
        self.attrs.push(set.to_vec());
        AttrsId(self.attrs.len() as u32 - 1)
    }

    /// The function named `name`, declared with type `ret (params)` the first time it is asked for.
    pub fn declare(&mut self, name: &str, ret: TypeId, params: &[TypeId], attrs: &[Attr]) -> FuncId {
        if let Some(&id) = self.function_ids.get(name) {
            return id;
        }
        let ty = self.ty(Type::Function(ret, params.to_vec()));
        self.pointer(ty, 0);
        let attrs = (!attrs.is_empty()).then(|| self.attrs(attrs));
        let id = FuncId(self.functions.len() as u32);
        self.functions.push(Function { name: name.to_owned(), ty, attrs, body: None });
        self.function_ids.insert(name.to_owned(), id);
        id
    }

    /// `ty`'s id, where the module has it.
    pub fn type_id(&self, ty: &Type) -> Option<TypeId> {
        self.type_ids.get(ty).copied()
    }

    pub fn has_type(&self, ty: &Type) -> bool {
        self.type_ids.contains_key(ty)
    }

    /// Whether an instruction of a function's body gives a value of type `ty` or takes a constant of it.
    pub fn computes(&self, ty: &Type) -> bool {
        let Some(&id) = self.type_ids.get(ty) else { return false };
        let constant = |v: &Value| matches!(v, Value::Const(c) if self.const_type(*c) == id);
        self.any_placed(|_, i| {
            i.ty == id
                || match &i.op {
                    Op::Bin(_, a, b, _) | Op::Cmp(_, a, b) => constant(a) || constant(b),
                    Op::Cast(_, v) | Op::Store { value: v, .. } | Op::AtomicRmw { value: v, .. } => constant(v),
                    Op::Select { then, other, .. } => constant(then) || constant(other),
                    Op::Call(_, args) => args.iter().any(constant),
                    Op::CmpXchg { cmp, new, .. } => constant(cmp) || constant(new),
                    Op::Phi(incoming) => incoming.iter().any(|(v, _)| constant(v)),
                    _ => false,
                }
        })
    }

    /// Whether `pred` holds for an instruction in a block of a function's body, given the type of each of its operands.
    pub fn any_placed(&self, pred: impl Fn(&dyn Fn(Value) -> TypeId, &Inst) -> bool) -> bool {
        self.functions.iter().enumerate().filter_map(|(f, func)| Some((FuncId(f as u32), func.body.as_ref()?))).any(|(f, body)| {
            let type_of = |v: Value| self.value_type(Some((f, body)), v);
            body.blocks.iter().flatten().any(|i| pred(&type_of, &body.insts[i.0 as usize]))
        })
    }

    /// Whether a function declared without a body has a name `pred` accepts.
    pub fn declares(&self, pred: impl Fn(&str) -> bool) -> bool {
        self.functions.iter().any(|f| f.body.is_none() && pred(&f.name))
    }

    pub fn function(&self, id: FuncId) -> &Function {
        &self.functions[id.0 as usize]
    }

    pub fn global(&mut self, g: Global) -> GlobalId {
        self.pointer(g.ty, g.addrspace);
        self.globals.push(g);
        GlobalId(self.globals.len() as u32 - 1)
    }

    pub fn md(&mut self, md: Md) -> MdId {
        if let Some(&id) = self.md_ids.get(&md) {
            return id;
        }
        let id = MdId(self.metadata.len() as u32);
        self.metadata.push(md.clone());
        self.md_ids.insert(md, id);
        id
    }

    pub fn md_str(&mut self, s: &str) -> MdId {
        self.md(Md::Str(s.to_owned()))
    }
    pub fn md_value(&mut self, v: Value) -> MdId {
        self.md(Md::Value(v))
    }
    pub fn md_i32(&mut self, v: i64) -> MdId {
        let c = self.i32(v);
        self.md_value(c)
    }
    pub fn md_i8(&mut self, v: i64) -> MdId {
        let c = self.i8(v);
        self.md_value(c)
    }
    pub fn md_node(&mut self, ops: Vec<Option<MdId>>) -> MdId {
        self.md(Md::Node(ops))
    }
    pub fn named_md(&mut self, name: &str, nodes: Vec<MdId>) {
        self.named.push((name.to_owned(), nodes));
    }

    /// The type of `v`. Function arguments and instructions need the body they belong to.
    pub fn value_type(&self, body: Option<(FuncId, &Body)>, v: Value) -> TypeId {
        match v {
            Value::Const(c) => self.const_type(c),
            Value::Global(g) => {
                let g = &self.globals[g.0 as usize];
                self.type_ids[&Type::Pointer(g.ty, g.addrspace)]
            }
            Value::Func(f) => self.type_ids[&Type::Pointer(self.function(f).ty, 0)],
            Value::Arg(i) => {
                let (f, _) = body.expect("an argument outside a function");
                match self.type_of_id(self.function(f).ty) {
                    Type::Function(_, params) => params[i as usize],
                    _ => unreachable!("a function's type is a function type"),
                }
            }
            Value::Inst(i) => body.expect("an instruction outside a function").1.insts[i.0 as usize].ty,
        }
    }

    /// Starts the body of a function, defining it as `ret (params)` with `name`.
    pub fn define(&mut self, name: &str, ret: TypeId, params: &[TypeId], attrs: &[Attr]) -> Builder<'_> {
        let func = self.declare(name, ret, params, attrs);
        let body = Body { insts: Vec::new(), blocks: vec![Vec::new()] };
        Builder { module: self, func, body, block: BlockId(0), made: FxMap::default() }
    }
}

/// Builds one function's body; [`Builder::finish`] stores it in the module.
pub struct Builder<'m> {
    pub module: &'m mut Module,
    func: FuncId,
    body: Body,
    block: BlockId,
    /// The pure instructions made so far in each block, so a second one with the same operands in the same block is
    /// the first one again.
    made: FxMap<(BlockId, Pure), Value>,
}

/// A pure instruction's operation and operands, the key [`Builder::made`] finds it by.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum Pure {
    Bin(u8, Value, Value),
    Cast(u8, Value, TypeId),
    Cmp(u8, Value, Value),
    Select(Value, Value, Value),
    Extract(Value, u32),
}

impl Builder<'_> {
    pub fn func(&self) -> FuncId {
        self.func
    }

    pub fn new_block(&mut self) -> BlockId {
        self.body.blocks.push(Vec::new());
        BlockId(self.body.blocks.len() as u32 - 1)
    }

    pub fn at(&mut self, block: BlockId) {
        self.block = block;
    }

    pub fn current(&self) -> BlockId {
        self.block
    }

    pub fn type_of(&self, v: Value) -> TypeId {
        self.module.value_type(Some((self.func, &self.body)), v)
    }

    pub fn push(&mut self, op: Op, ty: TypeId) -> Value {
        let id = InstId(self.body.insts.len() as u32);
        self.body.insts.push(Inst { op, ty });
        self.body.blocks[self.block.0 as usize].push(id);
        Value::Inst(id)
    }

    /// `op`, or the same pure instruction made earlier in this block.
    fn pure(&mut self, key: Pure, op: Op, ty: TypeId) -> Value {
        if let Some(&v) = self.made.get(&(self.block, key)) {
            return v;
        }
        let v = self.push(op, ty);
        self.made.insert((self.block, key), v);
        v
    }

    /// The width and value (sign-extended from it) of an integer constant.
    fn int_of(&self, v: Value) -> Option<(u32, i64)> {
        let Value::Const(c) = v else { return None };
        match self.module.consts[c.0 as usize] {
            Const::Int(ty, i) => match self.module.type_of_id(ty) {
                Type::Int(bits) => Some((*bits, i)),
                _ => None,
            },
            _ => None,
        }
    }

    pub fn bin(&mut self, op: BinOp, a: Value, b: Value) -> Value {
        if let Some(v) = self.fold_bin(op, a, b) {
            return v;
        }
        let ty = self.type_of(a);
        self.pure(Pure::Bin(op as u8, a, b), Op::Bin(op, a, b, 0), ty)
    }

    /// `op` on two integer constants, or on one where the other leaves the result plain: what LLVM gives, and nothing
    /// where its result would be poison or undefined.
    fn fold_bin(&mut self, op: BinOp, a: Value, b: Value) -> Option<Value> {
        let (x, y) = (self.int_of(a), self.int_of(b));
        if let Some((bits, k)) = y {
            let ones = k == -1 || bits == 1 && k != 0;
            match op {
                BinOp::Add | BinOp::Sub | BinOp::Or | BinOp::Xor | BinOp::Shl | BinOp::LShr | BinOp::AShr if k == 0 => return Some(a),
                BinOp::Mul | BinOp::UDiv | BinOp::SDiv if k == 1 && bits > 1 => return Some(a),
                BinOp::And if ones => return Some(a),
                BinOp::And | BinOp::Mul if k == 0 => return Some(b),
                _ => {}
            }
        }
        if let Some((bits, k)) = x {
            let ones = k == -1 || bits == 1 && k != 0;
            match op {
                BinOp::Add | BinOp::Or | BinOp::Xor if k == 0 => return Some(b),
                BinOp::Mul if k == 1 && bits > 1 => return Some(b),
                BinOp::And if ones => return Some(b),
                BinOp::And | BinOp::Mul if k == 0 => return Some(a),
                _ => {}
            }
        }
        let ((bits, x), (_, y)) = (x?, y?);
        let mask = if bits == 64 { u64::MAX } else { (1u64 << bits) - 1 };
        let (ux, uy) = (x as u64 & mask, y as u64 & mask);
        let r: u64 = match op {
            BinOp::Add => ux.wrapping_add(uy),
            BinOp::Sub => ux.wrapping_sub(uy),
            BinOp::Mul => ux.wrapping_mul(uy),
            BinOp::And => ux & uy,
            BinOp::Or => ux | uy,
            BinOp::Xor => ux ^ uy,
            BinOp::UDiv if uy != 0 => ux / uy,
            BinOp::URem if uy != 0 => ux % uy,
            BinOp::SDiv if y != 0 && !(y == -1 && x == i64::MIN >> (64 - bits)) => (x / y) as u64,
            BinOp::SRem if y != 0 && !(y == -1 && x == i64::MIN >> (64 - bits)) => (x % y) as u64,
            BinOp::Shl if uy < u64::from(bits) => ux << uy,
            BinOp::LShr if uy < u64::from(bits) => ux >> uy,
            BinOp::AShr if uy < u64::from(bits) => (x >> uy) as u64,
            _ => return None,
        };
        Some(self.module.int_const(bits, r as i64))
    }

    pub fn cast(&mut self, op: CastOp, v: Value, to: TypeId) -> Value {
        if let (Some((bits, k)), Type::Int(to_bits)) = (self.int_of(v), self.module.type_of_id(to).clone()) {
            let folded = match op {
                CastOp::Trunc | CastOp::SExt => Some(k),
                CastOp::ZExt => Some((k as u64 & if bits == 64 { u64::MAX } else { (1u64 << bits) - 1 }) as i64),
                _ => None,
            };
            if let Some(k) = folded {
                return self.module.int_const(to_bits, k);
            }
        }
        self.pure(Pure::Cast(op as u8, v, to), Op::Cast(op, v), to)
    }

    pub fn cmp(&mut self, pred: Pred, a: Value, b: Value) -> Value {
        if let (Some((bits, x)), Some((_, y))) = (self.int_of(a), self.int_of(b)) {
            let mask = if bits == 64 { u64::MAX } else { (1u64 << bits) - 1 };
            let (ux, uy) = (x as u64 & mask, y as u64 & mask);
            let r = match pred {
                Pred::IEq => Some(x == y),
                Pred::INe => Some(x != y),
                Pred::IUgt => Some(ux > uy),
                Pred::IUge => Some(ux >= uy),
                Pred::IUlt => Some(ux < uy),
                Pred::IUle => Some(ux <= uy),
                Pred::ISgt => Some(x > y),
                Pred::ISge => Some(x >= y),
                Pred::ISlt => Some(x < y),
                Pred::ISle => Some(x <= y),
                _ => None,
            };
            if let Some(r) = r {
                return self.module.i1(r);
            }
        }
        let ty = self.module.int(1);
        self.pure(Pure::Cmp(pred as u8, a, b), Op::Cmp(pred, a, b), ty)
    }

    pub fn select(&mut self, cond: Value, then: Value, other: Value) -> Value {
        if then == other {
            return then;
        }
        if let Some((_, k)) = self.int_of(cond) {
            return if k != 0 { then } else { other };
        }
        let ty = self.type_of(then);
        self.pure(Pure::Select(cond, then, other), Op::Select { cond, then, other }, ty)
    }

    pub fn call(&mut self, f: FuncId, args: Vec<Value>) -> Value {
        let ret = match self.module.type_of_id(self.module.function(f).ty) {
            Type::Function(ret, _) => *ret,
            _ => unreachable!("a function's type is a function type"),
        };
        self.push(Op::Call(f, args), ret)
    }

    pub fn phi(&mut self, ty: TypeId, incoming: Vec<(Value, BlockId)>) -> Value {
        self.push(Op::Phi(incoming), ty)
    }

    /// A phi with no incoming edges yet at the start of `block`, after the phis already there, wherever the builder is.
    pub fn phi_at(&mut self, block: BlockId, ty: TypeId) -> Value {
        let id = InstId(self.body.insts.len() as u32);
        self.body.insts.push(Inst { op: Op::Phi(Vec::new()), ty });
        let insts = &self.body.blocks[block.0 as usize];
        let at = insts.iter().take_while(|i| matches!(self.body.insts[i.0 as usize].op, Op::Phi(_))).count();
        self.body.blocks[block.0 as usize].insert(at, id);
        Value::Inst(id)
    }

    /// Whether `block` already ends in a terminator.
    pub fn terminated(&self, block: BlockId) -> bool {
        self.body.blocks[block.0 as usize].last().is_some_and(|i| self.body.insts[i.0 as usize].op.is_terminator())
    }

    /// Adds an incoming edge to a phi made earlier, for loops whose back edge is built after the phi.
    pub fn add_incoming(&mut self, phi: Value, value: Value, from: BlockId) {
        if let Value::Inst(id) = phi
            && let Op::Phi(incoming) = &mut self.body.insts[id.0 as usize].op
        {
            incoming.push((value, from));
        }
    }

    pub fn alloca(&mut self, ty: TypeId, align: u32) -> Value {
        let count = self.module.i32(1);
        let ptr = self.module.pointer(ty, 0);
        self.push(Op::Alloca { ty, count, align }, ptr)
    }

    pub fn load(&mut self, ptr: Value, align: u32) -> Value {
        let ty = match self.module.type_of_id(self.type_of(ptr)) {
            Type::Pointer(to, _) => *to,
            _ => panic!("load from a value that isn't a pointer"),
        };
        self.push(Op::Load { ptr, align }, ty)
    }

    pub fn store(&mut self, ptr: Value, value: Value, align: u32) {
        let void = self.module.void();
        self.push(Op::Store { ptr, value, align }, void);
    }

    /// `getelementptr inbounds` with constant or dynamic indices into arrays and structs.
    pub fn gep(&mut self, ptr: Value, indices: Vec<Value>) -> Value {
        let (mut ty, space) = match self.module.type_of_id(self.type_of(ptr)) {
            Type::Pointer(to, space) => (*to, *space),
            _ => panic!("getelementptr on a value that isn't a pointer"),
        };
        for index in &indices[1..] {
            ty = match self.module.type_of_id(ty).clone() {
                Type::Array(_, e) | Type::Vector(_, e) => e,
                Type::Struct(_, fields) => match index {
                    Value::Const(c) => match self.module.consts[c.0 as usize] {
                        Const::Int(_, i) => fields[i as usize],
                        _ => panic!("a struct index that isn't an integer"),
                    },
                    _ => panic!("a struct index that isn't constant"),
                },
                _ => panic!("getelementptr into a scalar"),
            };
        }
        let result = self.module.pointer(ty, space);
        self.push(Op::Gep { inbounds: true, ptr, indices }, result)
    }

    pub fn atomic_rmw(&mut self, op: RmwOp, ptr: Value, value: Value) -> Value {
        let ty = self.type_of(value);
        self.push(Op::AtomicRmw { op, ptr, value }, ty)
    }

    /// An atomic compare-exchange: `{ the value before, whether it was cmp and so is now new }`.
    pub fn cmpxchg(&mut self, ptr: Value, cmp: Value, new: Value) -> Value {
        let ty = self.type_of(new);
        let i1 = self.module.int(1);
        let pair = self.module.ty(Type::Struct(None, vec![ty, i1]));
        self.push(Op::CmpXchg { ptr, cmp, new }, pair)
    }

    pub fn extract_value(&mut self, agg: Value, index: u32) -> Value {
        let ty = match self.module.type_of_id(self.type_of(agg)) {
            Type::Struct(_, fields) => fields[index as usize],
            Type::Array(_, e) => *e,
            _ => panic!("extractvalue from a scalar"),
        };
        self.pure(Pure::Extract(agg, index), Op::ExtractValue(agg, vec![index]), ty)
    }

    fn terminate(&mut self, op: Op) {
        let void = self.module.void();
        self.push(op, void);
    }

    pub fn br(&mut self, to: BlockId) {
        self.terminate(Op::Br(to));
    }

    pub fn cond_br(&mut self, cond: Value, then: BlockId, other: BlockId) {
        self.terminate(Op::CondBr { cond, then, other });
    }

    pub fn switch(&mut self, value: Value, default: BlockId, cases: Vec<(ConstId, BlockId)>) {
        self.terminate(Op::Switch { value, default, cases });
    }

    pub fn ret(&mut self, v: Option<Value>) {
        self.terminate(Op::Ret(v));
    }

    pub fn unreachable(&mut self) {
        self.terminate(Op::Unreachable);
    }

    pub fn finish(mut self) -> FuncId {
        self.drop_unused();
        self.module.functions[self.func.0 as usize].body = Some(self.body);
        self.func
    }

    /// Takes out the pure instructions nothing uses, until none is left: folding leaves some behind.
    fn drop_unused(&mut self) {
        loop {
            let mut used = vec![false; self.body.insts.len()];
            let mut mark = |v: &Value| {
                if let Value::Inst(id) = v {
                    used[id.0 as usize] = true;
                }
            };
            for i in self.body.blocks.iter().flatten() {
                match &self.body.insts[i.0 as usize].op {
                    Op::Bin(_, a, b, _) | Op::Cmp(_, a, b) => [a, b].into_iter().for_each(&mut mark),
                    Op::Cast(_, v) | Op::ExtractValue(v, _) | Op::Load { ptr: v, .. } => mark(v),
                    Op::Select { cond, then, other } => [cond, then, other].into_iter().for_each(&mut mark),
                    Op::Call(_, args) => args.iter().for_each(&mut mark),
                    Op::Alloca { count, .. } => mark(count),
                    Op::Store { ptr, value, .. } | Op::AtomicRmw { ptr, value, .. } => [ptr, value].into_iter().for_each(&mut mark),
                    Op::Gep { ptr, indices, .. } => std::iter::once(ptr).chain(indices).for_each(&mut mark),
                    Op::CmpXchg { ptr, cmp, new } => [ptr, cmp, new].into_iter().for_each(&mut mark),
                    Op::Phi(incoming) => incoming.iter().for_each(|(v, _)| mark(v)),
                    Op::CondBr { cond, .. } => mark(cond),
                    Op::Switch { value, .. } => mark(value),
                    Op::Ret(v) => v.iter().for_each(&mut mark),
                    Op::Br(_) | Op::Unreachable => {}
                }
            }
            let insts = &self.body.insts;
            let unused = |i: &InstId| {
                !used[i.0 as usize]
                    && matches!(insts[i.0 as usize].op, Op::Bin(..) | Op::Cast(..) | Op::Cmp(..) | Op::Select { .. } | Op::ExtractValue(..))
            };
            let before: usize = self.body.blocks.iter().map(Vec::len).sum();
            for block in &mut self.body.blocks {
                block.retain(|i| !unused(i));
            }
            if self.body.blocks.iter().map(Vec::len).sum::<usize>() == before {
                return;
            }
        }
    }
}
