//! The evaluator.
//!
//! Values are one of three things: a constant (an LLVM constant that names
//! no global), a pointer into an object of the memory model, or a value
//! only the running program has (an instruction of the trace).
//!
//! Memory is a set of objects (globals, stack slots, heap blocks, the
//! argument strings), each a run of bytes that are known, part of a known
//! pointer, part of a run-time value, or unknown. A known byte the running
//! program has not been given yet is "dirty"; dirty bytes are written out
//! before anything the evaluator does not model can read them.

use crate::die;
use crate::ir;
use llvm_sys::core::*;
use llvm_sys::prelude::*;
use llvm_sys::target::*;
use llvm_sys::{LLVMIntPredicate, LLVMLinkage, LLVMOpcode, LLVMTypeKind};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::rc::Rc;

type ObjId = u32;

#[derive(Clone, Copy, PartialEq)]
enum V {
    /// A constant that names no global.
    C(LLVMValueRef),
    /// Object and byte offset. May stand for a pointer or for the integer
    /// a pointer was cast to.
    P(ObjId, i64),
    /// A value of the running program.
    R(LLVMValueRef),
}

#[derive(Clone, Copy, PartialEq)]
enum B {
    K(u8),
    /// Byte `2` of a pointer to object `0` at offset `1`.
    P(ObjId, i64, u8),
    /// Byte `1` of the run-time value `0`, which is `2` bytes long.
    R(LLVMValueRef, u8, u8),
    /// The running program's memory holds it; the evaluator does not know.
    U,
    Undef,
}

#[derive(Clone, Copy, PartialEq)]
enum Kind {
    Global,
    Func,
    Alloca,
    Heap,
    Arg,
}

#[derive(Clone)]
struct Obj {
    kind: Kind,
    bytes: Vec<B>,
    dirty: Vec<bool>,
    any_dirty: bool,
    /// Code the evaluator does not model may hold a pointer to it.
    escaped: bool,
    read_only: bool,
    all_unknown: bool,
    dead: bool,
    /// The object's address in the running program; null for a stack slot
    /// of an evaluated call that has not needed one.
    rt: LLVMValueRef,
    align: u32,
}

enum Undo {
    Bytes(ObjId, usize, Vec<B>, Vec<bool>, bool),
    Whole(ObjId, Option<Box<Obj>>),
}

enum Stop {
    /// Evaluation of the current function cannot go on.
    Abort(String),
    /// The trace has ended (a call that does not return, or the entry's
    /// own return or hand-over).
    Halt,
}
type Res<T> = Result<T, Stop>;

fn abort<T>(why: &str) -> Res<T> {
    Err(Stop::Abort(why.to_string()))
}

enum Flow {
    Next,
    Jump(LLVMBasicBlockRef),
    Ret(Option<V>),
}

struct Reach {
    globals: Vec<LLVMValueRef>,
    all: bool,
}

struct Ev {
    m: LLVMModuleRef,
    ctx: LLVMContextRef,
    td: LLVMTargetDataRef,
    /// Emits the trace.
    b: LLVMBuilderRef,
    /// Emits stack slots into the entry block.
    ab: LLVMBuilderRef,
    i8t: LLVMTypeRef,
    i64t: LLVMTypeRef,
    ptrt: LLVMTypeRef,
    trace: LLVMBasicBlockRef,

    gid: HashMap<LLVMValueRef, ObjId>,
    gval: HashMap<ObjId, LLVMValueRef>,
    next_id: ObjId,
    writable: Vec<LLVMValueRef>,

    objs: HashMap<ObjId, Obj>,
    dirty_ids: Vec<ObjId>,
    escaped_ids: Vec<ObjId>,
    all_escaped: bool,
    journal: Vec<Undo>,
    speculating: u32,

    reach: HashMap<LLVMValueRef, Rc<Reach>>,
    insts: HashMap<LLVMBasicBlockRef, Rc<Vec<LLVMValueRef>>>,
    k_noreturn: u32,
    k_returns_twice: u32,

    steps: u64,
    budget: u64,
    residual: BTreeMap<String, u64>,
    aborted: BTreeMap<String, u64>,
    ending: String,
}

const MAX_DEPTH: u32 = 400;

pub unsafe fn specialize(m: LLVMModuleRef, entry: &str, argv: &[Vec<u8>]) -> String {
    let ctx = LLVMGetModuleContext(m);
    let centry = std::ffi::CString::new(entry).unwrap();
    let f = LLVMGetNamedFunction(m, centry.as_ptr());
    if f.is_null() || LLVMCountBasicBlocks(f) == 0 {
        die(&format!("no definition of {entry} in the module"));
    }
    if LLVMCountParams(f) < 2 {
        die(&format!("{entry} takes no argument vector"));
    }
    demote_entry(m, f);

    // The guard: the real argument vector is the one evaluated here.
    let mut text = format!(
        "target datalayout = \"{}\"\ntarget triple = \"{}\"\n",
        std::ffi::CStr::from_ptr(LLVMGetDataLayoutStr(m)).to_string_lossy(),
        std::ffi::CStr::from_ptr(LLVMGetTarget(m)).to_string_lossy()
    );
    text.push_str(
        "define i1 @mix.streq(ptr %a, ptr %b) {\ne:\n  br label %l\nl:\n  %i = phi i64 [ 0, %e ], [ %n, %c ]\n  %pa = getelementptr i8, ptr %a, i64 %i\n  %pb = getelementptr i8, ptr %b, i64 %i\n  %ca = load i8, ptr %pa\n  %cb = load i8, ptr %pb\n  %eq = icmp eq i8 %ca, %cb\n  br i1 %eq, label %c, label %no\nc:\n  %z = icmp eq i8 %ca, 0\n  %n = add i64 %i, 1\n  br i1 %z, label %yes, label %l\nyes:\n  ret i1 true\nno:\n  ret i1 false\n}\n",
    );
    for (i, a) in argv.iter().enumerate() {
        text.push_str(&format!(
            "@mix.arg{i} = private unnamed_addr constant [{} x i8] c\"{}\\00\"\n",
            a.len() + 1,
            ir::c_literal(a)
        ));
    }
    let argc_bits = LLVMGetIntTypeWidth(LLVMTypeOf(LLVMGetParam(f, 0)));
    text.push_str(&format!(
        "define i1 @mix.guard(i{argc_bits} %argc, ptr %argv) {{\n  %c = icmp eq i{argc_bits} %argc, {}\n  br i1 %c, label %a0, label %no\n",
        argv.len()
    ));
    for i in 0..argv.len() {
        text.push_str(&format!(
            "a{i}:\n  %p{i} = getelementptr ptr, ptr %argv, i64 {i}\n  %s{i} = load ptr, ptr %p{i}\n  %e{i} = call i1 @mix.streq(ptr %s{i}, ptr @mix.arg{i})\n  br i1 %e{i}, label %a{}, label %no\n",
            i + 1
        ));
    }
    text.push_str(&format!("a{}:\n  ret i1 true\nno:\n  ret i1 false\n}}\n", argv.len()));
    ir::link_text(m, &text);
    let guard = LLVMGetNamedFunction(m, c"mix.guard".as_ptr());
    LLVMSetLinkage(guard, LLVMLinkage::LLVMInternalLinkage);
    LLVMSetLinkage(LLVMGetNamedFunction(m, c"mix.streq".as_ptr()), LLVMLinkage::LLVMInternalLinkage);

    let b = LLVMCreateBuilderInContext(ctx);
    let ab = LLVMCreateBuilderInContext(ctx);
    let old_entry = LLVMGetEntryBasicBlock(f);
    let entry0 = LLVMInsertBasicBlockInContext(ctx, old_entry, c"mix.entry".as_ptr());
    let trace = LLVMAppendBasicBlockInContext(ctx, f, c"mix.trace".as_ptr());
    LLVMPositionBuilderAtEnd(ab, entry0);
    let mut slots = Vec::new();
    for i in ir::instructions(old_entry) {
        if LLVMGetInstructionOpcode(i) == LLVMOpcode::LLVMAlloca
            && !LLVMIsAConstantInt(LLVMGetOperand(i, 0)).is_null()
        {
            LLVMInstructionRemoveFromParent(i);
            LLVMInsertIntoBuilder(ab, i);
            slots.push(i);
        }
    }
    let mut gargs = [LLVMGetParam(f, 0), LLVMGetParam(f, 1)];
    let ok = LLVMBuildCall2(ab, LLVMGlobalGetValueType(guard), guard, gargs.as_mut_ptr(), 2, c"".as_ptr());
    LLVMBuildCondBr(ab, ok, trace, old_entry);
    LLVMPositionBuilderBefore(ab, ok);
    LLVMPositionBuilderAtEnd(b, trace);

    let mut ev = Ev {
        m,
        ctx,
        td: LLVMGetModuleDataLayout(m),
        b,
        ab,
        i8t: LLVMInt8TypeInContext(ctx),
        i64t: LLVMInt64TypeInContext(ctx),
        ptrt: LLVMPointerTypeInContext(ctx, 0),
        trace,
        gid: HashMap::new(),
        gval: HashMap::new(),
        next_id: 1,
        writable: Vec::new(),
        objs: HashMap::new(),
        dirty_ids: Vec::new(),
        escaped_ids: Vec::new(),
        all_escaped: false,
        journal: Vec::new(),
        speculating: 0,
        reach: HashMap::new(),
        insts: HashMap::new(),
        k_noreturn: ir::attr_kind("noreturn"),
        k_returns_twice: ir::attr_kind("returns_twice"),
        steps: 0,
        budget: std::env::var("MIX_BUDGET").ok().and_then(|s| s.parse().ok()).unwrap_or(200_000_000),
        residual: BTreeMap::new(),
        aborted: BTreeMap::new(),
        ending: String::new(),
    };
    for g in ir::globals(m) {
        if LLVMIsGlobalConstant(g) == 0 && LLVMIsThreadLocal(g) == 0 {
            ev.writable.push(g);
        }
    }
    ev.before_entry(f);

    // The arguments: the vector and its strings, as the guard found them.
    let mut env: HashMap<LLVMValueRef, V> = HashMap::new();
    let argc_ty = LLVMTypeOf(LLVMGetParam(f, 0));
    env.insert(LLVMGetParam(f, 0), V::C(LLVMConstInt(argc_ty, argv.len() as u64, 0)));
    let vec_id = ev.fresh();
    let mut vec_bytes = Vec::new();
    for (i, a) in argv.iter().enumerate() {
        let mut idx = [LLVMConstInt(ev.i64t, i as u64, 0)];
        let slot = LLVMBuildGEP2(b, ev.ptrt, LLVMGetParam(f, 1), idx.as_mut_ptr(), 1, c"".as_ptr());
        let s = LLVMBuildLoad2(b, ev.ptrt, slot, c"".as_ptr());
        let id = ev.fresh();
        let mut bytes: Vec<B> = a.iter().map(|&c| B::K(c)).collect();
        bytes.push(B::K(0));
        // The C library keeps the program's name: a pointer to the first.
        ev.insert(id, Obj::new(Kind::Arg, bytes, s, 1, i == 0));
        for k in 0..8 {
            vec_bytes.push(B::P(id, 0, k));
        }
    }
    vec_bytes.extend([B::K(0); 8]);
    ev.insert(vec_id, Obj::new(Kind::Arg, vec_bytes, LLVMGetParam(f, 1), 8, false));
    env.insert(LLVMGetParam(f, 1), V::P(vec_id, 0));
    for i in 2..LLVMCountParams(f) {
        env.insert(LLVMGetParam(f, i), V::R(LLVMGetParam(f, i)));
    }
    for s in slots {
        let size = LLVMABISizeOfType(ev.td, LLVMGetAllocatedType(s))
            * LLVMConstIntGetZExtValue(LLVMGetOperand(s, 0));
        let id = ev.fresh();
        ev.insert(id, Obj::new(Kind::Alloca, vec![B::Undef; size as usize], s, LLVMGetAlignment(s), false));
        env.insert(s, V::P(id, 0));
    }

    match ev.run(f, env, 0) {
        Ok(_) | Err(Stop::Halt) => {}
        Err(Stop::Abort(why)) => die(&format!("internal: abort left the entry: {why}")),
    }
    LLVMDisposeBuilder(b);
    LLVMDisposeBuilder(ab);

    let mut report = format!(
        "mix: {} instructions evaluated, {} left in the trace\nmix: the trace ends: {}\n",
        ev.steps,
        ir::instructions(trace).len(),
        ev.ending
    );
    for (name, n) in &ev.residual {
        report.push_str(&format!("mix: call left in place: {name} ({n})\n"));
    }
    for (why, n) in &ev.aborted {
        report.push_str(&format!("mix: not evaluated: {why} ({n})\n"));
    }
    report
}

