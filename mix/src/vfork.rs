//! --vfork: make the forks that evaluation marked (eval.rs, `vfork_mark`)
//! with vfork, and prepare the child's side for running in its parent's
//! memory (src/hold.c says what happens at run time).
//!
//! A fork is taken where its child came to start a program holding no
//! pipe of this program, its parent did nothing the child could notice
//! before it waited for it, and neither did otherwise on any way.
//!
//! The child's side is the blocks reached from the fork's "is the child"
//! branch. Going through them, as far as a child in shared memory may
//! go:
//!
//!   - before a store, a call notes what is there (mix.v.log); so too
//!     before a system call that has the kernel write somewhere;
//!   - free() is not called on that side (mix.v.free), and malloc() and
//!     calloc() give it pages of its own (mix.v.malloc, mix.v.calloc);
//!   - system calls that touch only what is the child's own, and can be
//!     made a second time, stay: its signal actions and mask, its
//!     descriptors' numbers and close-on-exec flags, its ids, ending, and starting a
//!     program: mix.v.unmask goes before that, and if it comes back the
//!     way ends there too;
//!   - before anything else (any other system call, any other call, a
//!     return) comes mix.v.escape, and the way ends there.
//!
//! Every call put in does nothing in a process that has its own memory,
//! so the same blocks serve a child made by fork.

use crate::ir;
use llvm_sys::core::*;
use llvm_sys::prelude::*;
use llvm_sys::target::*;
use llvm_sys::{LLVMIntPredicate, LLVMOpcode, LLVMTypeKind};
use std::collections::HashSet;

/// System calls a child in shared memory may make before it starts its
/// program: close, rt_sigaction, rt_sigprocmask, dup, dup2, getpid,
/// execve, exit, getppid, gettid, set_tid_address, exit_group, dup3.
const OWN: &[u64] = &[3, 13, 14, 32, 33, 39, 59, 60, 110, 186, 218, 231, 292];
/// fcntl requests of the same kind: F_DUPFD, F_GETFD, F_SETFD, F_GETFL,
/// F_DUPFD_CLOEXEC.
const OWN_FCNTL: &[u64] = &[0, 1, 2, 3, 1030];

enum What {
    Fine,
    Note(LLVMValueRef, LLVMValueRef),
    Free(LLVMValueRef),
    Alloc(LLVMValueRef, bool),
    Exec,
    Escape,
}

unsafe fn has_md(i: LLVMValueRef, ctx: LLVMContextRef, kind: &str) -> bool {
    let id = LLVMGetMDKindIDInContext(ctx, kind.as_ptr() as *const _, kind.len() as u32);
    !LLVMGetMetadata(i, id).is_null()
}

unsafe fn const_u64(v: LLVMValueRef) -> Option<u64> {
    if LLVMIsAConstantInt(v).is_null() {
        None
    } else {
        Some(LLVMConstIntGetZExtValue(v))
    }
}

unsafe fn asm_text(callee: LLVMValueRef) -> Option<Vec<u8>> {
    if LLVMIsAInlineAsm(callee).is_null() {
        return None;
    }
    let mut len = 0usize;
    let text = LLVMGetInlineAsmAsmString(callee, &mut len);
    Some(std::slice::from_raw_parts(text as *const u8, len).to_vec())
}

struct Pass {
    ctx: LLVMContextRef,
    td: LLVMTargetDataRef,
    i64t: LLVMTypeRef,
    ptrt: LLVMTypeRef,
    voidt: LLVMTypeRef,
    log: LLVMValueRef,
    free: LLVMValueRef,
    escape: LLVMValueRef,
    malloc: LLVMValueRef,
    calloc: LLVMValueRef,
    unmask: LLVMValueRef,
    b: LLVMBuilderRef,
}

impl Pass {
    unsafe fn size(&self, ty: LLVMTypeRef) -> LLVMValueRef {
        LLVMConstInt(self.i64t, LLVMStoreSizeOfType(self.td, ty), 0)
    }

