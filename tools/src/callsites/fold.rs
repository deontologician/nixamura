//! Reads of a file fixed at build time, done without the kernel.
//!
//! A program that does
//!
//! ```c
//! fd = open("/nix/store/...-foo/config", O_RDONLY);
//! n = read(fd, buf, size);
//! close(fd);
//! ```
//!
//! asks the kernel three times for bytes that were known when the image was
//! built. If the descriptor provably goes nowhere else, the three calls can
//! be replaced: the open returns a number no real descriptor can have, the
//! read copies from the file's bytes carried in the program itself, and the
//! close does nothing.
//!
//! This module finds the places where that is provable. It works on one
//! function at a time, on the instructions as compiled:
//!
//!   * the open is a call to the C library's `open`/`open64`/`openat` whose
//!     path is the address of a string in a read-only segment and whose
//!     flags are a constant, both set in the same basic block as the call;
//!   * from the open's return on, the value is followed through registers
//!     along every path of the function. It may be copied between
//!     registers, tested for its sign or against -1, and passed as the first
//!     argument of calls to `read` and `close`. Anything else that could
//!     observe it (arithmetic, a store to memory, another call's argument,
//!     the function's return value, a comparison that distinguishes one
//!     descriptor number from another) disqualifies the open;
//!   * exactly one `read` call receives it, and no path runs that call
//!     twice for one open, so the read is always of the start of the file;
//!   * no path reaches the open again while an earlier descriptor is still
//!     in a register.
//!
//! The replaced `read` and `close` first compare their descriptor with the
//! marker value and go to the real function when it is anything else, so
//! the same call instructions keep working for other descriptors.
//!
//! What the analysis cannot see, and the planner therefore requires or
//! records as an assumption, is in tools/src/specialize.rs.

use super::*;
use iced_x86::{ConditionCode, FlowControl, OpAccess};
use std::collections::BTreeMap;

/// What the replaced open returns. Above the kernel's ceiling for descriptor
/// numbers (sysctl fs.nr_open cannot exceed 0x7fffffc0), so no real
/// descriptor equals it.
pub const MARKER: u32 = 0x7fff_fff1;

#[derive(Clone, Debug)]
pub struct CallAt {
    pub vaddr: u64,
    pub len: u8,
    /// K_CALL (direct, to a PLT stub) or K_CALL_MEM (through the GOT)
    pub kind: u8,
    /// the PLT stub for K_CALL, the GOT slot for K_CALL_MEM
    pub target: u64,
}

#[derive(Clone, Debug)]
pub struct Candidate {
    pub function: u64,
    pub open: CallAt,
    pub path: String,
    pub flags: i64,
    pub read: CallAt,
    pub closes: Vec<CallAt>,
}

const RAX: u16 = 1 << 0;
const RCX: u16 = 1 << 1;
const RDX: u16 = 1 << 2;
const RBX: u16 = 1 << 3;
const RBP: u16 = 1 << 5;
const RSI: u16 = 1 << 6;
const RDI: u16 = 1 << 7;
const R8: u16 = 1 << 8;
const R9: u16 = 1 << 9;
const ARGS: u16 = RDI | RSI | RDX | RCX | R8 | R9;
const CALLEE_SAVED: u16 = RBX | RBP | (1 << 12) | (1 << 13) | (1 << 14) | (1 << 15);

// How the flags depend on the descriptor, if they do.
const F_NONE: u8 = 0;
const F_TEST: u8 = 1; // test r, r         sign conditions are safe
const F_CMP_M1: u8 = 2; // cmp r, -1         equality is safe
const F_CMP_0: u8 = 3; // cmp r, 0          sign conditions are safe

#[derive(Clone, Copy, PartialEq, Eq)]
struct State {
    regs: u16,
    flags: u8,
    /// the descriptor may already have been read from
    read: bool,
}