/// Give every value of the entry function that lives across blocks a stack
/// slot, so that the original blocks can be entered from the trace with
/// nothing but memory to hand over.
unsafe fn demote_entry(m: LLVMModuleRef, f: LLVMValueRef) {
    let optnone = ir::attr_kind("optnone");
    let noinline = ir::attr_kind("noinline");
    let ctx = LLVMGetModuleContext(m);
    let idx = llvm_sys::LLVMAttributeFunctionIndex;
    let mut marked = Vec::new();
    for g in ir::functions(m) {
        if g == f || LLVMCountBasicBlocks(g) == 0 || ir::has_fn_attr(g, optnone) {
            continue;
        }
        let had_noinline = ir::has_fn_attr(g, noinline);
        LLVMAddAttributeAtIndex(g, idx, LLVMCreateEnumAttribute(ctx, optnone, 0));
        LLVMAddAttributeAtIndex(g, idx, LLVMCreateEnumAttribute(ctx, noinline, 0));
        marked.push((g, had_noinline));
    }
    ir::run_passes(m, "function(reg2mem)");
    for (g, had_noinline) in marked {
        LLVMRemoveEnumAttributeAtIndex(g, idx, optnone);
        if !had_noinline {
            LLVMRemoveEnumAttributeAtIndex(g, idx, noinline);
        }
    }
}

impl Obj {
    fn new(kind: Kind, bytes: Vec<B>, rt: LLVMValueRef, align: u32, escaped: bool) -> Obj {
        let n = bytes.len();
        Obj {
            kind,
            bytes,
            dirty: vec![false; n],
            any_dirty: false,
            escaped,
            read_only: false,
            all_unknown: false,
            dead: false,
            rt,
            align: align.max(1),
        }
    }
    fn visible(&self) -> bool {
        self.kind != Kind::Func && (self.kind == Kind::Global || !self.rt.is_null())
    }
}

unsafe fn const_int(v: V) -> Option<u64> {
    match v {
        V::C(c) if !LLVMIsAConstantInt(c).is_null() && LLVMGetIntTypeWidth(LLVMTypeOf(c)) <= 64 => {
            Some(LLVMConstIntGetZExtValue(c))
        }
        _ => None,
    }
}

unsafe fn const_sint(v: V) -> Option<i64> {
    match v {
        V::C(c) if !LLVMIsAConstantInt(c).is_null() && LLVMGetIntTypeWidth(LLVMTypeOf(c)) <= 64 => {
            Some(LLVMConstIntGetSExtValue(c))
        }
        _ => None,
    }
}

unsafe fn names_global(c: LLVMValueRef) -> bool {
    if !LLVMIsAGlobalValue(c).is_null() || !LLVMIsABlockAddress(c).is_null() {
        return true;
    }
    if LLVMIsAConstantExpr(c).is_null()
        && LLVMIsAConstantStruct(c).is_null()
        && LLVMIsAConstantArray(c).is_null()
        && LLVMIsAConstantVector(c).is_null()
    {
        return false;
    }
    (0..LLVMGetNumOperands(c)).any(|i| names_global(LLVMGetOperand(c, i as u32)))
}

impl Ev {
    fn fresh(&mut self) -> ObjId {
        self.next_id += 1;
        self.next_id
    }

    // ---- the journal -------------------------------------------------

    fn insert(&mut self, id: ObjId, o: Obj) {
        if o.escaped {
            self.escaped_ids.push(id);
        }
        let old = self.objs.insert(id, o);
        if self.speculating > 0 {
            self.journal.push(Undo::Whole(id, old.map(Box::new)));
        }
    }

    fn remove(&mut self, id: ObjId) {
        let old = self.objs.remove(&id);
        if self.speculating > 0 {
            self.journal.push(Undo::Whole(id, old.map(Box::new)));
        }
    }

    /// The object, about to be changed in some way other than a write of
    /// bytes.
    fn whole(&mut self, id: ObjId) -> &mut Obj {
        if self.speculating > 0 {
            let old = self.objs.get(&id).cloned().map(Box::new);
            self.journal.push(Undo::Whole(id, old));
        }
        self.objs.get_mut(&id).unwrap()
    }

    fn write(&mut self, id: ObjId, off: usize, new: &[B], dirty: bool) {
        let spec = self.speculating > 0;
        let o = self.objs.get_mut(&id).unwrap();
        if spec {
            self.journal.push(Undo::Bytes(
                id,
                off,
                o.bytes[off..off + new.len()].to_vec(),
                o.dirty[off..off + new.len()].to_vec(),
                o.any_dirty,
            ));
        }
        o.bytes[off..off + new.len()].copy_from_slice(new);
        for d in &mut o.dirty[off..off + new.len()] {
            *d = dirty;
        }
        o.all_unknown = false;
        if dirty && !o.any_dirty {
            o.any_dirty = true;
            self.dirty_ids.push(id);
        }
    }