    unsafe fn what(&self, i: LLVMValueRef) -> What {
        match LLVMGetInstructionOpcode(i) {
            LLVMOpcode::LLVMStore => What::Note(LLVMGetOperand(i, 1), self.size(LLVMTypeOf(LLVMGetOperand(i, 0)))),
            LLVMOpcode::LLVMAtomicRMW => What::Note(LLVMGetOperand(i, 0), self.size(LLVMTypeOf(LLVMGetOperand(i, 1)))),
            LLVMOpcode::LLVMAtomicCmpXchg => What::Note(LLVMGetOperand(i, 0), self.size(LLVMTypeOf(LLVMGetOperand(i, 1)))),
            LLVMOpcode::LLVMCall => self.call(i),
            LLVMOpcode::LLVMRet
            | LLVMOpcode::LLVMInvoke
            | LLVMOpcode::LLVMIndirectBr
            | LLVMOpcode::LLVMCallBr
            | LLVMOpcode::LLVMResume
            | LLVMOpcode::LLVMCleanupRet
            | LLVMOpcode::LLVMCatchRet
            | LLVMOpcode::LLVMCatchSwitch
            | LLVMOpcode::LLVMVAArg => What::Escape,
            _ => What::Fine,
        }
    }

    unsafe fn call(&self, i: LLVMValueRef) -> What {
        let callee = LLVMGetCalledValue(i);
        let n = LLVMGetNumArgOperands(i);
        if let Some(text) = asm_text(callee) {
            if text == b"mov %fs:0,$0" {
                return What::Fine;
            }
            if text != b"syscall" || n == 0 {
                return What::Escape;
            }
            return match const_u64(LLVMGetOperand(i, 0)) {
                Some(59) => What::Exec,
                // rt_sigaction: the kernel writes the action there was
                // where its third argument points.
                Some(13) if n >= 4 => What::Note(LLVMGetOperand(i, 3), LLVMConstInt(self.i64t, 32, 0)),
                Some(13) => What::Escape,
                Some(k) if OWN.contains(&k) => What::Fine,
                Some(72) if n >= 3 && matches!(const_u64(LLVMGetOperand(i, 2)), Some(c) if OWN_FCNTL.contains(&c)) => What::Fine,
                _ => What::Escape,
            };
        }
        if LLVMIsAFunction(callee).is_null() {
            return What::Escape;
        }
        let name = ir::name(callee);
        let pointer = |k: u32| LLVMGetTypeKind(LLVMTypeOf(LLVMGetOperand(i, k))) == LLVMTypeKind::LLVMPointerTypeKind;
        let length = |k: u32| {
            let v = LLVMGetOperand(i, k);
            if LLVMGetTypeKind(LLVMTypeOf(v)) != LLVMTypeKind::LLVMIntegerTypeKind {
                return None;
            }
            Some(v)
        };
        let copies = ["llvm.memcpy.", "llvm.memmove.", "llvm.memset."].iter().any(|p| name.starts_with(p))
            || ["memcpy", "memmove", "memset"].contains(&name.as_str());
        if copies && n >= 3 && pointer(0) {
            return match length(2) {
                Some(len) => What::Note(LLVMGetOperand(i, 0), len),
                None => What::Escape,
            };
        }
        if name.starts_with("llvm.") {
            let quiet = ["llvm.lifetime.", "llvm.dbg.", "llvm.assume", "llvm.expect", "llvm.donothing", "llvm.prefetch"];
            if quiet.iter().any(|p| name.starts_with(p)) || (0..n).all(|k| !pointer(k)) {
                return What::Fine;
            }
            return What::Escape;
        }
        if name == "free" && n == 1 && pointer(0) && LLVMGetTypeKind(LLVMTypeOf(i)) == LLVMTypeKind::LLVMVoidTypeKind {
            return What::Free(callee);
        }
        let int = |k: u32| LLVMTypeOf(LLVMGetOperand(i, k)) == self.i64t;
        let gives_pointer = LLVMGetTypeKind(LLVMTypeOf(i)) == LLVMTypeKind::LLVMPointerTypeKind;
        if ["malloc", "default_malloc"].contains(&name.as_str()) && n == 1 && int(0) && gives_pointer {
            return What::Alloc(callee, false);
        }
        if ["calloc", "default_calloc"].contains(&name.as_str()) && n == 2 && int(0) && int(1) && gives_pointer {
            return What::Alloc(callee, true);
        }
        // The hold's own helpers note what they change; a program is
        // started through mix.exec.<name> (which returns where it does
        // not enter one) and then execve.
        if name.starts_with("mix.hold.") || name.starts_with("mix.exec.") || name.starts_with("mix.v.") {
            return What::Fine;
        }
        What::Escape
    }

