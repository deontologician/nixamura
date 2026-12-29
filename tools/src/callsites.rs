// SPDX-License-Identifier: GPL-2.0
//! The call-site extractor.
//!
//! Finds every `syscall` instruction in an x86-64 ELF object and works out,
//! where it can, the system call number and the six arguments at that site.
//! Constants are followed through wrapper functions: a function whose
//! system call depends on its own inputs gets a summary in terms of the
//! registers and stack slots it was entered with, and the summary is
//! instantiated at each call site, across libraries too (the caller passes
//! in the summaries of the functions this object imports).
//!
//! The analysis is a forward dataflow over machine code with three kinds of
//! abstract value: a constant, "the value register R (or stack slot N) held
//! when this function was entered", and unknown. Anything it cannot follow
//! becomes unknown; it never guesses.
//!
//! What it assumes, and reports rather than hides:
//!   - code is reached at the places it can see: direct call and jump
//!     targets, exported symbols, and addresses stored in data;
//!   - a function's stack frame is not written through an unrelated pointer
//!     unless the frame's address has been handed out;
//!   - C objects keep the callee-saved registers across calls. Go objects
//!     are assumed to keep nothing.

use crate::elf::{self, Elf};
use iced_x86::{
    Decoder, DecoderOptions, FlowControl, Instruction, InstructionInfoFactory, Mnemonic, OpAccess, OpKind, Register,
};
use std::collections::HashMap;
use std::sync::Arc;

// ------------------------------------------------------------------ values

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Kind {
    Unknown,
    Const,
    /// The value register `r` held on entry to the function.
    Entry,
    /// The value in the stack slot `v` bytes above the entry stack pointer, on entry.
    Slot,
    /// The address `v` bytes above the entry stack pointer.
    StackAddr,
    /// The address `v` in this object's own image (position-relative).
    Image,
    /// A pointer to the text `strings[v]`, which another object supplied.
    Str,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Width {
    Full,
    Zero32,
    Sign32,
}

#[derive(Clone, Copy, Debug)]
pub struct Val {
    pub k: Kind,
    pub w: Width,
    pub r: u8,
    pub v: i64,
    /// For a constant: address of the 32-bit immediate that produced it, if
    /// nothing has read the register since. Not part of the value's identity.
    pub def: u64,
}

pub const UNK: Val = Val { k: Kind::Unknown, w: Width::Full, r: 0, v: 0, def: 0 };

impl Val {
    fn constant(v: i64) -> Val {
        Val { k: Kind::Const, v, ..UNK }
    }
    fn same(&self, o: &Val) -> bool {
        self.k == o.k && self.w == o.w && self.r == o.r && self.v == o.v
    }
    fn join(self, o: Val) -> Val {
        if !self.same(&o) {
            return UNK;
        }
        Val { def: if self.def == o.def { self.def } else { 0 }, ..self }
    }
    fn width(self, w: Width) -> Val {
        if w == Width::Full {
            return self;
        }
        match self.k {
            Kind::Const => Val {
                v: if w == Width::Zero32 { self.v as u32 as i64 } else { self.v as i32 as i64 },
                ..self
            },
            Kind::Entry | Kind::Slot => Val { w, def: 0, ..self },
            _ => UNK,
        }
    }
    pub fn is_open(&self) -> bool {
        matches!(self.k, Kind::Entry | Kind::Slot)
    }
    pub fn as_const(&self) -> Option<i64> {
        (self.k == Kind::Const).then_some(self.v)
    }
    /// Known at build time, though not as a number: a pointer into an image.
    fn is_pointer(&self) -> bool {
        matches!(self.k, Kind::Image | Kind::Str)
    }
}

const NSLOT: usize = 160;
const SLOT_BIAS: i64 = 128; // slot index of offset 0 (the return address)

#[derive(Clone, Copy)]
struct St {
    r: [Val; 16],
    s: [Val; NSLOT],
    /// The frame's address has been handed out.
    esc: bool,
}

const RAX: usize = 0;
const RCX: usize = 1;
const RDX: usize = 2;
const RSP: usize = 4;
const RBP: usize = 5;
const RSI: usize = 6;
const RDI: usize = 7;
const R8: usize = 8;
const R9: usize = 9;
const R10: usize = 10;
const R11: usize = 11;

impl St {
    fn entry() -> St {
        let mut s = St { r: [UNK; 16], s: [UNK; NSLOT], esc: false };
        for i in 0..16 {
            s.r[i] = Val { k: Kind::Entry, r: i as u8, ..UNK };
        }
        s.r[RSP] = Val { k: Kind::StackAddr, ..UNK };
        for i in SLOT_BIAS as usize..NSLOT {
            s.s[i] = Val { k: Kind::Slot, v: (i as i64 - SLOT_BIAS) * 8, ..UNK };
        }
        s
    }
    fn wipe_slots(&mut self) {
        self.s = [UNK; NSLOT];
    }
    fn havoc(&mut self) {
        self.r = [UNK; 16];
        self.wipe_slots();
        self.esc = true;
    }
    /// Join `from` into self; true if self changed.
    fn join(&mut self, from: &St) -> bool {
        let mut changed = false;
        for i in 0..16 {
            let j = Val { def: 0, ..self.r[i].join(from.r[i]) };
            changed |= !j.same(&self.r[i]);
            self.r[i] = j;
        }
        for i in 0..NSLOT {
            let j = Val { def: 0, ..self.s[i].join(from.s[i]) };
            changed |= !j.same(&self.s[i]);
            self.s[i] = j;
        }
        if from.esc && !self.esc {
            self.esc = true;
            changed = true;
        }
        changed
    }
}

// --------------------------------------------------------------- templates

pub const K_CALL: u8 = 1;
pub const K_JMP: u8 = 2;
pub const K_CALL_MEM: u8 = 3;
pub const K_JMP_MEM: u8 = 4;
pub const K_SYSCALL: u8 = 5;
pub const K_FALL: u8 = 6;
/// A call through a pointer, to a function a model names (see `RELAY_MODELS`).
pub const K_RELAY: u8 = 7;

/// Libraries known to make system calls through a table of function
/// pointers whose default entries only forward to libc's `syscall()`. This
/// is knowledge about the library, not something read off its code: the
/// forwarding functions are private to the library, the table's entries are
/// called only by the library's own indirect calls, and those calls pass
/// the system call number as their first argument. The analysis finds the
/// forwarding functions by their shape and treats every indirect call in the
/// library whose first argument is not plainly something else as a call to
/// each of them. libcap: `struct syscaller_s` in cap_proc.c.
const RELAY_MODELS: [&str; 1] = ["libcap.so.2"];

const TPL_CAP: usize = 192;
const MAX_DEPTH: u8 = 12;

/// One call on the way from a function to a system call: the instruction,
/// and what it calls. A list from the outside in.
#[derive(Debug)]
pub struct Link {
    pub object: Arc<str>,
    pub at: u64,
    pub len: u8,
    pub kind: u8,
    pub callee: Option<Arc<str>>,
    pub target: u64,
    pub next: Option<Arc<Link>>,
}

/// One system call as a function makes it, in terms of the function's inputs.
#[derive(Clone, Debug)]
pub struct Tpl {
    /// Object holding the syscall instruction, and its address there.
    pub origin: Arc<str>,
    pub site: u64,
    pub nr: Val,
    pub a: [Val; 6],
    /// Call instruction in this object that supplied the values (0: none).
    pub via: u64,
    pub via_len: u8,
    pub via_kind: u8,
    /// Imported function called at `via`, if any.
    pub callee: Option<Arc<str>>,
    /// Function of this object that `via` calls directly (0: none, or it
    /// goes through the GOT and could be bound elsewhere).
    pub via_target: u64,
    /// How many calls lie between `via` and the site.
    pub depth: u8,
    /// Object holding `via`, and the calls between it and the site.
    pub via_object: Option<Arc<str>>,
    pub chain: Option<Arc<Link>>,
    /// The texts that `Kind::Str` values in this summary point to. Only set
    /// on summaries handed from one object to another.
    pub strings: Vec<Arc<str>>,
    round: i16,
}

impl Tpl {
    /// Everything that matters to an importer, as text: two summaries with
    /// the same text instantiate the same way.
    pub fn signature(&self) -> String {
        let mut chain = format!("{:x}", self.via);
        let mut link = self.chain.as_deref();
        while let Some(l) = link {
            chain.push_str(&format!(">{:x}", l.at));
            link = l.next.as_deref();
        }
        format!("{} {:x} {:?} {:?} {} {:?} {chain}", self.origin, self.site, self.nr, self.a, self.depth, self.strings)
    }
}

struct Edge {
    target: u64,
    name: Option<Arc<str>>,
}

#[derive(Default)]
struct Region {
    addr: u64,
    tpl: Vec<Tpl>,
    edges: Vec<Edge>,
    callers: Vec<u32>,
    havoc: bool,
    queued: bool,
}

// ------------------------------------------------------------------ output

#[derive(Clone, Debug)]
pub enum Target {
    Local(u64),
    Import(Arc<str>),
}

/// A system call made when `region` runs. `open`: some value depends on the
/// region's own inputs (given here as unknown); callers that supply it have
/// their own records, so this one counts only when the region is entered
/// some other way.
#[derive(Clone, Debug)]
pub struct Record {
    pub region: u64,
    pub open: bool,
    pub origin: Arc<str>,
    pub site: u64,
    pub nr: Option<i64>,
    pub args: [Option<i64>; 6],
    /// For an argument that is a path: the text, when the pointer is to a
    /// constant in a read-only part of an image.
    pub paths: [Option<Arc<str>>; 6],
    pub via: u64,
    pub via_len: u8,
    pub via_kind: u8,
    pub callee: Option<Arc<str>>,
    pub via_target: u64,
    /// Address of the immediate that loads the number, when it can be patched.
    pub nr_imm: u64,
    pub depth: u8,
    /// The calls between `via` and the site, outermost first.
    pub chain: Vec<Arc<Link>>,
}

#[derive(Default)]
pub struct Output {
    pub is_go: bool,
    pub syscall_insns: usize,
    pub functions: usize,
    /// Imported functions whose address is taken.
    pub taken_imports: Vec<Arc<str>>,
    /// Exported name -> function address.
    pub exports: Vec<(Arc<str>, u64)>,
    /// Summaries of exported functions with open inputs, for importers.
    pub summaries: Vec<(Arc<str>, Tpl)>,
    /// Functions whose address is taken (or the entry point).
    pub taken: Vec<u64>,
    /// Forwarding functions a library model accounts for (`RELAY_MODELS`).
    pub relays: Vec<u64>,
    /// Functions nothing visibly leads to: reached, if at all, by a jump the
    /// analysis could not follow from the function before them.
    pub orphans: Vec<u64>,
    pub edges: Vec<(u64, Target)>,
    pub records: Vec<Record>,
    /// Enclosing symbol of each site whose number is unknown.
    pub symbols: HashMap<u64, Arc<str>>,
}

// ------------------------------------------------------------------ object

const F_INSN: u8 = 1;
const F_JT: u8 = 2; // direct jump target
const F_CUT: u8 = 4; // function entry, as far as we can tell
const F_TERM: u8 = 8; // the previous instruction does not fall through
const F_TAKEN: u8 = 16; // address stored or computed somewhere
const F_SYSCALL: u8 = 32;
const F_SEEN: u8 = 64; // syscall instruction reached by the analysis
const F_ORPH: u8 = 128; // cut only because nothing visibly leads here

struct Text {
    lo: u64,
    hi: u64,
    offset: usize,
    flags: Vec<u8>,
}

#[derive(Clone)]
struct GotSlot {
    slot: u64,
    name: Option<Arc<str>>,
    local: u64,
}

#[derive(PartialEq, Eq, Clone, Copy)]
enum Mode {
    Flow,
    Record,
    Instantiate,
}

struct Head {
    st: St,
    queued: bool,
}

pub struct Object<'a> {
    path: Arc<str>,
    elf: &'a Elf,
    is_go: bool,
    texts: Vec<Text>,
    slots: Vec<GotSlot>,
    syms: Vec<(u64, Arc<str>)>,
    exports: Vec<(Arc<str>, u64)>,
    taken_imports: Vec<Arc<str>>,
    regions: Vec<Region>,
    /// Go's stack-growth entry points. A call to one does not come back:
    /// the runtime moves the stack and runs the calling function again from
    /// its start, with the arguments it was first given.
    restarts: Vec<u64>,
    /// Variables in writable data, from the symbol table: (start, end,
    /// could change). One that no instruction of the object writes, whose
    /// address is not taken or stored anywhere, that is not exported and
    /// that no relocation touches still holds what the file holds.
    globals: Vec<(u64, u64, bool)>,
    /// Forwarding functions of a modelled library (`RELAY_MODELS`).
    relays: Vec<u64>,
    imports: HashMap<Arc<str>, Vec<Tpl>>,
    strings: Vec<Arc<str>>,
    path_args: &'a [u8],
    import_callers: HashMap<Arc<str>, Vec<u32>>,
    arity: &'a [i32],
    names: HashMap<String, Arc<str>>,
    // per-function scratch
    heads: HashMap<u64, Head>,
    work: Vec<u64>,
    region_ijmp: bool,
    cur_round: i16,
    info: InstructionInfoFactory,
}