    fn rollback(&mut self, mark: usize) {
        while self.journal.len() > mark {
            match self.journal.pop().unwrap() {
                Undo::Bytes(id, off, bytes, dirty, any) => {
                    if let Some(o) = self.objs.get_mut(&id) {
                        o.bytes[off..off + bytes.len()].copy_from_slice(&bytes);
                        o.dirty[off..off + dirty.len()].copy_from_slice(&dirty);
                        o.any_dirty = any;
                        if any {
                            self.dirty_ids.push(id);
                        }
                    }
                }
                Undo::Whole(id, old) => match old {
                    Some(o) => {
                        if o.any_dirty {
                            self.dirty_ids.push(id);
                        }
                        if o.escaped {
                            self.escaped_ids.push(id);
                        }
                        self.objs.insert(id, *o);
                    }
                    None => {
                        self.objs.remove(&id);
                    }
                },
            }
        }
    }

    // ---- globals -----------------------------------------------------

    fn global_id(&mut self, g: LLVMValueRef) -> ObjId {
        if let Some(&id) = self.gid.get(&g) {
            return id;
        }
        let id = self.fresh();
        self.gid.insert(g, id);
        self.gval.insert(id, g);
        id
    }

    /// Make sure the object exists; a global is built from its initializer
    /// the first time it is touched.
    unsafe fn ensure(&mut self, id: ObjId) -> Res<()> {
        if let Some(o) = self.objs.get(&id) {
            return if o.dead { abort("use of an object after its end") } else { Ok(()) };
        }
        let Some(&g) = self.gval.get(&id) else {
            return abort("use of an object after its end");
        };
        if !LLVMIsAFunction(g).is_null() {
            self.insert(id, Obj::new(Kind::Func, Vec::new(), g, 1, false));
            return Ok(());
        }
        let size = LLVMABISizeOfType(self.td, LLVMGlobalGetValueType(g)) as usize;
        let init = LLVMGetInitializer(g);
        let mut o = Obj::new(Kind::Global, vec![B::K(0); size], g, LLVMGetAlignment(g), false);
        if init.is_null() {
            o.bytes = vec![B::U; size];
            o.all_unknown = true;
            o.escaped = true;
        } else {
            self.init_bytes(init, &mut o.bytes, 0);
            o.read_only = LLVMIsGlobalConstant(g) != 0;
        }
        self.insert(id, o);
        Ok(())
    }

    unsafe fn init_bytes(&mut self, c: LLVMValueRef, out: &mut [B], at: usize) {
        let ty = LLVMTypeOf(c);
        let size = LLVMStoreSizeOfType(self.td, ty) as usize;
        if !LLVMIsAConstantAggregateZero(c).is_null() || !LLVMIsAConstantPointerNull(c).is_null() {
            return;
        }
        if !LLVMIsAUndefValue(c).is_null() {
            for b in &mut out[at..at + size] {
                *b = B::Undef;
            }
            return;
        }
        match LLVMGetTypeKind(ty) {
            LLVMTypeKind::LLVMStructTypeKind => {
                for i in 0..LLVMCountStructElementTypes(ty) {
                    let off = LLVMOffsetOfElement(self.td, ty, i) as usize;
                    self.init_bytes(LLVMGetAggregateElement(c, i), out, at + off);
                }
            }
            LLVMTypeKind::LLVMArrayTypeKind => {
                let step = LLVMABISizeOfType(self.td, LLVMGetElementType(ty)) as usize;
                for i in 0..LLVMGetArrayLength2(ty) as usize {
                    self.init_bytes(LLVMGetAggregateElement(c, i as u32), out, at + i * step);
                }
            }
            _ => match self.eval_const(c) {
                V::P(id, off) if size == 8 => {
                    for k in 0..8 {
                        out[at + k] = B::P(id, off, k as u8);
                    }
                }
                V::C(k) => match self.const_bytes(k, size) {
                    Some(bytes) => {
                        for (i, b) in bytes.into_iter().enumerate() {
                            out[at + i] = B::K(b);
                        }
                    }
                    None => out[at..at + size].fill(B::U),
                },
                _ => out[at..at + size].fill(B::U),
            },
        }
    }

    /// The bytes of a constant scalar, least significant first.
    unsafe fn const_bytes(&mut self, c: LLVMValueRef, size: usize) -> Option<Vec<u8>> {
        let ty = LLVMTypeOf(c);
        let c = match LLVMGetTypeKind(ty) {
            LLVMTypeKind::LLVMIntegerTypeKind => c,
            LLVMTypeKind::LLVMPointerTypeKind if !LLVMIsAConstantPointerNull(c).is_null() => {
                return Some(vec![0; size]);
            }
            LLVMTypeKind::LLVMFloatTypeKind | LLVMTypeKind::LLVMDoubleTypeKind => {
                let bits = LLVMSizeOfTypeInBits(self.td, ty) as u32;
                LLVMBuildBitCast(self.b, c, LLVMIntTypeInContext(self.ctx, bits), c"".as_ptr())
            }
            _ => return None,
        };
        if LLVMIsAConstantInt(c).is_null() {
            return None;
        }
        let bits = LLVMGetIntTypeWidth(LLVMTypeOf(c));
        let mut out = Vec::with_capacity(size);
        if bits <= 64 {
            out.extend_from_slice(&LLVMConstIntGetZExtValue(c).to_le_bytes()[..size.min(8)]);
        } else if bits <= 128 {
            let wide = LLVMTypeOf(c);
            let lo = LLVMBuildTrunc(self.b, c, self.i64t, c"".as_ptr());
            let sh = LLVMBuildLShr(self.b, c, LLVMConstInt(wide, 64, 0), c"".as_ptr());
            let hi = LLVMBuildTrunc(self.b, sh, self.i64t, c"".as_ptr());
            if LLVMIsAConstantInt(lo).is_null() || LLVMIsAConstantInt(hi).is_null() {
                return None;
            }
            out.extend_from_slice(&LLVMConstIntGetZExtValue(lo).to_le_bytes());
            out.extend_from_slice(&LLVMConstIntGetZExtValue(hi).to_le_bytes());
            out.truncate(size);
        } else {
            return None;
        }
        out.resize(size, 0);
        Some(out)
    }

    unsafe fn eval_const(&mut self, c: LLVMValueRef) -> V {
        if !LLVMIsAGlobalAlias(c).is_null() {
            return self.eval_const(LLVMAliasGetAliasee(c));
        }
        if !LLVMIsAGlobalVariable(c).is_null() {
            if LLVMIsThreadLocal(c) != 0 {
                return V::R(c);
            }
            return V::P(self.global_id(c), 0);
        }
        if !LLVMIsAFunction(c).is_null() {
            if LLVMGetLinkage(c) == LLVMLinkage::LLVMExternalWeakLinkage {
                return V::R(c);
            }
            return V::P(self.global_id(c), 0);
        }
        if !LLVMIsAConstantExpr(c).is_null() {
            use LLVMOpcode::*;
            let op = LLVMGetConstOpcode(c);
            let a = self.eval_const(LLVMGetOperand(c, 0));
            match (op, a) {
                (LLVMPtrToInt | LLVMIntToPtr | LLVMBitCast, V::P(..)) => return a,
                (LLVMGetElementPtr, V::P(id, off)) => {
                    let n = LLVMGetNumOperands(c) as u32;
                    let idx: Vec<V> = (1..n).map(|i| V::C(LLVMGetOperand(c, i))).collect();
                    if let Some(d) = self.gep_offset(LLVMGetGEPSourceElementType(c), &idx) {
                        return V::P(id, off + d);
                    }
                }
                (LLVMAdd | LLVMSub, V::P(id, off)) => {
                    if let Some(k) = const_sint(V::C(LLVMGetOperand(c, 1))) {
                        return V::P(id, if op == LLVMAdd { off + k } else { off - k });
                    }
                }
                _ => {}
            }
        }
        if names_global(c) {
            V::R(c)
        } else {
            V::C(c)
        }
    }

    unsafe fn gep_offset(&mut self, source: LLVMTypeRef, idx: &[V]) -> Option<i64> {
        let mut ty = source;
        let mut off = 0i64;
        for (n, &i) in idx.iter().enumerate() {
            let k = const_sint(i)?;
            if n == 0 {
                off += k * LLVMABISizeOfType(self.td, ty) as i64;
                continue;
            }
            match LLVMGetTypeKind(ty) {
                LLVMTypeKind::LLVMStructTypeKind => {
                    off += LLVMOffsetOfElement(self.td, ty, k as u32) as i64;
                    ty = LLVMStructGetTypeAtIndex(ty, k as u32);
                }
                LLVMTypeKind::LLVMArrayTypeKind | LLVMTypeKind::LLVMVectorTypeKind => {
                    ty = LLVMGetElementType(ty);
                    off += k * LLVMABISizeOfType(self.td, ty) as i64;
                }
                _ => return None,
            }
        }
        Some(off)
    }

    // ---- what code that is not evaluated can reach ---------------------