    /// Prepare the blocks from `children` on. Returns how many stores are
    /// noted and how many ways end in an escape.
    unsafe fn side(&self, children: Vec<LLVMBasicBlockRef>) -> (usize, usize) {
        let mut seen: HashSet<LLVMBasicBlockRef> = HashSet::new();
        let mut work = children;
        let (mut notes, mut escapes) = (0, 0);
        let log_ty = {
            let mut p = [self.ptrt, self.i64t];
            LLVMFunctionType(self.voidt, p.as_mut_ptr(), 2, 0)
        };
        let free_ty = {
            let mut p = [self.ptrt, self.ptrt];
            LLVMFunctionType(self.voidt, p.as_mut_ptr(), 2, 0)
        };
        let escape_ty = LLVMFunctionType(self.voidt, std::ptr::null_mut(), 0, 0);
        'blocks: while let Some(bb) = work.pop() {
            if !seen.insert(bb) {
                continue;
            }
            for i in ir::instructions(bb) {
                match self.what(i) {
                    What::Fine => {}
                    What::Note(at, len) => {
                        LLVMPositionBuilderBefore(self.b, i);
                        let at = if LLVMGetTypeKind(LLVMTypeOf(at)) == LLVMTypeKind::LLVMPointerTypeKind {
                            at
                        } else {
                            LLVMBuildIntToPtr(self.b, at, self.ptrt, c"".as_ptr())
                        };
                        let len = LLVMBuildIntCast2(self.b, len, self.i64t, 0, c"".as_ptr());
                        let mut a = [at, len];
                        LLVMBuildCall2(self.b, log_ty, self.log, a.as_mut_ptr(), 2, c"".as_ptr());
                        notes += 1;
                    }
                    What::Free(f) => {
                        LLVMPositionBuilderBefore(self.b, i);
                        let mut a = [f, LLVMGetOperand(i, 0)];
                        LLVMBuildCall2(self.b, free_ty, self.free, a.as_mut_ptr(), 2, c"".as_ptr());
                        LLVMInstructionEraseFromParent(i);
                    }
                    What::Alloc(f, two) => {
                        LLVMPositionBuilderBefore(self.b, i);
                        let mut a = vec![f, LLVMGetOperand(i, 0)];
                        if two {
                            a.push(LLVMGetOperand(i, 1));
                        }
                        let mut p = vec![self.ptrt; 1];
                        p.extend(std::iter::repeat(self.i64t).take(a.len() - 1));
                        let ty = LLVMFunctionType(self.ptrt, p.as_mut_ptr(), p.len() as u32, 0);
                        let to = if two { self.calloc } else { self.malloc };
                        let c = LLVMBuildCall2(self.b, ty, to, a.as_mut_ptr(), a.len() as u32, c"".as_ptr());
                        LLVMReplaceAllUsesWith(i, c);
                        LLVMInstructionEraseFromParent(i);
                    }
                    What::Exec => {
                        // Signals as the program is to find them go
                        // before it; if it comes back, no program was
                        // started and the way ends.
                        LLVMPositionBuilderBefore(self.b, i);
                        LLVMBuildCall2(self.b, escape_ty, self.unmask, std::ptr::null_mut(), 0, c"".as_ptr());
                        LLVMPositionBuilderBefore(self.b, LLVMGetNextInstruction(i));
                        LLVMBuildCall2(self.b, escape_ty, self.escape, std::ptr::null_mut(), 0, c"".as_ptr());
                        escapes += 1;
                        continue 'blocks;
                    }
                    What::Escape => {
                        LLVMPositionBuilderBefore(self.b, i);
                        LLVMBuildCall2(self.b, escape_ty, self.escape, std::ptr::null_mut(), 0, c"".as_ptr());
                        escapes += 1;
                        continue 'blocks;
                    }
                }
            }
            let t = LLVMGetBasicBlockTerminator(bb);
            if !t.is_null() {
                for k in 0..LLVMGetNumSuccessors(t) {
                    work.push(LLVMGetSuccessor(t, k));
                }
            }
        }
        (notes, escapes)
    }
}