fn gpr(reg: Register) -> Option<(usize, usize)> {
    if !reg.is_gpr() {
        return None;
    }
    Some((reg.full_register().number(), reg.size()))
}

impl<'a> Object<'a> {
    fn intern(&mut self, s: &str) -> Arc<str> {
        if let Some(a) = self.names.get(s) {
            return a.clone();
        }
        let a: Arc<str> = Arc::from(s);
        self.names.insert(s.to_string(), a.clone());
        a
    }

    fn string_id(&mut self, text: Arc<str>) -> i64 {
        match self.strings.iter().position(|s| *s == text) {
            Some(i) => i as i64,
            None => {
                self.strings.push(text);
                self.strings.len() as i64 - 1
            }
        }
    }

    /// The path a pointer value names, if it points at constant text.
    fn path_of(&self, v: &Val) -> Option<Arc<str>> {
        let addr = match v.k {
            Kind::Str => return self.strings.get(v.v as usize).cloned(),
            Kind::Image => v.v as u64,
            // A fixed-address object's pointers are plain numbers.
            Kind::Const if !self.elf.is_pie() => v.v as u64,
            _ => return None,
        };
        let seg = self.elf.phdrs.iter().find(|p| {
            p.kind == elf::PT_LOAD && p.flags & elf::PF_W == 0 && addr >= p.vaddr && addr < p.vaddr + p.filesz
        })?;
        let start = (seg.offset + (addr - seg.vaddr)) as usize;
        let end = ((seg.offset + seg.filesz) as usize).min(start + 4096).min(self.elf.data.len());
        let bytes = self.elf.data.get(start..end)?;
        let len = bytes.iter().position(|b| *b == 0)?;
        let text = std::str::from_utf8(&bytes[..len]).ok()?;
        (!text.is_empty() && text.chars().all(|c| c == ' ' || c.is_ascii_graphic())).then(|| Arc::from(text))
    }

    fn text_of(&self, a: u64) -> Option<usize> {
        self.texts.iter().position(|t| a >= t.lo && a < t.hi)
    }

    fn flag(&self, a: u64) -> u8 {
        match self.text_of(a) {
            Some(i) => self.texts[i].flags[(a - self.texts[i].lo) as usize],
            None => 0,
        }
    }

    fn has(&self, a: u64, f: u8) -> bool {
        self.flag(a) & f != 0
    }

    fn mark(&mut self, a: u64, f: u8) {
        if let Some(i) = self.text_of(a) {
            let t = &mut self.texts[i];
            t.flags[(a - t.lo) as usize] |= f;
        }
    }

    fn slot_at(&self, a: u64) -> Option<&GotSlot> {
        self.slots.binary_search_by_key(&a, |s| s.slot).ok().map(|i| &self.slots[i])
    }

    fn region_at(&self, a: u64) -> Option<usize> {
        self.regions.binary_search_by_key(&a, |r| r.addr).ok()
    }

    fn global_at(&self, a: u64) -> Option<usize> {
        let i = self.globals.partition_point(|g| g.0 <= a);
        (i > 0 && a < self.globals[i - 1].1).then(|| i - 1)
    }

    /// Something other than a plain read reaches the variable at `a`.
    fn touch_global(&mut self, a: u64) {
        if let Some(g) = self.global_at(a) {
            self.globals[g].2 = true;
        }
    }

    /// What a load of 4 or 8 bytes at `a` yields, when the variable there
    /// can only hold what the file holds.
    fn global_const(&self, a: u64, size: usize) -> Option<i64> {
        let g = self.globals[self.global_at(a)?];
        if g.2 || a + size as u64 > g.1 {
            return None;
        }
        let off = self.elf.offset_of(a, size as u64)?;
        match size {
            8 => elf::u64_at(&self.elf.data, off).map(|v| v as i64),
            4 => elf::u32_at(&self.elf.data, off).map(|v| v as i64),
            _ => None,
        }
    }

    fn sym_at(&self, a: u64) -> Option<Arc<str>> {
        let i = self.syms.partition_point(|(addr, _)| *addr <= a);
        (i > 0).then(|| self.syms[i - 1].1.clone())
    }