    unsafe fn collect(&mut self, c: LLVMValueRef, globals: &mut HashSet<LLVMValueRef>, funcs: &mut Vec<LLVMValueRef>) {
        if !LLVMIsAGlobalAlias(c).is_null() {
            return self.collect(LLVMAliasGetAliasee(c), globals, funcs);
        }
        if !LLVMIsAFunction(c).is_null() {
            funcs.push(c);
        } else if !LLVMIsAGlobalVariable(c).is_null() {
            if globals.insert(c) {
                let init = LLVMGetInitializer(c);
                if !init.is_null() {
                    self.collect(init, globals, funcs);
                }
            }
        } else if !LLVMIsAConstantExpr(c).is_null()
            || !LLVMIsAConstantStruct(c).is_null()
            || !LLVMIsAConstantArray(c).is_null()
            || !LLVMIsAConstantVector(c).is_null()
        {
            for i in 0..LLVMGetNumOperands(c) {
                self.collect(LLVMGetOperand(c, i as u32), globals, funcs);
            }
        }
    }

    /// The globals a function and everything it calls can name. `indirect`
    /// says what a call through a pointer may reach: everything, or (for
    /// the code that runs before the entry) nothing more.
    unsafe fn closure(&mut self, roots: &[LLVMValueRef], skip: LLVMValueRef, indirect_all: bool) -> Reach {
        let mut globals = HashSet::new();
        let mut seen = HashSet::new();
        let mut work: Vec<LLVMValueRef> = roots.to_vec();
        let mut all = false;
        while let Some(f) = work.pop() {
            if f == skip || !seen.insert(f) {
                continue;
            }
            if LLVMCountBasicBlocks(f) == 0 {
                if LLVMGetIntrinsicID(f) == 0 && indirect_all {
                    all = true;
                }
                continue;
            }
            for bb in ir::blocks(f) {
                for i in ir::instructions(bb) {
                    if LLVMGetInstructionOpcode(i) == LLVMOpcode::LLVMCall {
                        let callee = LLVMGetCalledValue(i);
                        if LLVMIsAFunction(callee).is_null()
                            && LLVMIsAInlineAsm(callee).is_null()
                            && LLVMIsAGlobalAlias(callee).is_null()
                            && indirect_all
                        {
                            all = true;
                        }
                    }
                    for k in 0..LLVMGetNumOperands(i) {
                        let op = LLVMGetOperand(i, k as u32);
                        if !LLVMIsAConstant(op).is_null() {
                            self.collect(op, &mut globals, &mut work);
                        }
                    }
                }
            }
        }
        Reach { globals: globals.into_iter().collect(), all }
    }

    unsafe fn reach_of(&mut self, f: LLVMValueRef) -> Rc<Reach> {
        if let Some(r) = self.reach.get(&f) {
            return r.clone();
        }
        let r = Rc::new(self.closure(&[f], std::ptr::null_mut(), true));
        self.reach.insert(f, r.clone());
        r
    }

    /// What the C library's start-up and the constructors may have written
    /// before the entry runs is unknown. Their calls through pointers are
    /// taken to reach the constructors and the entry only.
    unsafe fn before_entry(&mut self, entry: LLVMValueRef) {
        let mut roots = Vec::new();
        for f in ir::functions(self.m) {
            let n = ir::name(f);
            let n = n.rsplit_once("___").map(|(_, b)| b.to_string()).unwrap_or(n);
            if ["_start", "_start_c", "__libc_start_main", "libc_start_main_stage2", "__init_libc", "__libc_start_init"]
                .iter()
                .any(|s| n == *s || n.ends_with(&format!("_{s}")))
            {
                roots.push(f);
            }
        }
        let ctors = LLVMGetNamedGlobal(self.m, c"llvm.global_ctors".as_ptr());
        if !ctors.is_null() {
            let mut g = HashSet::new();
            self.collect(LLVMGetInitializer(ctors), &mut g, &mut roots);
        }
        let r = self.closure(&roots, entry, false);
        for g in r.globals {
            if LLVMIsGlobalConstant(g) != 0 || LLVMIsThreadLocal(g) != 0 {
                continue;
            }
            let id = self.global_id(g);
            let size = LLVMABISizeOfType(self.td, LLVMGlobalGetValueType(g)) as usize;
            let mut o = Obj::new(Kind::Global, vec![B::U; size], g, LLVMGetAlignment(g), true);
            o.all_unknown = true;
            self.insert(id, o);
        }
    }

    // ---- escape, flush, havoc ------------------------------------------

    /// Code that is not evaluated may now hold a pointer to the object, and
    /// through it to everything the object points to.
    unsafe fn escape(&mut self, id: ObjId) -> Res<()> {
        let mut work = vec![id];
        while let Some(id) = work.pop() {
            self.ensure(id)?;
            let o = &self.objs[&id];
            if o.escaped || o.read_only && o.kind == Kind::Global && false {
                continue;
            }
            if o.kind == Kind::Func {
                continue;
            }
            for b in &o.bytes {
                if let B::P(t, _, 0) = b {
                    work.push(*t);
                }
            }
            if o.rt.is_null() {
                self.materialize(id);
            }
            self.whole(id).escaped = true;
            self.escaped_ids.push(id);
        }
        Ok(())
    }

    unsafe fn materialize(&mut self, id: ObjId) {
        let size = self.objs[&id].bytes.len() as u64;
        let align = self.objs[&id].align;
        let a = LLVMBuildArrayAlloca(self.ab, self.i8t, LLVMConstInt(self.i64t, size.max(1), 0), c"mix.slot".as_ptr());
        LLVMSetAlignment(a, align);
        let o = self.whole(id);
        o.rt = a;
        if o.any_dirty {
            self.dirty_ids.push(id);
        }
    }

    /// The object's address in the running program.
    unsafe fn address(&mut self, id: ObjId, off: i64) -> LLVMValueRef {
        if self.objs[&id].rt.is_null() {
            self.materialize(id);
        }
        let base = self.objs[&id].rt;
        if off == 0 {
            return base;
        }
        let mut idx = [LLVMConstInt(self.i64t, off as u64, 1)];
        LLVMBuildGEP2(self.b, self.i8t, base, idx.as_mut_ptr(), 1, c"".as_ptr())
    }

    /// Write the object's dirty bytes into the running program's memory.
    unsafe fn flush(&mut self, id: ObjId) {
        let Some(o) = self.objs.get(&id) else { return };
        if !o.any_dirty || !o.visible() || o.dead {
            return;
        }
        let bytes = o.bytes.clone();
        let dirty = o.dirty.clone();
        let exposes = o.escaped || o.kind == Kind::Global;
        let n = bytes.len();
        let mut i = 0;
        while i < n {
            if !dirty[i] {
                i += 1;
                continue;
            }
            match bytes[i] {
                B::K(_) => {
                    let mut len = 1;
                    while len < 8 && i + len < n && dirty[i + len] && matches!(bytes[i + len], B::K(_)) {
                        len += 1;
                    }
                    let len = [8, 4, 2, 1].into_iter().find(|&w| w <= len).unwrap();
                    let mut v = 0u64;
                    for k in 0..len {
                        if let B::K(x) = bytes[i + k] {
                            v |= (x as u64) << (8 * k);
                        }
                    }
                    let ty = LLVMIntTypeInContext(self.ctx, 8 * len as u32);
                    let a = self.address(id, i as i64);
                    let s = LLVMBuildStore(self.b, LLVMConstInt(ty, v, 0), a);
                    LLVMSetAlignment(s, 1);
                    i += len;
                }
                B::P(t, off, 0) if i + 8 <= n && (1..8).all(|k| bytes[i + k] == B::P(t, off, k as u8) && dirty[i + k]) => {
                    if exposes {
                        let _ = self.escape(t);
                    }
                    let p = self.pointer(t, off);
                    let a = self.address(id, i as i64);
                    let s = LLVMBuildStore(self.b, p, a);
                    LLVMSetAlignment(s, 1);
                    i += 8;
                }
                B::R(v, 0, len) if i + len as usize <= n && (1..len).all(|k| bytes[i + k as usize] == B::R(v, k, len) && dirty[i + k as usize]) => {
                    let a = self.address(id, i as i64);
                    let s = LLVMBuildStore(self.b, v, a);
                    LLVMSetAlignment(s, 1);
                    i += len as usize;
                }
                B::P(t, off, k) => {
                    if exposes {
                        let _ = self.escape(t);
                    }
                    let p = self.pointer(t, off);
                    let w = LLVMBuildPtrToInt(self.b, p, self.i64t, c"".as_ptr());
                    self.store_byte_of(w, k, id, i);
                    i += 1;
                }
                B::R(v, k, _) => {
                    let ty = LLVMTypeOf(v);
                    let w = match LLVMGetTypeKind(ty) {
                        LLVMTypeKind::LLVMPointerTypeKind => LLVMBuildPtrToInt(self.b, v, self.i64t, c"".as_ptr()),
                        LLVMTypeKind::LLVMIntegerTypeKind => v,
                        _ => {
                            let bits = LLVMSizeOfTypeInBits(self.td, ty) as u32;
                            LLVMBuildBitCast(self.b, v, LLVMIntTypeInContext(self.ctx, bits), c"".as_ptr())
                        }
                    };
                    self.store_byte_of(w, k, id, i);
                    i += 1;
                }
                B::U | B::Undef => i += 1,
            }
        }
        let o = self.whole(id);
        o.dirty.fill(false);
        o.any_dirty = false;
    }