/// The blocks a fork's child goes on in: where a branch goes when the
/// call's result (or that result made narrower or wider) is zero.
unsafe fn child_blocks(fork: LLVMValueRef) -> Vec<LLVMBasicBlockRef> {
    let mut found = Vec::new();
    let mut values = vec![fork];
    let mut k = 0;
    while k < values.len() {
        let mut u = LLVMGetFirstUse(values[k]);
        k += 1;
        while !u.is_null() {
            let user = LLVMGetUser(u);
            u = LLVMGetNextUse(u);
            if LLVMIsAInstruction(user).is_null() {
                continue;
            }
            match LLVMGetInstructionOpcode(user) {
                LLVMOpcode::LLVMAnd if const_u64(LLVMGetOperand(user, 1)) == Some(0xffff_ffff) => {
                    if !values.contains(&user) {
                        values.push(user);
                    }
                }
                LLVMOpcode::LLVMTrunc | LLVMOpcode::LLVMZExt | LLVMOpcode::LLVMSExt => {
                    // (A result is a process id or a small negative
                    // number: zero stays zero in 32 bits.)
                    if !values.contains(&user) && LLVMGetIntTypeWidth(LLVMTypeOf(user)) >= 32 {
                        values.push(user);
                    }
                }
                LLVMOpcode::LLVMICmp => {
                    let when_zero = match LLVMGetICmpPredicate(user) {
                        LLVMIntPredicate::LLVMIntEQ => 0,
                        LLVMIntPredicate::LLVMIntNE => 1,
                        _ => continue,
                    };
                    if const_u64(LLVMGetOperand(user, 1)) != Some(0) {
                        continue;
                    }
                    let mut v = LLVMGetFirstUse(user);
                    while !v.is_null() {
                        let br = LLVMGetUser(v);
                        v = LLVMGetNextUse(v);
                        if LLVMIsABranchInst(br).is_null() || LLVMIsConditional(br) == 0 {
                            continue;
                        }
                        // (Operands of a conditional branch: the
                        // condition, the block when false, when true.)
                        let to = LLVMGetSuccessor(br, when_zero);
                        if !found.contains(&to) {
                            found.push(to);
                        }
                    }
                }
                _ => {}
            }
        }
    }
    found
}