    fn decode(&self, a: u64) -> Option<Instruction> {
        let t = &self.texts[self.text_of(a)?];
        let start = t.offset + (a - t.lo) as usize;
        let end = t.offset + (t.hi - t.lo) as usize;
        let mut d = Decoder::with_ip(64, &self.elf.data[start..end], a, DecoderOptions::NONE);
        let i = d.decode();
        (!i.is_invalid()).then_some(i)
    }

    fn imm_def(&self, i: &Instruction) -> u64 {
        let Some(t) = self.text_of(i.ip()) else { return 0 };
        let t = &self.texts[t];
        let start = t.offset + (i.ip() - t.lo) as usize;
        let end = t.offset + (t.hi - t.lo) as usize;
        let mut d = Decoder::with_ip(64, &self.elf.data[start..end], i.ip(), DecoderOptions::NONE);
        let again = d.decode();
        let co = d.get_constant_offsets(&again);
        if co.has_immediate() && co.immediate_size() == 4 && co.immediate_offset() != 0 {
            i.ip() + co.immediate_offset() as u64
        } else {
            0
        }
    }

    pub fn load(path: &str, elf: &'a Elf, arity: &'a [i32], path_args: &'a [u8]) -> Object<'a> {
        let mut o = Object {
            path: Arc::from(path),
            elf,
            is_go: false,
            texts: Vec::new(),
            slots: Vec::new(),
            syms: Vec::new(),
            exports: Vec::new(),
            taken_imports: Vec::new(),
            regions: Vec::new(),
            restarts: Vec::new(),
            globals: Vec::new(),
            relays: Vec::new(),
            imports: HashMap::new(),
            strings: Vec::new(),
            path_args,
            import_callers: HashMap::new(),
            arity,
            names: HashMap::new(),
            heads: HashMap::new(),
            work: Vec::new(),
            region_ijmp: false,
            cur_round: 0,
            info: InstructionInfoFactory::new(),
        };
        if !elf.shdrs.is_empty() {
            for s in &elf.shdrs {
                let name = elf.section_name(s);
                if name == ".gopclntab" || name == ".go.buildinfo" {
                    o.is_go = true;
                }
                if s.kind == elf::SHT_PROGBITS && s.flags & elf::SHF_EXECINSTR != 0 && s.size != 0 {
                    if (s.offset + s.size) as usize <= elf.data.len() {
                        o.texts.push(Text {
                            lo: s.addr,
                            hi: s.addr + s.size,
                            offset: s.offset as usize,
                            flags: vec![0; s.size as usize],
                        });
                    }
                }
            }
        } else {
            for p in &elf.phdrs {
                if p.kind == elf::PT_LOAD && p.flags & elf::PF_X != 0 && p.filesz != 0 {
                    o.texts.push(Text {
                        lo: p.vaddr,
                        hi: p.vaddr + p.filesz,
                        offset: p.offset as usize,
                        flags: vec![0; p.filesz as usize],
                    });
                }
            }
        }
        for s in elf.shdrs.iter().filter(|s| s.kind == elf::SHT_DYNSYM || s.kind == elf::SHT_SYMTAB) {
            let dynamic = s.kind == elf::SHT_DYNSYM;
            let (syms, strtab) = elf.symbols(s);
            for sym in syms {
                if sym.kind() == 1 /* STT_OBJECT */ && sym.size != 0 {
                    let writable_data = elf.shdrs.get(sym.shndx as usize).is_some_and(|sec| {
                        sec.kind == elf::SHT_PROGBITS && sec.flags & 3 == 3 && sec.flags & elf::SHF_EXECINSTR == 0
                    });
                    if writable_data {
                        let exported = dynamic && sym.bind() != elf::STB_LOCAL;
                        o.globals.push((sym.value, sym.value + sym.size, exported));
                    }
                }
                if sym.kind() != elf::STT_FUNC && sym.kind() != elf::STT_GNU_IFUNC {
                    continue;
                }
                if sym.shndx == 0 || o.text_of(sym.value).is_none() {
                    continue;
                }
                o.mark(sym.value, F_CUT);
                let name = o.intern(elf.cstr(strtab + sym.name as usize));
                o.syms.push((sym.value, name.clone()));
                if dynamic && sym.bind() != elf::STB_LOCAL {
                    o.exports.push((name, sym.value));
                }
            }
        }
        // Variables: merge symbols that overlap, so each address has one answer.
        o.globals.sort();
        let mut merged: Vec<(u64, u64, bool)> = Vec::new();
        for g in std::mem::take(&mut o.globals) {
            match merged.last_mut() {
                Some(last) if g.0 < last.1 => {
                    last.1 = last.1.max(g.1);
                    last.2 |= g.2;
                }
                _ => merged.push(g),
            }
        }
        o.globals = merged;
        let mut relocated: Vec<u64> = Vec::new();
        if o.is_go {
            // A stripped Go binary still names its functions, in the table
            // its own runtime uses.
            for (addr, name) in gopclntab(elf) {
                if o.text_of(addr).is_none() {
                    continue;
                }
                o.mark(addr, F_CUT);
                let name = o.intern(&name);
                if name.starts_with("runtime.morestack") {
                    o.restarts.push(addr);
                }
                o.syms.push((addr, name));
            }
            for (addr, name) in o.syms.clone() {
                if name.starts_with("runtime.morestack") && !o.restarts.contains(&addr) {
                    o.restarts.push(addr);
                }
            }
        }
        for s in elf.shdrs.iter().filter(|s| s.kind == elf::SHT_RELA) {
            let (syms, strtab) = match elf.shdrs.get(s.link as usize) {
                Some(symsec) if symsec.kind == elf::SHT_DYNSYM || symsec.kind == elf::SHT_SYMTAB => elf.symbols(symsec),
                _ => (Vec::new(), 0),
            };
            for rel in elf.relas(s) {
                relocated.push(rel.offset);
                relocated.push(rel.addend as u64);
                if let Some(sym) = syms.get(rel.sym as usize).filter(|_| rel.sym != 0) {
                    relocated.push(sym.value);
                    relocated.push(sym.value.wrapping_add(rel.addend as u64));
                }
                let mut slot = GotSlot { slot: rel.offset, name: None, local: 0 };
                match rel.kind {
                    elf::R_X86_64_RELATIVE | elf::R_X86_64_IRELATIVE => {
                        slot.local = rel.addend as u64;
                        // A function's address in data: it can be called from anywhere.
                        o.mark(slot.local, F_CUT | F_TAKEN);
                    }
                    elf::R_X86_64_JUMP_SLOT | elf::R_X86_64_GLOB_DAT | elf::R_X86_64_64 => {
                        let Some(sym) = syms.get(rel.sym as usize).filter(|_| rel.sym != 0) else { continue };
                        if sym.shndx != 0 {
                            slot.local = if rel.kind == elf::R_X86_64_64 {
                                sym.value.wrapping_add(rel.addend as u64)
                            } else {
                                sym.value
                            };
                            let f = if rel.kind == elf::R_X86_64_64 { F_CUT | F_TAKEN } else { F_CUT };
                            o.mark(slot.local, f);
                        } else {
                            let name = o.intern(elf.cstr(strtab + sym.name as usize));
                            if rel.kind == elf::R_X86_64_64 && !o.taken_imports.contains(&name) {
                                o.taken_imports.push(name.clone());
                            }
                            slot.name = Some(name);
                        }
                    }
                    _ => continue,
                }
                o.slots.push(slot);
            }
        }
        o.slots.sort_by_key(|s| s.slot);
        o.slots.dedup_by_key(|s| s.slot);
        for a in relocated {
            o.touch_global(a);
        }
        o.syms.sort_by(|a, b| a.0.cmp(&b.0));
        o.mark(elf.entry, F_CUT | F_TAKEN);
        o
    }

    pub fn set_imports(&mut self, imports: &[(Arc<str>, Tpl)]) {
        for (name, tpl) in imports {
            let name = self.intern(name);
            let mut t = tpl.clone();
            t.round = 0;
            // The summary's texts join this object's table.
            for v in std::iter::once(&mut t.nr).chain(t.a.iter_mut()) {
                if v.k == Kind::Str {
                    let text = t.strings[v.v as usize].clone();
                    v.v = self.string_id(text);
                }
            }
            t.strings.clear();
            self.imports.entry(name).or_default().push(t);
        }
    }

    // ------------------------------------------------------------- sweep

    fn sweep(&mut self) {
        for ti in 0..self.texts.len() {
            let (lo, hi, offset) = (self.texts[ti].lo, self.texts[ti].hi, self.texts[ti].offset);
            let bytes = &self.elf.data[offset..offset + (hi - lo) as usize];
            let mut marks: Vec<(u64, u8)> = Vec::new();
            let mut touched: Vec<u64> = Vec::new();
            let track = !self.globals.is_empty();
            let (g_lo, g_hi) = (
                self.globals.first().map(|g| g.0).unwrap_or(0),
                self.globals.last().map(|g| g.1).unwrap_or(0),
            );
            let mut info = InstructionInfoFactory::new();
            let mut pos = 0usize;
            let mut term = true;
            let mut d = Decoder::with_ip(64, bytes, lo, DecoderOptions::NONE);
            let mut i = Instruction::default();
            while pos < bytes.len() {
                d.set_position(pos).ok();
                d.set_ip(lo + pos as u64);
                d.decode_out(&mut i);
                if i.is_invalid() {
                    pos += 1;
                    term = true;
                    continue;
                }
                let here = pos;
                pos += i.len();
                if matches!(i.mnemonic(), Mnemonic::Nop | Mnemonic::Int3) {
                    // Padding: it neither starts a function nor ends one.
                    self.texts[ti].flags[here] |= F_INSN;
                    continue;
                }
                self.texts[ti].flags[here] |= F_INSN | if term { F_TERM } else { 0 };
                term = false;
                if track {
                    // Any way of reaching a variable other than reading it
                    // at a fixed address.
                    for k in 0..i.op_count() {
                        match i.op_kind(k) {
                            OpKind::Memory => {
                                let addr = if i.is_ip_rel_memory_operand() {
                                    i.ip_rel_memory_address()
                                } else if i.memory_base() == Register::None {
                                    i.memory_displacement64()
                                } else {
                                    continue;
                                };
                                if addr < g_lo || addr >= g_hi {
                                    continue;
                                }
                                let plain_read = i.mnemonic() != Mnemonic::Lea
                                    && i.memory_index() == Register::None
                                    && info.info(&i).used_memory().iter().all(|m| m.access() == OpAccess::Read);
                                if !plain_read {
                                    touched.push(addr);
                                }
                            }
                            OpKind::Immediate32 | OpKind::Immediate64 | OpKind::Immediate32to64 => {
                                let v = i.immediate(k);
                                if v >= g_lo && v < g_hi {
                                    touched.push(v);
                                }
                            }
                            _ => {}
                        }
                    }
                }
                if i.mnemonic() == Mnemonic::Syscall {
                    self.texts[ti].flags[here] |= F_SYSCALL;
                }
                match i.flow_control() {
                    FlowControl::Call if i.op0_kind() == OpKind::NearBranch64 => {
                        marks.push((i.near_branch_target(), F_CUT))
                    }
                    FlowControl::ConditionalBranch if i.op0_kind() == OpKind::NearBranch64 => {
                        marks.push((i.near_branch_target(), F_JT))
                    }
                    FlowControl::UnconditionalBranch => {
                        if i.op0_kind() == OpKind::NearBranch64 {
                            marks.push((i.near_branch_target(), F_JT));
                        }
                        term = true;
                    }
                    FlowControl::IndirectBranch | FlowControl::Return => term = true,
                    _ => {}
                }
                if matches!(i.mnemonic(), Mnemonic::Ud2 | Mnemonic::Hlt) {
                    term = true;
                }
            }
            for (a, f) in marks {
                self.mark(a, f);
            }
            for a in touched {
                self.touch_global(a);
            }
        }
        // A variable's address kept in data, relocated or not.
        if let (Some(first), Some(last)) = (self.globals.first().copied(), self.globals.last().copied()) {
            let mut found = Vec::new();
            for p in self.elf.phdrs.iter().filter(|p| p.kind == elf::PT_LOAD) {
                let mut off = 0u64;
                while off + 8 <= p.filesz {
                    if let Some(word) = elf::u64_at(&self.elf.data, (p.offset + off) as usize) {
                        if word >= first.0 && word < last.1 {
                            found.push(word);
                        }
                    }
                    off += 8;
                }
            }
            for a in found {
                self.touch_global(a);
            }
        }
        // Code after a terminator that nothing jumps to: reached some other way.
        for t in &mut self.texts {
            for f in t.flags.iter_mut() {
                if *f & (F_INSN | F_TERM) == (F_INSN | F_TERM) && *f & (F_JT | F_CUT) == 0 {
                    *f |= F_CUT | F_ORPH;
                }
            }
        }
        // A non-PIE object stores code addresses in data with no relocation
        // to say so: treat every aligned word that points at an instruction
        // as an address that was taken.
        if !self.elf.is_pie() {
            let mut found = Vec::new();
            for p in self.elf.phdrs.iter().filter(|p| p.kind == elf::PT_LOAD && p.flags & elf::PF_X == 0) {
                let mut off = 0u64;
                while off + 8 <= p.filesz {
                    if let Some(word) = elf::u64_at(&self.elf.data, (p.offset + off) as usize) {
                        if self.has(word, F_INSN) {
                            found.push(word);
                        }
                    }
                    off += 8;
                }
            }
            for a in found {
                self.mark(a, F_CUT | F_TAKEN);
            }
        }
        for t in &self.texts {
            for (i, f) in t.flags.iter().enumerate() {
                if *f & (F_INSN | F_CUT) == (F_INSN | F_CUT) {
                    self.regions.push(Region { addr: t.lo + i as u64, ..Default::default() });
                }
            }
        }
        self.regions.sort_by_key(|r| r.addr);
    }

    // ---------------------------------------------------------- transfer

    fn nargs_of(&self, nr: &Val) -> usize {
        match nr.as_const() {
            Some(n) if (0..self.arity.len() as i64).contains(&n) && self.arity[n as usize] >= 0 => {
                self.arity[n as usize] as usize
            }
            _ => 6,
        }
    }

    fn tpl_open(&self, t: &Tpl) -> bool {
        t.nr.is_open() || t.a[..self.nargs_of(&t.nr)].iter().any(|a| a.is_open())
    }

    fn tpl_add(&mut self, r: usize, mut t: Tpl) {
        for o in self.regions[r].tpl.iter_mut() {
            if Arc::ptr_eq(&o.origin, &t.origin) || o.origin == t.origin {
                if o.site == t.site && o.via == t.via && o.nr.same(&t.nr) {
                    if (0..6).all(|k| o.a[k].same(&t.a[k])) {
                        return;
                    }
                    // Two paths to the same site disagree: keep what both say.
                    if o.via == 0 || o.round == t.round {
                        for k in 0..6 {
                            o.a[k] = o.a[k].join(t.a[k]);
                        }
                        return;
                    }
                }
            }
        }
        if self.regions[r].tpl.len() >= TPL_CAP {
            // Too many to keep apart. Keep the numbers exact, give up the arguments.
            if self.regions[r].tpl.iter().any(|o| o.site == 0 && o.nr.same(&t.nr)) {
                return;
            }
            t.site = 0;
            t.via = 0;
            t.via_target = 0;
            t.chain = None;
            t.callee = None;
            t.a = [UNK; 6];
        }
        self.regions[r].tpl.push(t);
    }

    /// A value from a callee's summary, seen from the call site.
    /// `pushed`: what the transfer put on the stack (8 for a call, nothing
    /// for a jump).
    fn subst(v: Val, s: &St, pushed: i64) -> Val {
        let out = match v.k {
            Kind::Entry => {
                if v.r as usize == RSP {
                    UNK
                } else {
                    s.r[v.r as usize]
                }
            }
            Kind::Slot => {
                // The callee's entry stack pointer is ours, minus the
                // return address if one was pushed.
                if s.r[RSP].k != Kind::StackAddr {
                    return UNK;
                }
                let off = s.r[RSP].v - pushed + v.v;
                let idx = off / 8 + SLOT_BIAS;
                if off % 8 != 0 || idx < 0 || idx >= NSLOT as i64 {
                    return UNK;
                }
                s.s[idx as usize]
            }
            _ => return v,
        };
        if out.k == Kind::StackAddr {
            return UNK;
        }
        out.width(v.w)
    }

    #[allow(clippy::too_many_arguments)]
    fn on_transfer(
        &mut self,
        r: usize,
        mode: Mode,
        kind: u8,
        target: u64,
        slot: Option<GotSlot>,
        s: &St,
        at: u64,
        len: u8,
    ) {
        let name = slot.as_ref().and_then(|sl| sl.name.clone());
        let internal = match &slot {
            Some(sl) if sl.name.is_some() => 0,
            Some(sl) => sl.local,
            None => target,
        };
        let callee = if internal != 0 { self.region_at(internal) } else { None };
        match mode {
            Mode::Record => {
                if callee.is_none() && name.is_none() {
                    return;
                }
                let target = callee.map(|c| self.regions[c].addr).unwrap_or(0);
                self.regions[r].edges.push(Edge { target, name });
            }
            Mode::Instantiate => {
                let src: Vec<Tpl> = if let Some(c) = callee {
                    self.regions[c].tpl.clone()
                } else if let Some(n) = &name {
                    self.imports.get(n).cloned().unwrap_or_default()
                } else {
                    Vec::new()
                };
                for mut t in src {
                    if !self.tpl_open(&t) || t.round != self.cur_round - 1 {
                        continue;
                    }
                    let pushed = if kind == K_CALL || kind == K_CALL_MEM || kind == K_RELAY { 8 } else { 0 };
                    t.nr = Self::subst(t.nr, s, pushed);
                    for k in 0..6 {
                        t.a[k] = Self::subst(t.a[k], s, pushed);
                    }
                    if t.depth >= MAX_DEPTH {
                        // Followed far enough: whatever is still open stays unknown.
                        if t.nr.is_open() {
                            t.nr = UNK;
                        }
                        for k in 0..6 {
                            if t.a[k].is_open() {
                                t.a[k] = UNK;
                            }
                        }
                    }
                    if t.via != 0 {
                        t.chain = Some(Arc::new(Link {
                            object: t.via_object.take().unwrap_or_else(|| self.path.clone()),
                            at: t.via,
                            len: t.via_len,
                            kind: t.via_kind,
                            callee: t.callee.take(),
                            target: t.via_target,
                            next: t.chain.take(),
                        }));
                    }
                    t.via_object = Some(self.path.clone());
                    t.via = at;
                    t.via_len = len;
                    t.via_kind = kind;
                    t.callee = name.clone();
                    t.via_target = match (&slot, callee) {
                        (None, Some(c)) if kind == K_CALL || kind == K_JMP => self.regions[c].addr,
                        _ => 0,
                    };
                    t.depth += 1;
                    t.round = self.cur_round;
                    self.tpl_add(r, t);
                }
            }
            Mode::Flow => {}
        }
    }

    /// If `a` is a stub that jumps through a GOT slot, the slot.
    fn thunk_slot(&self, mut a: u64) -> Option<GotSlot> {
        for _ in 0..2 {
            let i = self.decode(a)?;
            if i.mnemonic() == Mnemonic::Endbr64 {
                a += i.len() as u64;
                continue;
            }
            if i.mnemonic() == Mnemonic::Jmp && i.op0_kind() == OpKind::Memory && i.is_ip_rel_memory_operand() {
                return self.slot_at(i.ip_rel_memory_address()).cloned();
            }
            return None;
        }
        None
    }

    fn flow_to(&mut self, a: u64, s: &St, havoc: bool) {
        match self.heads.get_mut(&a) {
            None => {
                let mut st = *s;
                for v in st.r.iter_mut().chain(st.s.iter_mut()) {
                    v.def = 0;
                }
                if havoc {
                    st.havoc();
                }
                self.heads.insert(a, Head { st, queued: true });
                self.work.push(a);
            }
            Some(h) => {
                if !h.st.join(s) || h.queued {
                    return;
                }
                h.queued = true;
                self.work.push(a);
            }
        }
    }

    fn clobber_after_call(&self, s: &mut St) {
        if self.is_go {
            for i in 0..16 {
                if i != RSP && i != RBP {
                    s.r[i] = UNK;
                }
            }
            // A Go function's own frame holds nothing it expects a call
            // to keep, but the slots above its return address are another
            // matter: they are where it was told to spill its register
            // arguments (or, for assembly, where its arguments are), and no
            // callee of its own is given them.
            if s.esc || s.r[RSP].k != Kind::StackAddr {
                s.wipe_slots();
            } else {
                for i in 0..=SLOT_BIAS as usize {
                    s.s[i] = UNK;
                }
            }
            return;
        }
        for i in [RAX, RCX, RDX, RSI, RDI, R8, R9, R10, R11] {
            s.r[i] = UNK;
        }
        if s.esc || s.r[RSP].k != Kind::StackAddr {
            s.wipe_slots();
        } else {
            // The callee's own frame is below ours.
            for i in 0..NSLOT {
                if (i as i64 - SLOT_BIAS) * 8 < s.r[RSP].v {
                    s.s[i] = UNK;
                }
            }
        }
    }

    // ------------------------------------------------------------ states

    fn get_reg(s: &St, reg: Register) -> Val {
        match gpr(reg) {
            Some((idx, 8)) => s.r[idx],
            Some((idx, 4)) => s.r[idx].width(Width::Zero32),
            _ => UNK,
        }
    }

    fn set_reg(s: &mut St, reg: Register, v: Val) {
        match gpr(reg) {
            Some((idx, 8)) => s.r[idx] = v,
            Some((idx, 4)) => s.r[idx] = v.width(Width::Zero32),
            Some((idx, _)) => s.r[idx] = UNK,
            None => {}
        }
    }

    /// The instruction's memory operand as an offset in the stack frame
    /// (0: the return address): Ok(Some(off)) resolved, Ok(None) not the
    /// stack, Err(()) the stack but unknown where.
    fn mem_off(s: &St, i: &Instruction) -> Result<Option<i64>, ()> {
        if i.segment_prefix() != Register::None {
            return Ok(None);
        }
        let Some((idx, 8)) = gpr(i.memory_base()) else { return Ok(None) };
        if s.r[idx].k != Kind::StackAddr {
            return if idx == RSP || idx == RBP { Err(()) } else { Ok(None) };
        }
        if i.memory_index() != Register::None {
            return Err(());
        }
        Ok(Some(s.r[idx].v + i.memory_displacement64() as i64))
    }

    /// A write of `size` bytes at a known frame offset. Every slot it
    /// touches is now unknown, unless it is exactly one slot. Slots outside
    /// the tracked range were never known.
    fn store_at(s: &mut St, off: i64, size: i64, v: Val) {
        let exact = size == 8 && off % 8 == 0;
        let first = off.div_euclid(8) + SLOT_BIAS;
        let last = (off + size.max(1) - 1).div_euclid(8) + SLOT_BIAS;
        for slot in first.max(0)..=last.min(NSLOT as i64 - 1) {
            s.s[slot as usize] = if exact { v } else { UNK };
        }
    }

    fn store(s: &mut St, i: &Instruction, v: Val) {
        match Self::mem_off(s, i) {
            Ok(Some(off)) => match i.memory_size().size() {
                0 => s.wipe_slots(),
                size => Self::store_at(s, off, size as i64, v),
            },
            Err(()) => s.wipe_slots(),
            Ok(None) => {
                if s.esc {
                    s.wipe_slots()
                }
            }
        }
    }

    fn load_mem(s: &St, i: &Instruction) -> Val {
        let slot = match Self::mem_off(s, i) {
            Ok(Some(off)) if off % 8 == 0 => off / 8 + SLOT_BIAS,
            _ => return UNK,
        };
        if slot < 0 || slot >= NSLOT as i64 {
            return UNK;
        }
        match i.memory_size().size() {
            8 => s.s[slot as usize],
            4 => s.s[slot as usize].width(Width::Zero32),
            _ => UNK,
        }
    }

    fn rsp_slot(s: &St) -> Option<usize> {
        if s.r[RSP].k != Kind::StackAddr {
            return None;
        }
        let off = s.r[RSP].v;
        let slot = off / 8 + SLOT_BIAS;
        (off % 8 == 0 && slot >= 0 && slot < NSLOT as i64).then_some(slot as usize)
    }

    // -------------------------------------------------------------- block

    /// Run one block from `a` with state `s`.
    fn run_block(&mut self, r: usize, mut a: u64, mut s: St, mode: Mode) {
        let r_addr = self.regions[r].addr;
        let havoc = self.regions[r].havoc;
        let mut first = true;
        for _ in 0..100_000 {
            let f = self.flag(a);
            if f & F_INSN == 0 {
                return;
            }
            if !first {
                if f & F_CUT != 0 {
                    // Fell through into another function: a call in all but name.
                    self.on_transfer(r, mode, K_FALL, a, None, &s, a, 0);
                    return;
                }
                if f & F_JT != 0 {
                    if mode == Mode::Flow {
                        self.flow_to(a, &s, havoc);
                    }
                    return;
                }
            }
            first = false;
            let Some(i) = self.decode(a) else { return };
            let ip = a;
            a += i.len() as u64;

            if i.mnemonic() == Mnemonic::Syscall {
                if mode == Mode::Record {
                    let t = Tpl {
                        origin: self.path.clone(),
                        site: ip,
                        nr: s.r[RAX],
                        a: [s.r[RDI], s.r[RSI], s.r[RDX], s.r[R10], s.r[R8], s.r[R9]],
                        via: 0,
                        via_len: 0,
                        via_kind: K_SYSCALL,
                        callee: None,
                        via_target: 0,
                        depth: 0,
                        via_object: None,
                        chain: None,
                        strings: Vec::new(),
                        round: 0,
                    };
                    self.mark(ip, F_SEEN);
                    self.tpl_add(r, t);
                }
                s.r[RAX] = UNK;
                s.r[RCX] = UNK;
                s.r[R11] = UNK;
                continue;
            }

            let flow = i.flow_control();
            let direct = i.op0_kind() == OpKind::NearBranch64;
            let ip_rel = i.op0_kind() == OpKind::Memory && i.is_ip_rel_memory_operand();
            match flow {
                FlowControl::Call | FlowControl::IndirectCall => {
                    let (target, slot, kind) = if direct {
                        let t = i.near_branch_target();
                        (t, self.thunk_slot(t), K_CALL)
                    } else if ip_rel {
                        (0, self.slot_at(i.ip_rel_memory_address()).cloned(), K_CALL_MEM)
                    } else {
                        (0, None, K_CALL)
                    };
                    if target != 0 && self.restarts.contains(&target) {
                        return;
                    }
                    if target != 0 || slot.is_some() {
                        self.on_transfer(r, mode, kind, target, slot, &s, ip, i.len() as u8);
                    } else if !self.relays.is_empty() && !matches!(s.r[RDI].k, Kind::Unknown | Kind::StackAddr | Kind::Image) {
                        for k in 0..self.relays.len() {
                            self.on_transfer(r, mode, K_RELAY, self.relays[k], None, &s, ip, i.len() as u8);
                        }
                    }
                    self.clobber_after_call(&mut s);
                    continue;
                }
                FlowControl::ConditionalBranch if direct => {
                    let target = i.near_branch_target();
                    if self.has(target, F_CUT) && target != r_addr {
                        self.on_transfer(r, mode, K_JMP, target, None, &s, ip, i.len() as u8);
                    } else if mode == Mode::Flow {
                        self.flow_to(target, &s, havoc);
                    }
                    // The branch target may use the constant for something
                    // else: its immediate is no longer ours alone to change.
                    for v in s.r.iter_mut().chain(s.s.iter_mut()) {
                        v.def = 0;
                    }
                    continue;
                }
                FlowControl::UnconditionalBranch | FlowControl::IndirectBranch => {
                    let (target, slot, kind) = if direct {
                        let t = i.near_branch_target();
                        (t, self.thunk_slot(t), K_JMP)
                    } else if ip_rel {
                        (0, self.slot_at(i.ip_rel_memory_address()).cloned(), K_JMP_MEM)
                    } else {
                        (0, None, K_JMP)
                    };
                    if slot.is_some() || (target != 0 && (self.has(target, F_CUT) || self.text_of(target).is_none())) {
                        self.on_transfer(r, mode, kind, target, slot, &s, ip, i.len() as u8);
                    } else if target != 0 {
                        if mode == Mode::Flow {
                            self.flow_to(target, &s, havoc);
                        }
                    } else {
                        self.region_ijmp = true; // jump table or computed jump
                    }
                    return;
                }
                FlowControl::Return => return,
                _ => {}
            }
            if matches!(i.mnemonic(), Mnemonic::Ud2 | Mnemonic::Hlt | Mnemonic::Int3) {
                return;
            }

            // Reading a register ends any claim that its constant has one use.
            let mut written: [bool; 16] = [false; 16];
            let mut implicit_store = false;
            {
                let info = self.info.info(&i);
                for u in info.used_registers() {
                    let Some((idx, _)) = gpr(u.register()) else { continue };
                    match u.access() {
                        OpAccess::Read | OpAccess::CondRead => s.r[idx].def = 0,
                        OpAccess::Write | OpAccess::CondWrite => written[idx] = true,
                        OpAccess::ReadWrite | OpAccess::ReadCondWrite => {
                            s.r[idx].def = 0;
                            written[idx] = true;
                        }
                        _ => {}
                    }
                }
                for m in info.used_memory() {
                    if matches!(
                        m.access(),
                        OpAccess::Write | OpAccess::CondWrite | OpAccess::ReadWrite | OpAccess::ReadCondWrite
                    ) && (i.op_count() == 0 || !(0..i.op_count()).any(|k| i.op_kind(k) == OpKind::Memory))
                    {
                        implicit_store = true;
                    }
                }
            }

            let k0 = if i.op_count() > 0 { i.op0_kind() } else { OpKind::FarBranch16 };
            let k1 = if i.op_count() > 1 { i.op1_kind() } else { OpKind::FarBranch16 };
            let is_imm = |k: OpKind| {
                matches!(
                    k,
                    OpKind::Immediate8
                        | OpKind::Immediate16
                        | OpKind::Immediate32
                        | OpKind::Immediate64
                        | OpKind::Immediate8to16
                        | OpKind::Immediate8to32
                        | OpKind::Immediate8to64
                        | OpKind::Immediate32to64
                )
            };
            match i.mnemonic() {
                Mnemonic::Mov if i.op_count() == 2 && k0 == OpKind::Register => {
                    let v = if is_imm(k1) {
                        Val { def: self.imm_def(&i), ..Val::constant(i.immediate(1) as i64) }
                    } else if k1 == OpKind::Register {
                        Val { def: 0, ..Self::get_reg(&s, i.op1_register()) }
                    } else if k1 == OpKind::Memory {
                        if i.is_ip_rel_memory_operand() {
                            // Loading a function's address out of the GOT.
                            if let Some(sl) = self.slot_at(i.ip_rel_memory_address()).cloned() {
                                match sl.name {
                                    Some(n) => {
                                        if !self.taken_imports.contains(&n) {
                                            self.taken_imports.push(n)
                                        }
                                    }
                                    None => self.mark(sl.local, F_TAKEN),
                                }
                            }
                        }
                        let fixed = if i.is_ip_rel_memory_operand() {
                            self.global_const(i.ip_rel_memory_address(), i.memory_size().size())
                        } else if i.memory_base() == Register::None && i.memory_index() == Register::None {
                            self.global_const(i.memory_displacement64(), i.memory_size().size())
                        } else {
                            None
                        };
                        match fixed {
                            Some(v) => Val::constant(v),
                            None => Val { def: 0, ..Self::load_mem(&s, &i) },
                        }
                    } else {
                        UNK
                    };
                    Self::set_reg(&mut s, i.op0_register(), v);
                    continue;
                }
                Mnemonic::Mov if i.op_count() == 2 && k0 == OpKind::Memory => {
                    let v = if is_imm(k1) {
                        let def = if i.memory_size().size() == 8 { self.imm_def(&i) } else { 0 };
                        Val { def, ..Val::constant(i.immediate(1) as i64) }
                    } else if k1 == OpKind::Register {
                        let v = Val { def: 0, ..Self::get_reg(&s, i.op1_register()) };
                        if v.k == Kind::StackAddr {
                            s.esc = true;
                        }
                        v
                    } else {
                        UNK
                    };
                    Self::store(&mut s, &i, v);
                    continue;
                }
                Mnemonic::Movsxd if i.op_count() == 2 && k0 == OpKind::Register => {
                    let v = match k1 {
                        OpKind::Register => Self::get_reg(&s, i.op1_register()),
                        OpKind::Memory => Self::load_mem(&s, &i),
                        _ => UNK,
                    };
                    Self::set_reg(&mut s, i.op0_register(), Val { def: 0, ..v }.width(Width::Sign32));
                    continue;
                }
                Mnemonic::Xor | Mnemonic::Sub
                    if i.op_count() == 2
                        && k0 == OpKind::Register
                        && k1 == OpKind::Register
                        && i.op0_register() == i.op1_register() =>
                {
                    Self::set_reg(&mut s, i.op0_register(), Val::constant(0));
                    continue;
                }
                Mnemonic::Add | Mnemonic::Sub if i.op_count() == 2 && k0 == OpKind::Register && is_imm(k1) => {
                    if let Some((idx, 8)) = gpr(i.op0_register()) {
                        if s.r[idx].k == Kind::StackAddr {
                            let imm = i.immediate(1) as i64;
                            s.r[idx].v += if i.mnemonic() == Mnemonic::Add { imm } else { -imm };
                            continue;
                        }
                    }
                }
                Mnemonic::Lea if i.op_count() == 2 && k0 == OpKind::Register => {
                    let mut v = UNK;
                    if i.is_ip_rel_memory_operand() {
                        self.mark(i.ip_rel_memory_address(), F_TAKEN);
                        v = Val { k: Kind::Image, v: i.ip_rel_memory_address() as i64, ..UNK };
                    } else if let Some((idx, 8)) = gpr(i.memory_base()) {
                        if s.r[idx].k == Kind::StackAddr && i.memory_index() == Register::None {
                            v = s.r[idx];
                            v.v += i.memory_displacement64() as i64;
                            if !matches!(gpr(i.op0_register()), Some((RSP, _)) | Some((RBP, _))) {
                                s.esc = true;
                            }
                        }
                    }
                    Self::set_reg(&mut s, i.op0_register(), v);
                    continue;
                }
                Mnemonic::Push => {
                    if s.r[RSP].k == Kind::StackAddr {
                        let v = if is_imm(k0) {
                            Val { def: self.imm_def(&i), ..Val::constant(i.immediate(0) as i64) }
                        } else if k0 == OpKind::Register {
                            Val { def: 0, ..Self::get_reg(&s, i.op0_register()) }
                        } else {
                            UNK
                        };
                        s.r[RSP].v -= 8;
                        let off = s.r[RSP].v;
                        Self::store_at(&mut s, off, 8, if v.k == Kind::StackAddr { UNK } else { v });
                    } else {
                        s.wipe_slots();
                    }
                    continue;
                }
                Mnemonic::Pop if s.r[RSP].k == Kind::StackAddr && k0 == OpKind::Register => {
                    let v = Self::rsp_slot(&s).map(|slot| s.s[slot]).unwrap_or(UNK);
                    s.r[RSP].v += 8;
                    Self::set_reg(&mut s, i.op0_register(), Val { def: 0, ..v });
                    continue;
                }
                Mnemonic::Leave => {
                    s.r[RSP] = s.r[RBP];
                    if s.r[RSP].k == Kind::StackAddr {
                        s.r[RBP] = Self::rsp_slot(&s).map(|slot| s.s[slot]).unwrap_or(UNK);
                        s.r[RSP].v += 8;
                    } else {
                        s.r[RBP] = UNK;
                    }
                    continue;
                }
                Mnemonic::Cdqe => {
                    s.r[RAX] = s.r[RAX].width(Width::Sign32);
                    continue;
                }
                Mnemonic::Nop | Mnemonic::Endbr64 | Mnemonic::Cmp | Mnemonic::Test => continue,
                _ => {}
            }

            // Everything else: what it writes becomes unknown.
            for (idx, w) in written.iter().enumerate() {
                if *w {
                    s.r[idx] = UNK;
                }
            }
            for k in 0..i.op_count() {
                match i.op_kind(k) {
                    OpKind::Memory => {
                        let info = self.info.info(&i);
                        let writes = info.used_memory().iter().any(|m| {
                            matches!(
                                m.access(),
                                OpAccess::Write | OpAccess::CondWrite | OpAccess::ReadWrite | OpAccess::ReadCondWrite
                            )
                        });
                        if writes {
                            Self::store(&mut s, &i, UNK);
                        }
                    }
                    kind if is_imm(kind) && !self.elf.is_pie() => {
                        let imm = i.immediate(k);
                        self.mark(imm, F_TAKEN);
                    }
                    _ => {}
                }
            }
            if implicit_store || i.has_rep_prefix() || i.has_repne_prefix() {
                s.wipe_slots();
            }
        }
    }

    /// Dataflow over one function, then one more walk in `mode`.
    fn analyze(&mut self, r: usize, mode: Mode) {
        let addr = self.regions[r].addr;
        for _attempt in 0..2 {
            let mut steps = 0;
            self.heads.clear();
            self.work.clear();
            self.region_ijmp = false;
            self.run_block(r, addr, St::entry(), Mode::Flow);
            while let Some(a) = self.work.pop() {
                steps += 1;
                if steps > 20_000 {
                    self.work.push(a);
                    break;
                }
                let h = self.heads.get_mut(&a).unwrap();
                h.queued = false;
                let st = h.st;
                self.run_block(r, a, st, Mode::Flow);
            }
            if (self.region_ijmp || !self.work.is_empty()) && !self.regions[r].havoc {
                // A jump we cannot follow, or no fixed point in the budget:
                // redo it trusting nothing across block boundaries.
                self.regions[r].havoc = true;
                continue;
            }
            break;
        }
        self.run_block(r, addr, St::entry(), mode);
        let mut heads: Vec<(u64, St)> = self.heads.iter().map(|(a, h)| (*a, h.st)).collect();
        heads.sort_by_key(|(a, _)| *a);
        for (a, st) in heads {
            self.run_block(r, a, st, mode);
        }
    }

    // ------------------------------------------------------------- driver

    /// The forwarding functions of a modelled library: private functions
    /// that do nothing but jump to `syscall`.
    fn find_relays(&mut self) {
        let soname = self.elf.dynamic().iter().find(|(tag, _)| *tag == elf::DT_SONAME).map(|(_, v)| *v);
        let modelled = soname
            .and_then(|v| self.elf.dynstr(&self.elf.dynamic(), v))
            .is_some_and(|name| RELAY_MODELS.contains(&name));
        if !modelled {
            return;
        }
        for r in 0..self.regions.len() {
            let addr = self.regions[r].addr;
            if self.exports.iter().any(|(_, a)| *a == addr) {
                continue;
            }
            let mut a = addr;
            for _ in 0..3 {
                let Some(i) = self.decode(a) else { break };
                if i.flow_control() == FlowControl::UnconditionalBranch && i.op0_kind() == OpKind::NearBranch64 {
                    let slot = self.thunk_slot(i.near_branch_target());
                    if slot.and_then(|s| s.name).is_some_and(|n| &*n == "syscall") {
                        self.relays.push(addr);
                    }
                    break;
                }
                if i.flow_control() != FlowControl::Next {
                    break;
                }
                a += i.len() as u64;
            }
        }
    }

    pub fn run(mut self) -> Output {
        self.sweep();
        self.find_relays();
        // Round 0: system call sites and the call graph.
        for r in 0..self.regions.len() {
            self.analyze(r, Mode::Record);
        }
        for r in 0..self.regions.len() {
            for e in 0..self.regions[r].edges.len() {
                let (target, name) = (self.regions[r].edges[e].target, self.regions[r].edges[e].name.clone());
                if target != 0 {
                    if let Some(c) = self.region_at(target) {
                        if self.regions[c].callers.last() != Some(&(r as u32)) {
                            self.regions[c].callers.push(r as u32);
                        }
                    }
                } else if let Some(n) = name {
                    if self.imports.contains_key(&n) {
                        let callers = self.import_callers.entry(n).or_default();
                        if callers.last() != Some(&(r as u32)) {
                            callers.push(r as u32);
                        }
                    }
                }
            }
        }
        // Later rounds: carry open summaries up to the callers that close them.
        for round in 1..=(MAX_DEPTH as i16 + 2) {
            self.cur_round = round;
            for r in self.regions.iter_mut() {
                r.queued = false;
            }
            let mut queue: Vec<u32> = Vec::new();
            for r in &self.regions {
                if r.tpl.iter().any(|t| t.round == round - 1 && self.tpl_open(t)) {
                    queue.extend(&r.callers);
                }
            }
            if round == 1 {
                for callers in self.import_callers.values() {
                    queue.extend(callers);
                }
            }
            if queue.is_empty() {
                break;
            }
            for c in queue {
                self.regions[c as usize].queued = true;
            }
            for r in 0..self.regions.len() {
                if self.regions[r].queued {
                    self.analyze(r, Mode::Instantiate);
                }
            }
        }
        self.emit()
    }

    fn emit(self) -> Output {
        let mut out = Output { is_go: self.is_go, functions: self.regions.len(), ..Default::default() };
        for t in &self.texts {
            for (i, f) in t.flags.iter().enumerate() {
                if f & F_SYSCALL != 0 {
                    out.syscall_insns += 1;
                    if f & F_SEEN == 0 {
                        // Not reached from any entry we know: assume nothing.
                        out.records.push(Record {
                            region: 0,
                            open: false,
                            origin: self.path.clone(),
                            site: t.lo + i as u64,
                            nr: None,
                            args: [None; 6],
                            paths: Default::default(),
                            via: 0,
                            via_len: 0,
                            via_kind: K_SYSCALL,
                            callee: None,
                            via_target: 0,
                            nr_imm: 0,
                            depth: 0,
                            chain: Vec::new(),
                        });
                    }
                }
            }
        }
        out.taken_imports = self.taken_imports.clone();
        out.relays = self.relays.clone();
        for (name, addr) in &self.exports {
            let Some(r) = self.region_at(*addr) else { continue };
            out.exports.push((name.clone(), *addr));
            for t in &self.regions[r].tpl {
                if self.tpl_open(t) {
                    // Pointers into this object mean nothing to an importer:
                    // hand over the text they point at, or nothing.
                    let mut t = t.clone();
                    for k in 0..7 {
                        let v = if k == 6 { t.nr } else { t.a[k] };
                        if v.is_pointer() {
                            let new = match self.path_of(&v) {
                                Some(text) => {
                                    t.strings.push(text);
                                    Val { k: Kind::Str, v: t.strings.len() as i64 - 1, ..UNK }
                                }
                                None => UNK,
                            };
                            if k == 6 {
                                t.nr = new
                            } else {
                                t.a[k] = new
                            }
                        }
                    }
                    out.summaries.push((name.clone(), t));
                }
            }
        }
        let mut prev = 0u64;
        for r in &self.regions {
            let f = self.flag(r.addr);
            let orph = f & F_ORPH != 0;
            if f & F_TAKEN != 0 && !self.relays.contains(&r.addr) {
                out.taken.push(r.addr);
            }
            if orph {
                out.orphans.push(r.addr);
                if prev != 0 {
                    out.edges.push((prev, Target::Local(r.addr)));
                }
            } else {
                prev = r.addr;
            }
            let mut seen: Vec<(u64, Option<&Arc<str>>)> = Vec::new();
            for e in &r.edges {
                let key = (e.target, e.name.as_ref());
                if seen.contains(&key) {
                    continue;
                }
                seen.push(key);
                out.edges.push((
                    r.addr,
                    if e.target != 0 { Target::Local(e.target) } else { Target::Import(e.name.clone().unwrap()) },
                ));
            }
            for t in &r.tpl {
                let n = self.nargs_of(&t.nr);
                let mut args = [None; 6];
                let mut paths: [Option<Arc<str>>; 6] = Default::default();
                let nr = t.nr.as_const();
                let mask = nr.and_then(|n| self.path_args.get(n as usize).copied()).unwrap_or(0);
                for (k, a) in t.a.iter().enumerate() {
                    if k < n {
                        args[k] = a.as_const();
                        if mask & (1 << k) != 0 {
                            paths[k] = self.path_of(a);
                            if paths[k].is_some() {
                                // The pointer's value is the loader's business.
                                args[k] = None;
                            }
                        }
                    }
                }
                if nr.is_none() && *t.origin == *self.path {
                    if let Some(sym) = self.sym_at(t.site) {
                        out.symbols.insert(t.site, sym);
                    }
                }
                if nr.is_none() {
                    // The function a call of unknown number is made from.
                    if let Some(sym) = self.sym_at(r.addr) {
                        out.symbols.entry(r.addr).or_insert(sym);
                    }
                }
                out.records.push(Record {
                    region: r.addr,
                    open: self.tpl_open(t),
                    origin: t.origin.clone(),
                    site: t.site,
                    nr,
                    args,
                    paths,
                    via: t.via,
                    via_len: t.via_len,
                    via_kind: t.via_kind,
                    callee: t.callee.clone(),
                    via_target: t.via_target,
                    nr_imm: if nr.is_some() { t.nr.def } else { 0 },
                    depth: t.depth,
                    chain: std::iter::successors(t.chain.clone(), |l| l.next.clone()).collect(),
                });
            }
        }
        out
    }
}

/// Analyse one object. `imports`: summaries of functions other objects
/// export, by name; only the ones this object calls matter.
pub fn extract(path: &str, elf: &Elf, arity: &[i32], path_args: &[u8], imports: &[(Arc<str>, Tpl)]) -> Output {
    let mut o = Object::load(path, elf, arity, path_args);
    o.set_imports(imports);
    o.run()
}

/// Function entry points and names from a Go binary's line table (the
/// layout Go has used since 1.18).
fn gopclntab(elf: &Elf) -> Vec<(u64, String)> {
    let mut out = Vec::new();
    let Some(sec) = elf.shdrs.iter().find(|s| elf.section_name(s) == ".gopclntab") else { return out };
    let (lo, hi) = (sec.offset as usize, (sec.offset + sec.size) as usize);
    let Some(d) = elf.data.get(lo..hi) else { return out };
    let magic = elf::u32_at(d, 0);
    if !matches!(magic, Some(0xffff_fff0) | Some(0xffff_fff1)) || d.get(7) != Some(&8) {
        return out;
    }
    let word = |k: usize| elf::u64_at(d, 8 + 8 * k);
    let (Some(nfunc), Some(text), Some(names), Some(tab)) = (word(0), word(2), word(3), word(7)) else { return out };
    let (names, tab) = (names as usize, tab as usize);
    for k in 0..nfunc as usize {
        let (Some(entry), Some(func)) = (elf::u32_at(d, tab + 8 * k), elf::u32_at(d, tab + 8 * k + 4)) else { break };
        let Some(name_off) = elf::u32_at(d, tab + func as usize + 4) else { break };
        let start = names + name_off as usize;
        let Some(len) = d.get(start..).and_then(|r| r.iter().position(|b| *b == 0)) else { break };
        out.push((text + entry as u64, String::from_utf8_lossy(&d[start..start + len]).into_owned()));
    }
    out
}

// --------------------------------------------------------------------- CLI

/// Which arguments of a system call are paths, as a bit mask.
fn path_mask(name: &str) -> u8 {
    match name {
        "open" | "creat" | "stat" | "lstat" | "access" | "readlink" | "execve" | "chdir" | "unlink" | "rmdir"
        | "mkdir" | "chmod" | "chown" | "lchown" | "truncate" | "statfs" | "chroot" | "mknod" | "utime"
        | "utimes" | "swapon" | "acct" | "uselib" => 1,
        "openat" | "openat2" | "newfstatat" | "statx" | "faccessat" | "faccessat2" | "readlinkat" | "execveat"
        | "unlinkat" | "mkdirat" | "fchmodat" | "fchmodat2" | "fchownat" | "utimensat" | "mknodat"
        | "inotify_add_watch" | "name_to_handle_at" | "futimesat" => 2,
        "rename" | "link" | "symlink" | "mount" | "pivot_root" => 3,
        "renameat" | "renameat2" | "linkat" => 0b1010,
        "symlinkat" => 0b101,
        _ => 0,
    }
}

pub struct Table {
    pub arity: Vec<i32>,
    pub path_args: Vec<u8>,
    /// number, argument count, name, entry point
    pub rows: Vec<(i64, usize, String, String)>,
}

pub fn read_table(path: &str) -> Result<Table, String> {
    let (arity, rows) = read_arity(path)?;
    let mut path_args = vec![0u8; arity.len()];
    for (nr, _, name, _) in &rows {
        if (0..path_args.len() as i64).contains(nr) {
            path_args[*nr as usize] = path_mask(name);
        }
    }
    Ok(Table { arity, path_args, rows })
}

pub fn read_arity(path: &str) -> Result<(Vec<i32>, Vec<(i64, usize, String, String)>), String> {
    let text = std::fs::read_to_string(path).map_err(|e| format!("{path}: {e}"))?;
    let mut arity = vec![-1; 1024];
    let mut table = Vec::new();
    for line in text.lines() {
        let f: Vec<&str> = line.split('\t').collect();
        if f.len() < 4 {
            continue;
        }
        let (nr, n): (i64, usize) = (
            f[0].parse().map_err(|_| format!("{path}: bad number {}", f[0]))?,
            f[1].parse().map_err(|_| format!("{path}: bad argument count {}", f[1]))?,
        );
        if (0..1024).contains(&nr) {
            arity[nr as usize] = n as i32;
        }
        table.push((nr, n, f[2].to_string(), f[3].to_string()));
    }
    Ok((arity, table))
}

/// `nixamura callsites <elf> <syscalls.tsv>`: print one object's call sites,
/// without wrapper summaries from other objects. For looking at what the
/// analysis sees.
pub fn main(args: &[String]) -> Result<(), String> {
    let [path, table] = args else {
        return Err("usage: nixamura callsites <elf> <syscalls.tsv>".into());
    };
    let table = read_table(table)?;
    let data = std::fs::read(path).map_err(|e| format!("{path}: {e}"))?;
    let elf = Elf::parse(data).ok_or_else(|| format!("{path}: not an x86-64 ELF executable or shared object"))?;
    let out = extract(path, &elf, &table.arity, &table.path_args, &[]);
    println!(
        "# go={} syscall instructions={} functions={} exports={} summaries={}",
        out.is_go,
        out.syscall_insns,
        out.functions,
        out.exports.len(),
        out.summaries.len()
    );
    let show = |v: Option<i64>| v.map(|v| format!("C{v}")).unwrap_or_else(|| "U".into());
    for r in &out.records {
        let args: Vec<String> = r.args.iter().map(|a| show(*a)).collect();
        println!(
            "I\t{:#x}\t{}\t{}\t{:#x}\t{}\t{}\t{:#x}\t{}\t{}\t{}\t{:#x}\t{}\t{}",
            r.region,
            r.open as u8,
            r.origin,
            r.site,
            show(r.nr),
            args.join("\t"),
            r.via,
            r.via_len,
            r.via_kind,
            r.callee.as_deref().unwrap_or("-"),
            r.nr_imm,
            r.depth,
            r.paths.iter().flatten().map(|p| &**p).collect::<Vec<_>>().join(" ")
        );
        if r.nr.is_none() && !r.open {
            println!("U\t{:#x}\t{}", r.region, out.symbols.get(&r.region).map(|s| &**s).unwrap_or("-"));
        }
    }
    for (from, to) in &out.edges {
        match to {
            Target::Local(a) => println!("E\t{from:#x}\t{a:#x}"),
            Target::Import(n) => println!("E\t{from:#x}\t@{n}"),
        }
    }
    Ok(())
}