    unsafe fn store_byte_of(&mut self, wide: LLVMValueRef, k: u8, id: ObjId, at: usize) {
        let ty = LLVMTypeOf(wide);
        let sh = LLVMBuildLShr(self.b, wide, LLVMConstInt(ty, 8 * k as u64, 0), c"".as_ptr());
        let byte = if LLVMGetIntTypeWidth(ty) > 8 { LLVMBuildTrunc(self.b, sh, self.i8t, c"".as_ptr()) } else { sh };
        let a = self.address(id, at as i64);
        LLVMBuildStore(self.b, byte, a);
    }

    unsafe fn flush_all(&mut self) {
        // Writing a pointer out can give a stack slot its address, and
        // with it new dirty bytes: go round until nothing is left.
        while !self.dirty_ids.is_empty() {
            let ids = std::mem::take(&mut self.dirty_ids);
            for id in ids {
                self.flush(id);
            }
        }
    }

    /// Everything code that is not evaluated could have written is unknown
    /// from here on.
    unsafe fn havoc(&mut self) {
        let mut ids = std::mem::take(&mut self.escaped_ids);
        ids.sort_unstable();
        ids.dedup();
        for &id in &ids {
            let Some(o) = self.objs.get(&id) else { continue };
            if !o.escaped || o.all_unknown || o.read_only || o.dead || o.kind == Kind::Func {
                continue;
            }
            let o = self.whole(id);
            o.bytes.fill(B::U);
            o.dirty.fill(false);
            o.any_dirty = false;
            o.all_unknown = true;
        }
        self.escaped_ids = ids;
    }

    unsafe fn escape_reach(&mut self, r: Option<Rc<Reach>>) -> Res<()> {
        let all = r.as_ref().map(|r| r.all).unwrap_or(true);
        if all {
            if !self.all_escaped {
                for g in self.writable.clone() {
                    let id = self.global_id(g);
                    self.escape(id)?;
                }
                // Not journalled: a rolled-back call leaves the globals
                // escaped, which only loses knowledge.
                self.all_escaped = true;
            }
        } else if let Some(r) = r {
            for &g in &r.globals {
                if LLVMIsGlobalConstant(g) == 0 && LLVMIsThreadLocal(g) == 0 {
                    let id = self.global_id(g);
                    self.escape(id)?;
                }
            }
        }
        Ok(())
    }

    // ---- values ----------------------------------------------------------

    unsafe fn pointer(&mut self, id: ObjId, off: i64) -> LLVMValueRef {
        if let Some(&g) = self.gval.get(&id) {
            if off == 0 {
                return g;
            }
            let mut idx = [LLVMConstInt(self.i64t, off as u64, 1)];
            return LLVMBuildGEP2(self.b, self.i8t, g, idx.as_mut_ptr(), 1, c"".as_ptr());
        }
        self.address(id, off)
    }

    /// The value as an operand of an emitted instruction.
    unsafe fn mat(&mut self, v: V, ty: LLVMTypeRef) -> LLVMValueRef {
        match v {
            V::C(c) | V::R(c) => c,
            V::P(id, off) => {
                let p = self.pointer(id, off);
                if LLVMGetTypeKind(ty) == LLVMTypeKind::LLVMIntegerTypeKind {
                    LLVMBuildPtrToInt(self.b, p, ty, c"".as_ptr())
                } else {
                    p
                }
            }
        }
    }

    unsafe fn wrap(&self, v: LLVMValueRef) -> V {
        if LLVMIsAConstant(v).is_null() {
            V::R(v)
        } else {
            V::C(v)
        }
    }

    unsafe fn opnd(&mut self, env: &HashMap<LLVMValueRef, V>, v: LLVMValueRef) -> V {
        if let Some(&x) = env.get(&v) {
            return x;
        }
        if !LLVMIsAConstant(v).is_null() {
            return self.eval_const(v);
        }
        V::R(v)
    }

    /// Emit a copy of the instruction with its operands as they are now.
    unsafe fn emit(&mut self, i: LLVMValueRef, env: &HashMap<LLVMValueRef, V>, escape: bool) -> Res<LLVMValueRef> {
        let n = LLVMGetNumOperands(i) as u32;
        let mut ops = Vec::with_capacity(n as usize);
        for k in 0..n {
            let op = LLVMGetOperand(i, k);
            if LLVMValueIsBasicBlock(op) != 0 || LLVMGetTypeKind(LLVMTypeOf(op)) == LLVMTypeKind::LLVMMetadataTypeKind || !LLVMIsAInlineAsm(op).is_null() {
                ops.push(op);
                continue;
            }
            let v = self.opnd(env, op);
            if let (V::P(id, _), true) = (v, escape) {
                self.ensure(id)?;
                self.escape(id)?;
            }
            ops.push(self.mat(v, LLVMTypeOf(op)));
        }
        let c = LLVMInstructionClone(i);
        for (k, op) in ops.into_iter().enumerate() {
            LLVMSetOperand(c, k as u32, op);
        }
        LLVMInsertIntoBuilder(self.b, c);
        Ok(c)
    }

    // ---- memory ----------------------------------------------------------

    unsafe fn check(&mut self, id: ObjId, off: i64, size: usize) -> Res<()> {
        self.ensure(id)?;
        let o = &self.objs[&id];
        if o.kind == Kind::Func || off < 0 || off as usize + size > o.bytes.len() {
            return abort("access outside an object");
        }
        Ok(())
    }

    unsafe fn load(&mut self, id: ObjId, off: i64, ty: LLVMTypeRef) -> Res<V> {
        let size = LLVMStoreSizeOfType(self.td, ty) as usize;
        self.check(id, off, size)?;
        let at = off as usize;
        let bytes = &self.objs[&id].bytes[at..at + size];
        let kind = LLVMGetTypeKind(ty);
        if bytes.iter().all(|b| matches!(b, B::K(_) | B::Undef)) && size <= 16 {
            if bytes.iter().all(|b| *b == B::Undef) {
                return Ok(V::C(LLVMGetUndef(ty)));
            }
            let mut v = 0u128;
            for (k, b) in bytes.iter().enumerate() {
                if let B::K(x) = b {
                    v |= (*x as u128) << (8 * k);
                }
            }
            let bits = LLVMSizeOfTypeInBits(self.td, ty) as u32;
            let ity = LLVMIntTypeInContext(self.ctx, bits);
            let words = [v as u64, (v >> 64) as u64];
            let c = LLVMConstIntOfArbitraryPrecision(LLVMIntTypeInContext(self.ctx, 8 * size as u32), 2, words.as_ptr());
            let c = if bits < 8 * size as u32 { LLVMBuildTrunc(self.b, c, ity, c"".as_ptr()) } else { c };
            let c = match kind {
                LLVMTypeKind::LLVMIntegerTypeKind => Some(c),
                LLVMTypeKind::LLVMPointerTypeKind => Some(if v == 0 { LLVMConstNull(ty) } else { LLVMConstIntToPtr(c, ty) }),
                LLVMTypeKind::LLVMFloatTypeKind | LLVMTypeKind::LLVMDoubleTypeKind => {
                    Some(LLVMBuildBitCast(self.b, c, ty, c"".as_ptr()))
                }
                _ => None,
            };
            if let Some(c) = c {
                if !LLVMIsAConstant(c).is_null() {
                    return Ok(V::C(c));
                }
            }
        }
        if size == 8 && matches!(kind, LLVMTypeKind::LLVMPointerTypeKind | LLVMTypeKind::LLVMIntegerTypeKind) {
            if let B::P(t, o, 0) = bytes[0] {
                if (1..8).all(|k| bytes[k] == B::P(t, o, k as u8)) {
                    return Ok(V::P(t, o));
                }
            }
        }
        if let B::R(v, 0, n) = bytes[0] {
            if n as usize == size && LLVMTypeOf(v) == ty && (1..size).all(|k| bytes[k] == B::R(v, k as u8, n)) {
                return Ok(V::R(v));
            }
        }
        // The running program has to be asked.
        self.flush(id);
        let a = self.address(id, off);
        let l = LLVMBuildLoad2(self.b, ty, a, c"".as_ptr());
        LLVMSetAlignment(l, 1);
        if size <= 255 && self.objs[&id].visible() {
            let new: Vec<B> = (0..size).map(|k| B::R(l, k as u8, size as u8)).collect();
            self.write(id, at, &new, false);
        }
        Ok(V::R(l))
    }