impl State {
    fn live(&self) -> bool {
        self.regs != 0 || self.flags != F_NONE
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Lib {
    Open { path: usize, flags: usize },
    Read,
    Close,
    Other,
}

struct Call {
    lib: Lib,
    at: CallAt,
}

fn bit(reg: Register) -> Option<u16> {
    gpr(reg).map(|(n, _)| 1u16 << n)
}

/// Every provable open/read/close of a fixed store path in the object.
pub fn candidates(path: &str, elf: &Elf) -> Vec<Candidate> {
    let mut obj = Object::load(path, elf, &[], &[]);
    obj.sweep();
    let mut out = Vec::new();
    let mut info = InstructionInfoFactory::new();
    for r in 0..obj.regions.len() {
        let start = obj.regions[r].addr;
        let Some(t) = obj.text_of(start) else { continue };
        let hi = obj.texts[t].hi;
        let end = obj.regions.get(r + 1).map(|n| n.addr).filter(|a| *a <= hi).unwrap_or(hi);
        function(&obj, elf, start, end, &mut info, &mut out);
    }
    out
}

fn function(obj: &Object, elf: &Elf, start: u64, end: u64, info: &mut InstructionInfoFactory, out: &mut Vec<Candidate>) {
    // Decode the whole function; give up on anything that does not decode.
    let mut insns: Vec<Instruction> = Vec::new();
    let mut index: HashMap<u64, usize> = HashMap::new();
    let mut a = start;
    while a < end {
        let Some(i) = obj.decode(a) else { return };
        index.insert(a, insns.len());
        a += i.len() as u64;
        insns.push(i);
    }
    if a != end {
        return;
    }
    // Calls to the C library, by instruction.
    let mut calls: BTreeMap<usize, Call> = BTreeMap::new();
    for (k, i) in insns.iter().enumerate() {
        if i.mnemonic() != Mnemonic::Call {
            continue;
        }
        let (slot, kind, target) = match i.op0_kind() {
            OpKind::NearBranch64 => (obj.thunk_slot(i.near_branch_target()), K_CALL, i.near_branch_target()),
            OpKind::Memory if i.is_ip_rel_memory_operand() => {
                (obj.slot_at(i.ip_rel_memory_address()).cloned(), K_CALL_MEM, i.ip_rel_memory_address())
            }
            _ => (None, 0, 0),
        };
        let name = slot.as_ref().and_then(|s| s.name.as_deref()).unwrap_or("");
        let lib = match name {
            "open" | "open64" => Lib::Open { path: 7, flags: 6 },
            "openat" | "openat64" => Lib::Open { path: 6, flags: 2 },
            "read" => Lib::Read,
            "close" => Lib::Close,
            _ => Lib::Other,
        };
        calls.insert(k, Call { lib, at: CallAt { vaddr: i.ip(), len: i.len() as u8, kind, target } });
    }
    if !calls.values().any(|c| matches!(c.lib, Lib::Open { .. })) || !calls.values().any(|c| c.lib == Lib::Read) {
        return;
    }
    // Where a block can begin other than by falling into it.
    let mut leader = vec![false; insns.len()];
    for i in &insns {
        if matches!(i.flow_control(), FlowControl::ConditionalBranch | FlowControl::UnconditionalBranch)
            && i.op0_kind() == OpKind::NearBranch64
        {
            if let Some(k) = index.get(&i.near_branch_target()) {
                leader[*k] = true;
            }
        }
    }

    for (&k, call) in &calls {
        let Lib::Open { path, flags } = call.lib else { continue };
        let openat = flags == 2;
        // The arguments, set in the open's own block.
        let mut want: Vec<usize> = vec![path, flags];
        if openat {
            want.push(7);
        }
        let mut found: HashMap<usize, i64> = HashMap::new();
        let mut path_addr = None;
        let mut j = k;
        let mut ok = true;
        while ok && !want.is_empty() {
            if j == 0 || leader[j] {
                ok = false;
                break;
            }
            j -= 1;
            let i = &insns[j];
            if !matches!(i.flow_control(), FlowControl::Next | FlowControl::ConditionalBranch) {
                ok = false;
                break;
            }
            let written: Vec<usize> = info
                .info(i)
                .used_registers()
                .iter()
                .filter(|u| !matches!(u.access(), OpAccess::Read | OpAccess::CondRead | OpAccess::NoMemAccess | OpAccess::None))
                .filter_map(|u| gpr(u.register()).map(|(n, _)| n))
                .collect();
            for n in written {
                let Some(pos) = want.iter().position(|w| *w == n) else { continue };
                want.remove(pos);
                let dst_wide = i.op0_kind() == OpKind::Register && gpr(i.op0_register()).is_some_and(|(_, size)| size >= 4);
                match i.mnemonic() {
                    Mnemonic::Lea if n == path && i.is_ip_rel_memory_operand() => path_addr = Some(i.ip_rel_memory_address()),
                    Mnemonic::Mov if n != path && dst_wide && i.op_count() == 2 && is_imm(i.op1_kind()) => {
                        found.insert(n, i.immediate(1) as u32 as i32 as i64);
                    }
                    Mnemonic::Xor
                        if n != path && dst_wide && i.op1_kind() == OpKind::Register && i.op0_register() == i.op1_register() =>
                    {
                        found.insert(n, 0);
                    }
                    _ => ok = false,
                }
            }
        }
        let (Some(path_addr), Some(&flag_bits)) = (path_addr, found.get(&flags)) else { continue };
        if !ok || (openat && found.get(&7) != Some(&-100)) {
            continue;
        }
        // The path: a string the program cannot change.
        let read_only = elf
            .phdrs
            .iter()
            .any(|p| p.kind == elf::PT_LOAD && p.flags & elf::PF_W == 0 && path_addr >= p.vaddr && path_addr < p.vaddr + p.filesz);
        let Some(text) = elf.offset_of(path_addr, 1).filter(|_| read_only).map(|o| elf.cstr(o).to_string()) else {
            continue;
        };
        if !text.starts_with("/nix/store/") {
            continue;
        }
        let Some((read, closes)) = follow(&insns, &index, &leader, &calls, k, info) else { continue };
        out.push(Candidate { function: insns[0].ip(), open: call.at.clone(), path: text, flags: flag_bits, read, closes });
    }
}

fn is_imm(kind: OpKind) -> bool {
    matches!(kind, OpKind::Immediate32 | OpKind::Immediate32to64 | OpKind::Immediate8to32 | OpKind::Immediate8to64 | OpKind::Immediate64)
}

/// Follow the descriptor returned by the open at instruction `open` along
/// every path. Some: the one read call and the close calls it reaches, and
/// nothing else can observe it.
fn follow(
    insns: &[Instruction],
    index: &HashMap<u64, usize>,
    _leader: &[bool],
    calls: &BTreeMap<usize, Call>,
    open: usize,
    info: &mut InstructionInfoFactory,
) -> Option<(CallAt, Vec<CallAt>)> {
    let mut at: Vec<Option<State>> = vec![None; insns.len()];
    let mut work: Vec<usize> = Vec::new();
    let mut reads: BTreeMap<usize, ()> = BTreeMap::new();
    let mut closes: BTreeMap<usize, ()> = BTreeMap::new();

    // Merge a state into an instruction's entry state.
    fn flow(at: &mut [Option<State>], work: &mut Vec<usize>, k: usize, s: State) -> Option<()> {
        if !s.live() {
            return Some(()); // nothing left to follow on this path
        }
        let merged = match at[k] {
            None => s,
            Some(old) => {
                let flags = match (old.flags, s.flags) {
                    (a, b) if a == b => a,
                    (F_NONE, b) => b,
                    (a, F_NONE) => a,
                    _ => return None,
                };
                State { regs: old.regs | s.regs, flags, read: old.read || s.read }
            }
        };
        if at[k] != Some(merged) {
            at[k] = Some(merged);
            work.push(k);
        }
        Some(())
    }

    if open + 1 >= insns.len() {
        return None;
    }
    flow(&mut at, &mut work, open + 1, State { regs: RAX, flags: F_NONE, read: false })?;
    while let Some(k) = work.pop() {
        let s = at[k]?;
        let i = &insns[k];
        let next = k + 1;
        let target = |i: &Instruction| (i.op0_kind() == OpKind::NearBranch64).then(|| index.get(&i.near_branch_target()).copied());
        let mut out = s;
        match i.flow_control() {
            FlowControl::Call | FlowControl::IndirectCall => {
                if k == open {
                    return None; // an earlier descriptor is still held
                }
                let lib = calls.get(&k).map(|c| c.lib).unwrap_or(Lib::Other);
                match lib {
                    Lib::Read | Lib::Close if s.regs & RDI != 0 => {
                        if s.regs & (ARGS & !RDI) != 0 {
                            return None;
                        }
                        if lib == Lib::Read {
                            if s.read {
                                return None; // a second read would not start at the beginning
                            }
                            reads.insert(k, ());
                            out.read = true;
                        } else {
                            closes.insert(k, ());
                        }
                    }
                    _ if s.regs & ARGS != 0 => return None,
                    _ => {}
                }
                out.regs &= CALLEE_SAVED;
                out.flags = F_NONE;
                if next >= insns.len() {
                    return None;
                }
                flow(&mut at, &mut work, next, out)?;
            }
            FlowControl::Return => {
                if s.regs & (RAX | RDX | CALLEE_SAVED) != 0 {
                    return None;
                }
            }
            FlowControl::UnconditionalBranch => match target(i) {
                Some(Some(t)) => flow(&mut at, &mut work, t, s)?,
                _ => return None, // leaves the function, or goes somewhere unknown
            },
            FlowControl::ConditionalBranch => {
                if s.flags != F_NONE {
                    let safe = match (s.flags, i.condition_code()) {
                        (F_TEST | F_CMP_0, ConditionCode::s | ConditionCode::ns | ConditionCode::l | ConditionCode::ge) => true,
                        (F_CMP_M1, ConditionCode::e | ConditionCode::ne) => true,
                        _ => false,
                    };
                    if !safe {
                        return None;
                    }
                }
                match target(i) {
                    Some(Some(t)) => flow(&mut at, &mut work, t, s)?,
                    _ => return None,
                }
                if next >= insns.len() {
                    return None;
                }
                flow(&mut at, &mut work, next, s)?;
            }
            FlowControl::Next => {
                let two_regs = i.op_count() == 2 && i.op0_kind() == OpKind::Register && i.op1_kind() == OpKind::Register;
                let wide = |r: Register| gpr(r).is_some_and(|(_, size)| size >= 4);
                let m = i.mnemonic();
                if matches!(m, Mnemonic::Mov | Mnemonic::Movsxd) && two_regs && wide(i.op0_register()) && wide(i.op1_register()) {
                    // A copy.
                    let (dst, src) = (bit(i.op0_register())?, bit(i.op1_register())?);
                    out.regs = if s.regs & src != 0 { s.regs | dst } else { s.regs & !dst };
                } else if m == Mnemonic::Test
                    && two_regs
                    && i.op0_register() == i.op1_register()
                    && wide(i.op0_register())
                    && s.regs & bit(i.op0_register())? != 0
                {
                    out.flags = F_TEST;
                } else if m == Mnemonic::Cmp
                    && i.op_count() == 2
                    && i.op0_kind() == OpKind::Register
                    && wide(i.op0_register())
                    && s.regs & bit(i.op0_register())? != 0
                    && is_imm(i.op1_kind())
                    && matches!(i.immediate(1) as u32 as i32, 0 | -1)
                {
                    out.flags = if i.immediate(1) as u32 as i32 == 0 { F_CMP_0 } else { F_CMP_M1 };
                } else {
                    if s.flags != F_NONE && i.rflags_read() != 0 {
                        return None;
                    }
                    if i.rflags_modified() != 0 {
                        out.flags = F_NONE;
                    }
                    for u in info.info(i).used_registers() {
                        let Some((n, size)) = gpr(u.register()) else { continue };
                        let b = 1u16 << n;
                        match u.access() {
                            OpAccess::Write if size >= 4 => out.regs &= !b,
                            OpAccess::Write | OpAccess::CondWrite | OpAccess::NoMemAccess | OpAccess::None => {}
                            _ if s.regs & b != 0 => return None, // something reads the descriptor
                            _ => {}
                        }
                    }
                }
                if next >= insns.len() {
                    return None;
                }
                flow(&mut at, &mut work, next, out)?;
            }
            // A computed jump, a system call, an interrupt, a fault: not followed.
            _ => return None,
        }
    }
    if reads.len() != 1 {
        return None;
    }
    let read = calls[reads.keys().next()?].at.clone();
    Some((read, closes.keys().map(|k| calls[k].at.clone()).collect()))
}