/// Needs the helpers of src/hold.c in the module (hold::link).
pub unsafe fn link(m: LLVMModuleRef) {
    let ctx = LLVMGetModuleContext(m);
    let named = |n: &std::ffi::CStr| {
        let f = LLVMGetNamedFunction(m, n.as_ptr());
        if f.is_null() {
            crate::die("--vfork needs --hold-sigchld");
        }
        f
    };
    let pass = Pass {
        ctx,
        td: LLVMGetModuleDataLayout(m),
        i64t: LLVMInt64TypeInContext(ctx),
        ptrt: LLVMPointerTypeInContext(ctx, 0),
        voidt: LLVMVoidTypeInContext(ctx),
        log: named(c"mix.v.log"),
        free: named(c"mix.v.free"),
        escape: named(c"mix.v.escape"),
        malloc: named(c"mix.v.malloc"),
        calloc: named(c"mix.v.calloc"),
        unmask: named(c"mix.v.unmask"),
        b: LLVMCreateBuilderInContext(ctx),
    };
    let done = named(c"mix.v.done");
    let pre = named(c"mix.v.pre");
    let mut sites: Vec<LLVMValueRef> = Vec::new();
    for f in ir::functions(m) {
        for bb in ir::blocks(f) {
            for i in ir::instructions(bb) {
                if LLVMIsACallInst(i).is_null() {
                    continue;
                }
                if has_md(i, ctx, "mix.vfork.exec") && has_md(i, ctx, "mix.vfork.wait") && !has_md(i, ctx, "mix.vfork.bad") {
                    sites.push(i);
                }
            }
        }
    }
    // Where a function was left as written, values are kept in stack
    // slots between its blocks: the result's uses are found once they
    // are values again.
    if sites.iter().any(|&f| child_blocks(f).is_empty()) {
        ir::run_passes(m, "function(mem2reg)");
    }
    if std::env::var("MIX_VFORK_WHY").is_ok() {
        eprintln!("mix: vfork: {} forks marked as fit", sites.len());
    }
    let twice = LLVMCreateEnumAttribute(ctx, ir::attr_kind("returns_twice"), 0);
    let i8t = LLVMInt8TypeInContext(pass.ctx);
    let mut taken = 0;
    for (k, fork) in sites.iter().copied().enumerate() {
        let why = std::env::var("MIX_VFORK_WHY").is_ok();
        if LLVMTypeOf(fork) != pass.i64t {
            continue;
        }
        let children = child_blocks(fork);
        if children.is_empty() {
            if why {
                eprintln!("mix: vfork: site {k}: no branch on its result being zero: {}", ir::text(fork));
            }
            continue;
        }
        let (notes, escapes) = pass.side(children);
        // The call itself: which of the two, made, and what follows it
        // on each side.
        let name = std::ffi::CString::new(format!("mix.v.site.{k}")).unwrap();
        let site = LLVMAddGlobal(m, i8t, name.as_ptr());
        LLVMSetInitializer(site, LLVMConstInt(i8t, 0, 0));
        LLVMSetLinkage(site, llvm_sys::LLVMLinkage::LLVMInternalLinkage);
        LLVMPositionBuilderBefore(pass.b, fork);
        let pre_ty = {
            let mut p = [pass.ptrt];
            LLVMFunctionType(pass.i64t, p.as_mut_ptr(), 1, 0)
        };
        let mut a = [site];
        let which = LLVMBuildCall2(pass.b, pre_ty, pre, a.as_mut_ptr(), 1, c"".as_ptr());
        // Both numbers are loaded by the text itself: whoever reads the
        // module for the calls it makes finds them there, and neither is
        // turned into a call of a function, whose frame the child would
        // leave behind for the parent.
        let text = b"cmp $$58,%rax\njne 1f\nmov $$58,%eax\nsyscall\njmp 2f\n1:\nmov $$57,%eax\nsyscall\n2:";
        let constraints = b"={ax},{ax},~{rcx},~{r11},~{memory},~{dirflag},~{fpsr},~{flags}";
        let asm_ty = {
            let mut p = [pass.i64t];
            LLVMFunctionType(pass.i64t, p.as_mut_ptr(), 1, 0)
        };
        let asm = LLVMGetInlineAsm(
            asm_ty,
            text.as_ptr() as *const _,
            text.len(),
            constraints.as_ptr() as *const _,
            constraints.len(),
            1,
            0,
            llvm_sys::LLVMInlineAsmDialect::LLVMInlineAsmDialectATT,
            0,
        );
        let mut a = [which];
        let made = LLVMBuildCall2(pass.b, asm_ty, asm, a.as_mut_ptr(), 1, c"".as_ptr());
        LLVMAddCallSiteAttribute(made, llvm_sys::LLVMAttributeFunctionIndex, twice);
        let done_ty = {
            let mut p = [pass.ptrt, pass.i64t];
            LLVMFunctionType(pass.i64t, p.as_mut_ptr(), 2, 0)
        };
        let mut a = [site, made];
        let result = LLVMBuildCall2(pass.b, done_ty, done, a.as_mut_ptr(), 2, c"".as_ptr());
        LLVMReplaceAllUsesWith(fork, result);
        LLVMInstructionEraseFromParent(fork);
        taken += 1;
        if std::env::var("MIX_VFORK_WHY").is_ok() {
            eprintln!("mix: vfork: site {k}: {notes} stores noted, {escapes} ways end in an escape");
        }
    }
    LLVMDisposeBuilder(pass.b);
    eprintln!("mix: {taken} of the forks share the parent's memory");
}