    unsafe fn store(&mut self, id: ObjId, off: i64, v: V, ty: LLVMTypeRef) -> Res<()> {
        let size = LLVMStoreSizeOfType(self.td, ty) as usize;
        self.check(id, off, size)?;
        if self.objs[&id].read_only {
            return abort("write to a constant");
        }
        let at = off as usize;
        match v {
            V::P(t, o) if size == 8 => {
                let new: Vec<B> = (0..8).map(|k| B::P(t, o, k)).collect();
                self.write(id, at, &new, true);
                let target = &self.objs[&id];
                if target.escaped || target.kind == Kind::Global {
                    self.escape(t)?;
                }
            }
            V::C(c) if !LLVMIsAUndefValue(c).is_null() => {
                self.write(id, at, &vec![B::Undef; size], false);
            }
            V::C(c) => match self.const_bytes(c, size) {
                Some(bytes) => {
                    let new: Vec<B> = bytes.into_iter().map(B::K).collect();
                    self.write(id, at, &new, true);
                }
                None => self.store_rt(id, off, c, size),
            },
            V::P(..) | V::R(_) => {
                let val = self.mat(v, ty);
                if let V::P(t, _) = v {
                    self.escape(t)?;
                }
                if size <= 255 {
                    let new: Vec<B> = (0..size).map(|k| B::R(val, k as u8, size as u8)).collect();
                    if self.objs[&id].visible() {
                        let a = self.address(id, off);
                        let s = LLVMBuildStore(self.b, val, a);
                        LLVMSetAlignment(s, 1);
                        self.write(id, at, &new, false);
                    } else {
                        self.write(id, at, &new, true);
                    }
                } else {
                    self.store_rt(id, off, val, size);
                }
            }
        }
        Ok(())
    }

    unsafe fn store_rt(&mut self, id: ObjId, off: i64, val: LLVMValueRef, size: usize) {
        let a = self.address(id, off);
        let s = LLVMBuildStore(self.b, val, a);
        LLVMSetAlignment(s, 1);
        self.write(id, off as usize, &vec![B::U; size], false);
    }

    // ---- instructions ----------------------------------------------------

    unsafe fn insts_of(&mut self, bb: LLVMBasicBlockRef) -> Rc<Vec<LLVMValueRef>> {
        if let Some(v) = self.insts.get(&bb) {
            return v.clone();
        }
        let v = Rc::new(ir::instructions(bb));
        self.insts.insert(bb, v.clone());
        v
    }

    unsafe fn run(&mut self, f: LLVMValueRef, mut env: HashMap<LLVMValueRef, V>, depth: u32) -> Res<Option<V>> {
        let mut bb = LLVMGetEntryBasicBlock(f);
        if depth == 0 {
            // The entry block is the guard now; the body starts after it.
            bb = LLVMGetNextBasicBlock(bb);
        }
        let mut prev: LLVMBasicBlockRef = std::ptr::null_mut();
        let mut slots: Vec<ObjId> = Vec::new();
        loop {
            let insts = self.insts_of(bb);
            let mut phis = Vec::new();
            for &i in insts.iter() {
                if LLVMGetInstructionOpcode(i) != LLVMOpcode::LLVMPHI {
                    break;
                }
                let k = (0..LLVMCountIncoming(i)).find(|&k| LLVMGetIncomingBlock(i, k) == prev);
                let Some(k) = k else { return abort("phi without the edge taken") };
                phis.push((i, self.opnd(&env, LLVMGetIncomingValue(i, k))));
            }
            let first = phis.len();
            env.extend(phis);
            let mut next = None;
            for (n, &i) in insts.iter().enumerate().skip(first) {
                self.steps += 1;
                let r = if self.steps > self.budget {
                    abort("the evaluation budget is spent")
                } else {
                    self.step(i, &mut env, depth, &mut slots)
                };
                match r {
                    Ok(Flow::Next) => {}
                    Ok(Flow::Jump(b)) => {
                        next = Some(b);
                        break;
                    }
                    Ok(Flow::Ret(v)) => {
                        if depth == 0 {
                            self.flush_all();
                            match v {
                                Some(v) => LLVMBuildRet(self.b, self.mat(v, LLVMTypeOf(LLVMGetOperand(i, 0)))),
                                None => LLVMBuildRetVoid(self.b),
                            };
                            self.ending = "the entry returns".to_string();
                            return Err(Stop::Halt);
                        }
                        for id in slots {
                            if self.objs.get(&id).map(|o| o.rt.is_null()).unwrap_or(false) {
                                self.remove(id);
                            }
                        }
                        return Ok(v);
                    }
                    Err(Stop::Abort(why)) if depth == 0 => {
                        self.hand_over(&insts[n..], &mut env)?;
                        self.ending = format!("hands over to the original code in {}: {why}", ir::name(f));
                        return Err(Stop::Halt);
                    }
                    Err(e) => return Err(e),
                }
            }
            prev = bb;
            bb = next.expect("block without a terminator");
        }
    }

    /// Leave the trace: write memory out, emit the rest of the block as it
    /// stands, and let its terminator enter the original blocks.
    unsafe fn hand_over(&mut self, rest: &[LLVMValueRef], env: &mut HashMap<LLVMValueRef, V>) -> Res<()> {
        self.flush_all();
        for &i in rest {
            let c = self.emit(i, env, true)?;
            self.flush_all();
            env.insert(i, V::R(c));
        }
        Ok(())
    }

    unsafe fn step(&mut self, i: LLVMValueRef, env: &mut HashMap<LLVMValueRef, V>, depth: u32, slots: &mut Vec<ObjId>) -> Res<Flow> {
        use LLVMOpcode::*;
        let op = LLVMGetInstructionOpcode(i);
        let val = match op {
            LLVMBr => {
                if LLVMIsConditional(i) == 0 {
                    return Ok(Flow::Jump(LLVMValueAsBasicBlock(LLVMGetOperand(i, 0))));
                }
                let c = self.opnd(env, LLVMGetCondition(i));
                return match const_int(c) {
                    Some(c) => Ok(Flow::Jump(LLVMGetSuccessor(i, if c != 0 { 0 } else { 1 }))),
                    None => abort("a branch on a value known only when the program runs"),
                };
            }
            LLVMSwitch => {
                let c = self.opnd(env, LLVMGetOperand(i, 0));
                let Some(c) = const_int(c) else {
                    return abort("a switch on a value known only when the program runs");
                };
                let mut dest = LLVMGetSwitchDefaultDest(i);
                let n = LLVMGetNumOperands(i) as u32;
                let mut k = 2;
                while k + 1 < n {
                    if LLVMConstIntGetZExtValue(LLVMGetOperand(i, k)) == c {
                        dest = LLVMValueAsBasicBlock(LLVMGetOperand(i, k + 1));
                        break;
                    }
                    k += 2;
                }
                return Ok(Flow::Jump(dest));
            }
            LLVMRet => {
                return Ok(Flow::Ret(if LLVMGetNumOperands(i) == 0 {
                    None
                } else {
                    Some(self.opnd(env, LLVMGetOperand(i, 0)))
                }));
            }
            LLVMUnreachable => return abort("reaches code marked unreachable"),
            LLVMAlloca => {
                if depth == 0 {
                    return abort("a stack slot of run-time size in the entry");
                }
                let n = self.opnd(env, LLVMGetOperand(i, 0));
                let Some(n) = const_int(n) else { return abort("a stack slot of unknown size") };
                let size = LLVMABISizeOfType(self.td, LLVMGetAllocatedType(i)) * n;
                let id = self.fresh();
                self.insert(id, Obj::new(Kind::Alloca, vec![B::Undef; size as usize], std::ptr::null_mut(), LLVMGetAlignment(i), false));
                slots.push(id);
                V::P(id, 0)
            }
            LLVMLoad => {
                let a = self.opnd(env, LLVMGetOperand(i, 0));
                match a {
                    V::P(id, off) if LLVMGetVolatile(i) == 0 => self.load(id, off, LLVMTypeOf(i))?,
                    _ => {
                        self.flush_all();
                        V::R(self.emit(i, env, true)?)
                    }
                }
            }
            LLVMStore => {
                let v = self.opnd(env, LLVMGetOperand(i, 0));
                let a = self.opnd(env, LLVMGetOperand(i, 1));
                match a {
                    V::P(id, off) if LLVMGetVolatile(i) == 0 => {
                        self.store(id, off, v, LLVMTypeOf(LLVMGetOperand(i, 0)))?;
                    }
                    _ => {
                        self.flush_all();
                        self.emit(i, env, true)?;
                        self.havoc();
                    }
                }
                return Ok(Flow::Next);
            }
            LLVMAtomicRMW | LLVMAtomicCmpXchg => {
                self.flush_all();
                let c = self.emit(i, env, true)?;
                self.havoc();
                V::R(c)
            }
            LLVMCall => match self.call(i, env, depth)? {
                Some(v) => v,
                None => return Ok(Flow::Next),
            },
            LLVMInvoke | LLVMIndirectBr | LLVMResume | LLVMLandingPad | LLVMVAArg | LLVMCallBr => {
                return abort("an instruction the evaluator does not model");
            }
            _ => self.compute(i, op, env)?,
        };
        env.insert(i, val);
        Ok(Flow::Next)
    }

    unsafe fn compute(&mut self, i: LLVMValueRef, op: LLVMOpcode, env: &HashMap<LLVMValueRef, V>) -> Res<V> {
        use LLVMOpcode::*;
        let n = LLVMGetNumOperands(i) as u32;
        let vs: Vec<V> = (0..n).map(|k| self.opnd(env, LLVMGetOperand(i, k))).collect();
        let ty = LLVMTypeOf(i);
        let e = c"".as_ptr();
        let bit = |x: bool| V::C(LLVMConstInt(LLVMInt1TypeInContext(self.ctx), x as u64, 0));
        match op {
            LLVMAdd | LLVMFAdd | LLVMSub | LLVMFSub | LLVMMul | LLVMFMul | LLVMUDiv | LLVMSDiv | LLVMFDiv | LLVMURem
            | LLVMSRem | LLVMFRem | LLVMShl | LLVMLShr | LLVMAShr | LLVMAnd | LLVMOr | LLVMXor => match (vs[0], vs[1]) {
                (V::C(a), V::C(b)) => return Ok(self.wrap(LLVMBuildBinOp(self.b, op, a, b, e))),
                (V::P(id, off), k @ V::C(_)) | (k @ V::C(_), V::P(id, off)) if op == LLVMAdd => {
                    if let Some(k) = const_sint(k) {
                        return Ok(V::P(id, off + k));
                    }
                }
                (V::P(id, off), k @ V::C(_)) if op == LLVMSub => {
                    if let Some(k) = const_sint(k) {
                        return Ok(V::P(id, off - k));
                    }
                }
                (V::P(a, x), V::P(b, y)) if op == LLVMSub && a == b => {
                    return Ok(V::C(LLVMConstInt(ty, (x - y) as u64, 1)));
                }
                (V::P(id, off), k @ V::C(_)) if op == LLVMAnd => {
                    self.ensure(id)?;
                    let align = self.objs[&id].align as u64;
                    if let Some(mask) = const_int(k) {
                        if mask < align {
                            return Ok(V::C(LLVMConstInt(ty, off as u64 & mask, 0)));
                        }
                        if (!mask).wrapping_add(1) <= align && (!mask).wrapping_add(1).is_power_of_two() {
                            return Ok(V::P(id, off & mask as i64));
                        }
                    }
                }
                _ => {}
            },
            LLVMICmp => {
                use LLVMIntPredicate::*;
                let pred = LLVMGetICmpPredicate(i);
                let by = |a: i64, b: i64| match pred {
                    LLVMIntEQ => a == b,
                    LLVMIntNE => a != b,
                    LLVMIntUGT | LLVMIntSGT => a > b,
                    LLVMIntUGE | LLVMIntSGE => a >= b,
                    LLVMIntULT | LLVMIntSLT => a < b,
                    LLVMIntULE | LLVMIntSLE => a <= b,
                };
                match (vs[0], vs[1]) {
                    (V::C(a), V::C(b)) => return Ok(self.wrap(LLVMBuildICmp(self.b, pred, a, b, e))),
                    (V::P(a, x), V::P(b, y)) if a == b => return Ok(bit(by(x, y))),
                    (V::P(..), V::P(..)) if pred == LLVMIntEQ => return Ok(bit(false)),
                    (V::P(..), V::P(..)) if pred == LLVMIntNE => return Ok(bit(true)),
                    (V::P(..), V::C(c)) if LLVMIsNull(c) != 0 => match pred {
                        LLVMIntEQ | LLVMIntULE | LLVMIntULT => return Ok(bit(false)),
                        LLVMIntNE | LLVMIntUGT | LLVMIntUGE => return Ok(bit(true)),
                        _ => {}
                    },
                    (V::C(c), V::P(..)) if LLVMIsNull(c) != 0 => match pred {
                        LLVMIntEQ | LLVMIntUGE | LLVMIntUGT => return Ok(bit(false)),
                        LLVMIntNE | LLVMIntULT | LLVMIntULE => return Ok(bit(true)),
                        _ => {}
                    },
                    _ => {}
                }
            }
            LLVMFCmp => {
                if let (V::C(a), V::C(b)) = (vs[0], vs[1]) {
                    return Ok(self.wrap(LLVMBuildFCmp(self.b, LLVMGetFCmpPredicate(i), a, b, e)));
                }
            }
            LLVMTrunc | LLVMZExt | LLVMSExt | LLVMFPToUI | LLVMFPToSI | LLVMUIToFP | LLVMSIToFP | LLVMFPTrunc
            | LLVMFPExt | LLVMPtrToInt | LLVMIntToPtr | LLVMBitCast | LLVMAddrSpaceCast => match vs[0] {
                V::C(a) => return Ok(self.wrap(LLVMBuildCast(self.b, op, a, ty, e))),
                V::P(..) if matches!(op, LLVMIntToPtr | LLVMBitCast) => return Ok(vs[0]),
                V::P(..) if op == LLVMPtrToInt && LLVMGetIntTypeWidth(ty) == 64 => return Ok(vs[0]),
                _ => {}
            },
            LLVMGetElementPtr => {
                let source = LLVMGetGEPSourceElementType(i);
                match vs[0] {
                    V::P(id, off) => {
                        if let Some(d) = self.gep_offset(source, &vs[1..]) {
                            return Ok(V::P(id, off + d));
                        }
                    }
                    V::C(base) if vs[1..].iter().all(|v| matches!(v, V::C(_))) => {
                        let mut idx: Vec<LLVMValueRef> = vs[1..].iter().map(|v| if let V::C(c) = v { *c } else { unreachable!() }).collect();
                        return Ok(self.wrap(LLVMBuildGEP2(self.b, source, base, idx.as_mut_ptr(), idx.len() as u32, e)));
                    }
                    _ => {}
                }
            }
            LLVMSelect => {
                if let Some(c) = const_int(vs[0]) {
                    return Ok(if c != 0 { vs[1] } else { vs[2] });
                }
            }
            LLVMFreeze => {
                if !matches!(vs[0], V::R(_)) && !matches!(vs[0], V::C(c) if !LLVMIsAUndefValue(c).is_null()) {
                    return Ok(vs[0]);
                }
            }
            LLVMExtractValue => {
                if let V::C(a) = vs[0] {
                    let k = *LLVMGetIndices(i);
                    if LLVMGetNumIndices(i) == 1 {
                        return Ok(self.wrap(LLVMBuildExtractValue(self.b, a, k, e)));
                    }
                }
            }
            _ => {}
        }
        Ok(V::R(self.emit(i, env, true)?))
    }

    // ---- calls -----------------------------------------------------------

    unsafe fn call(&mut self, i: LLVMValueRef, env: &mut HashMap<LLVMValueRef, V>, depth: u32) -> Res<Option<V>> {
        let callee = LLVMGetCalledValue(i);
        let nargs = LLVMGetNumArgOperands(i);
        let void = LLVMGetTypeKind(LLVMTypeOf(i)) == LLVMTypeKind::LLVMVoidTypeKind;
        let ret = |c: LLVMValueRef| if void { None } else { Some(V::R(c)) };
        if !LLVMIsAInlineAsm(callee).is_null() {
            let c = self.leave(i, env, Some(Rc::new(Reach { globals: Vec::new(), all: false })), "inline assembly")?;
            return Ok(ret(c));
        }
        let f = match self.opnd(env, callee) {
            V::P(id, 0) if self.gval.get(&id).map(|g| !LLVMIsAFunction(*g).is_null()).unwrap_or(false) => self.gval[&id],
            _ => {
                let c = self.leave(i, env, None, "a call through a pointer known only at run time")?;
                return Ok(ret(c));
            }
        };
        let name = ir::name(f);
        let args: Vec<V> = (0..nargs).map(|k| self.opnd(env, LLVMGetOperand(i, k))).collect();
        if LLVMGetIntrinsicID(f) != 0 {
            return self.intrinsic(i, &name, &args, env);
        }
        if let Some(v) = self.allocator(i, &name, &args, env)? {
            return Ok(v);
        }
        if LLVMCountBasicBlocks(f) == 0 {
            let c = self.leave(i, env, None, &name)?;
            return Ok(ret(c));
        }
        if ir::has_fn_attr(f, self.k_returns_twice) || ["setjmp", "_setjmp", "sigsetjmp", "__sigsetjmp", "vfork"].contains(&name.as_str()) {
            return abort("a call that returns twice");
        }
        let fty = LLVMGlobalGetValueType(f);
        if LLVMIsFunctionVarArg(fty) != 0 || depth >= MAX_DEPTH || self.steps > self.budget || LLVMCountParams(f) != nargs {
            let reach = self.reach_of(f);
            let c = self.leave(i, env, Some(reach), &name)?;
            return Ok(ret(c));
        }

        // Evaluate the callee; if that cannot be finished, take everything
        // it did back and leave the call in place.
        let mut inner = HashMap::new();
        for (k, a) in args.iter().enumerate() {
            inner.insert(LLVMGetParam(f, k as u32), *a);
        }
        let mark = self.journal.len();
        let last = LLVMGetLastInstruction(self.trace);
        self.speculating += 1;
        let r = self.run(f, inner, depth + 1);
        self.speculating -= 1;
        match r {
            Ok(v) => {
                if self.speculating == 0 {
                    self.journal.clear();
                }
                Ok(v)
            }
            Err(Stop::Halt) => Err(Stop::Halt),
            Err(Stop::Abort(why)) => {
                self.rollback(mark);
                if self.speculating == 0 {
                    self.journal.clear();
                }
                loop {
                    let l = LLVMGetLastInstruction(self.trace);
                    if l == last || l.is_null() {
                        break;
                    }
                    LLVMInstructionEraseFromParent(l);
                }
                *self.aborted.entry(format!("{name}: {why}")).or_default() += 1;
                let reach = self.reach_of(f);
            let c = self.leave(i, env, Some(reach), &name)?;
                Ok(ret(c))
            }
        }
    }

    /// Leave a call for the running program: hand it memory as it is, and
    /// forget what it may have written.
    unsafe fn leave(&mut self, i: LLVMValueRef, env: &HashMap<LLVMValueRef, V>, reach: Option<Rc<Reach>>, name: &str) -> Res<LLVMValueRef> {
        let n = LLVMGetNumArgOperands(i);
        for k in 0..n {
            if let V::P(id, _) = self.opnd(env, LLVMGetOperand(i, k)) {
                self.ensure(id)?;
                if self.objs[&id].kind == Kind::Func {
                    // It may be called back at any later point.
                    let g = self.gval[&id];
                    let r = self.reach_of(g);
                    self.escape_reach(Some(r))?;
                } else {
                    self.escape(id)?;
                }
            }
        }
        self.escape_reach(reach)?;
        self.flush_all();
        let c = self.emit(i, env, true)?;
        self.flush_all();
        self.havoc();
        *self.residual.entry(name.to_string()).or_default() += 1;
        let callee = LLVMGetCalledValue(i);
        let noreturn = !LLVMIsAFunction(callee).is_null() && ir::has_fn_attr(callee, self.k_noreturn)
            || !LLVMGetCallSiteEnumAttribute(i, llvm_sys::LLVMAttributeFunctionIndex, self.k_noreturn).is_null();
        if noreturn {
            LLVMBuildUnreachable(self.b);
            self.ending = format!("{name} does not return");
            return Err(Stop::Halt);
        }
        Ok(c)
    }

    unsafe fn intrinsic(&mut self, i: LLVMValueRef, name: &str, args: &[V], env: &HashMap<LLVMValueRef, V>) -> Res<Option<V>> {
        let void = LLVMGetTypeKind(LLVMTypeOf(i)) == LLVMTypeKind::LLVMVoidTypeKind;
        if ["llvm.dbg.", "llvm.lifetime.", "llvm.assume", "llvm.experimental.noalias", "llvm.donothing", "llvm.prefetch"]
            .iter()
            .any(|p| name.starts_with(p))
        {
            return Ok(None);
        }
        if name.starts_with("llvm.va_") {
            return abort("a variable argument list");
        }
        if name.starts_with("llvm.expect.") {
            return Ok(Some(args[0]));
        }
        if name.starts_with("llvm.memcpy.") || name.starts_with("llvm.memmove.") {
            if let (V::P(d, doff), V::P(s, soff), Some(n)) = (args[0], args[1], const_int(args[2])) {
                let n = n as usize;
                if n == 0 {
                    return Ok(None);
                }
                self.check(d, doff, n)?;
                self.check(s, soff, n)?;
                if self.objs[&d].read_only {
                    return abort("write to a constant");
                }
                let src = self.objs[&s].bytes[soff as usize..soff as usize + n].to_vec();
                if src.iter().all(|b| matches!(b, B::K(_) | B::P(..) | B::Undef)) {
                    let exposes = self.objs[&d].escaped || self.objs[&d].kind == Kind::Global;
                    if exposes {
                        for b in &src {
                            if let B::P(t, _, 0) = b {
                                self.escape(*t)?;
                            }
                        }
                    }
                    self.write(d, doff as usize, &src, true);
                    return Ok(None);
                }
                // Some of it only the running program has: copy there, and
                // keep what is known of the bytes.
                self.flush(s);
                self.flush(d);
                let pd = self.address(d, doff);
                let ps = self.address(s, soff);
                let c = LLVMInstructionClone(i);
                LLVMSetOperand(c, 0, pd);
                LLVMSetOperand(c, 1, ps);
                LLVMSetOperand(c, 2, self.mat(args[2], LLVMTypeOf(LLVMGetOperand(i, 2))));
                LLVMInsertIntoBuilder(self.b, c);
                let src = self.objs[&s].bytes[soff as usize..soff as usize + n].to_vec();
                self.write(d, doff as usize, &src, false);
                return Ok(None);
            }
        }
        if name.starts_with("llvm.memset.") {
            if let (V::P(d, doff), Some(x), Some(n)) = (args[0], const_int(args[1]), const_int(args[2])) {
                let n = n as usize;
                if n == 0 {
                    return Ok(None);
                }
                self.check(d, doff, n)?;
                if self.objs[&d].read_only {
                    return abort("write to a constant");
                }
                self.write(d, doff as usize, &vec![B::K(x as u8); n], true);
                return Ok(None);
            }
        }
        let touches_memory = args.iter().enumerate().any(|(k, a)| {
            matches!(a, V::P(..)) || LLVMGetTypeKind(LLVMTypeOf(LLVMGetOperand(i, k as u32))) == LLVMTypeKind::LLVMPointerTypeKind
        });
        if touches_memory {
            let c = self.leave(i, env, Some(Rc::new(Reach { globals: Vec::new(), all: false })), name)?;
            return Ok(if void { None } else { Some(V::R(c)) });
        }
        let c = self.emit(i, env, true)?;
        Ok(if void { None } else { Some(V::R(c)) })
    }

    /// The allocator is not evaluated: its calls stay, and what they return
    /// is taken to be fresh memory nothing else points to. An allocation is
    /// taken to succeed.
    unsafe fn allocator(&mut self, i: LLVMValueRef, name: &str, args: &[V], env: &HashMap<LLVMValueRef, V>) -> Res<Option<Option<V>>> {
        let heap = |ev: &Ev, v: V| match v {
            V::P(id, 0) => ev.objs.get(&id).map(|o| o.kind == Kind::Heap && !o.dead).unwrap_or(false),
            _ => false,
        };
        const LIMIT: u64 = 1 << 28;
        match (name, args.len()) {
            ("malloc", 1) | ("calloc", 2) => {
                let c = self.emit(i, env, false)?;
                *self.residual.entry(name.to_string()).or_default() += 1;
                let size = if name == "malloc" {
                    const_int(args[0])
                } else {
                    const_int(args[0]).zip(const_int(args[1])).and_then(|(a, b)| a.checked_mul(b))
                };
                let Some(size) = size.filter(|&s| s <= LIMIT) else { return Ok(Some(Some(V::R(c)))) };
                let fill = if name == "malloc" { B::Undef } else { B::K(0) };
                let id = self.fresh();
                self.insert(id, Obj::new(Kind::Heap, vec![fill; size as usize], c, 16, false));
                Ok(Some(Some(V::P(id, 0))))
            }
            ("realloc", 2) => {
                let old = match args[0] {
                    V::P(id, 0) if heap(self, args[0]) => Some(id),
                    V::C(c) if LLVMIsNull(c) != 0 => None,
                    V::P(id, _) => {
                        self.escape(id)?;
                        self.flush_all();
                        let c = self.emit(i, env, true)?;
                        self.havoc();
                        return Ok(Some(Some(V::R(c))));
                    }
                    _ => {
                        let c = self.emit(i, env, true)?;
                        return Ok(Some(Some(V::R(c))));
                    }
                };
                if let Some(id) = old {
                    self.flush(id);
                }
                let c = self.emit(i, env, false)?;
                *self.residual.entry(name.to_string()).or_default() += 1;
                let Some(size) = const_int(args[1]).filter(|&s| s <= LIMIT) else {
                    if let Some(id) = old {
                        self.whole(id).dead = true;
                    }
                    return Ok(Some(Some(V::R(c))));
                };
                let mut bytes = vec![B::Undef; size as usize];
                let mut escaped = false;
                if let Some(id) = old {
                    let o = &self.objs[&id];
                    let keep = o.bytes.len().min(bytes.len());
                    bytes[..keep].copy_from_slice(&o.bytes[..keep]);
                    escaped = o.escaped;
                    let o = self.whole(id);
                    o.dead = true;
                    o.bytes = Vec::new();
                    o.dirty = Vec::new();
                }
                let id = self.fresh();
                self.insert(id, Obj::new(Kind::Heap, bytes, c, 16, escaped));
                Ok(Some(Some(V::P(id, 0))))
            }
            ("free", 1) => {
                if heap(self, args[0]) {
                    let V::P(id, _) = args[0] else { unreachable!() };
                    self.emit(i, env, false)?;
                    let o = self.whole(id);
                    o.dead = true;
                    o.bytes = Vec::new();
                    o.dirty = Vec::new();
                } else {
                    self.emit(i, env, true)?;
                }
                Ok(Some(None))
            }
            _ => Ok(None),
        }
    }
}
