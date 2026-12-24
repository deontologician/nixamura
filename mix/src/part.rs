//! mix-part IN.bc -o OUT.bc --entry NAME [--prefix P --names FILE] [--share RESET]
//!
//! Makes a specialized program a part of another one. The program's
//! entry function (_start_c) gets the name given, each global named in
//! FILE gets the prefix before its name (those are the names that
//! objects without bitcode share with the module, which get the same
//! prefix), and every other definition becomes private to the module.
//! Module-level assembly, which only defines the C library's start
//! symbols, is dropped. What the entry does not reach is removed.
//!
//! --share RESET prepares the part for being entered by a child that
//! shares its parent's memory (src/hold.c): every system call it makes
//! goes through mix.v.sys, and a function RESET is added that puts each
//! of its variables back as it is built. Where the part makes a call
//! that holds for a whole address space and cannot be put back, RESET is
//! left out, with the reason on standard error.

use llvm_sys::core::*;
use llvm_sys::prelude::*;
use std::collections::HashSet;
use std::ffi::CString;

#[path = "ir.rs"]
#[allow(dead_code)]
mod ir;

pub fn die(msg: &str) -> ! {
    eprintln!("mix-part: {msg}");
    std::process::exit(1)
}

unsafe fn rename(v: LLVMValueRef, to: &str) {
    LLVMSetValueName2(v, to.as_ptr() as *const _, to.len());
}

/// shmat, mlockall, munlockall, modify_ldt, io_setup, userfaultfd,
/// membarrier: what these set holds for every process in the address
/// space, and the parent cannot put it back.
const WHOLE: &[u64] = &[30, 151, 152, 154, 206, 323, 324];

unsafe fn for_shared_memory(m: LLVMModuleRef, reset: &str) {
    use llvm_sys::target::*;
    use llvm_sys::LLVMTypeKind;
    let ctx = LLVMGetModuleContext(m);
    let i64t = LLVMInt64TypeInContext(ctx);
    let ptrt = LLVMPointerTypeInContext(ctx, 0);
    let voidt = LLVMVoidTypeInContext(ctx);
    let td = LLVMGetModuleDataLayout(m);
    let b = LLVMCreateBuilderInContext(ctx);
    // The system calls.
    let mut params = [i64t; 7];
    let sys_ty = LLVMFunctionType(i64t, params.as_mut_ptr(), 7, 0);
    let sys = LLVMAddFunction(m, c"mix.v.sys".as_ptr(), sys_ty);
    let mut sites: Vec<LLVMValueRef> = Vec::new();
    let mut whole: Option<u64> = None;
    for f in ir::functions(m) {
        for bb in ir::blocks(f) {
            for i in ir::instructions(bb) {
                if LLVMIsACallInst(i).is_null() {
                    continue;
                }
                let callee = LLVMGetCalledValue(i);
                if LLVMIsAInlineAsm(callee).is_null() {
                    continue;
                }
                let mut len = 0usize;
                let text = LLVMGetInlineAsmAsmString(callee, &mut len);
                if std::slice::from_raw_parts(text as *const u8, len) != b"syscall" {
                    continue;
                }
                let n = LLVMGetNumArgOperands(i);
                if n == 0 || n > 7 || LLVMTypeOf(i) != i64t {
                    die("a system call of a shape that is not known");
                }
                let number = LLVMGetOperand(i, 0);
                if !LLVMIsAConstantInt(number).is_null() && WHOLE.contains(&LLVMConstIntGetZExtValue(number)) {
                    whole = Some(LLVMConstIntGetZExtValue(number));
                }
                sites.push(i);
            }
        }
    }
    let routed = sites.len();
    for i in sites {
        LLVMPositionBuilderBefore(b, i);
        let n = LLVMGetNumArgOperands(i);
        let mut a = [LLVMConstInt(i64t, 0, 0); 7];
        for k in 0..n {
            let v = LLVMGetOperand(i, k);
            a[k as usize] = if LLVMGetTypeKind(LLVMTypeOf(v)) == LLVMTypeKind::LLVMPointerTypeKind {
                LLVMBuildPtrToInt(b, v, i64t, c"".as_ptr())
            } else {
                LLVMBuildIntCast2(b, v, i64t, 1, c"".as_ptr())
            };
        }
        let c = LLVMBuildCall2(b, sys_ty, sys, a.as_mut_ptr(), 7, c"".as_ptr());
        LLVMReplaceAllUsesWith(i, c);
        LLVMInstructionEraseFromParent(i);
    }
    if let Some(n) = whole {
        eprintln!("mix-part: not for shared memory: it makes system call {n}, which holds for a whole address space");
        LLVMDisposeBuilder(b);
        return;
    }
    // The variables, as built.
    let name = CString::new(reset).unwrap();
    let f = LLVMAddFunction(m, name.as_ptr(), LLVMFunctionType(voidt, std::ptr::null_mut(), 0, 0));
    let bb = LLVMAppendBasicBlockInContext(ctx, f, c"".as_ptr());
    LLVMPositionBuilderAtEnd(b, bb);
    let i8t = LLVMInt8TypeInContext(ctx);
    let (mut count, mut bytes) = (0u64, 0u64);
    for g in ir::globals(m) {
        if LLVMIsDeclaration(g) != 0 || LLVMIsGlobalConstant(g) != 0 || LLVMIsThreadLocal(g) != 0 || ir::name(g).starts_with("llvm.") {
            continue;
        }
        let ty = LLVMGlobalGetValueType(g);
        let size = LLVMABISizeOfType(td, ty);
        if size == 0 {
            continue;
        }
        let init = LLVMGetInitializer(g);
        let align = LLVMGetAlignment(g).max(1);
        let len = LLVMConstInt(i64t, size, 0);
        if LLVMIsNull(init) != 0 {
            LLVMBuildMemSet(b, g, LLVMConstInt(i8t, 0, 0), len, align);
        } else {
            let copy = LLVMAddGlobal(m, ty, c"mix.built".as_ptr());
            LLVMSetInitializer(copy, init);
            LLVMSetGlobalConstant(copy, 1);
            LLVMSetLinkage(copy, llvm_sys::LLVMLinkage::LLVMPrivateLinkage);
            LLVMSetAlignment(copy, align);
            LLVMBuildMemCpy(b, g, align, copy, align, len);
        }
        count += 1;
        bytes += size;
    }
    LLVMBuildRetVoid(b);
    LLVMDisposeBuilder(b);
    let _ = ptrt;
    eprintln!("mix-part: for shared memory: {routed} system calls through mix.v.sys, {count} variables ({bytes} bytes) put back by {reset}");
}

fn main() {
    let mut args = std::env::args().skip(1);
    let (mut input, mut output, mut entry, mut prefix, mut names) = (None, None, None, String::new(), None);
    let mut share: Option<String> = None;
    while let Some(a) = args.next() {
        let mut value = || args.next().unwrap_or_else(|| die("an option needs a value"));
        match a.as_str() {
            "-o" => output = Some(value()),
            "--entry" => entry = Some(value()),
            "--prefix" => prefix = value(),
            "--names" => names = Some(value()),
            "--share" => share = Some(value()),
            _ => input = Some(a),
        }
    }
    let (Some(input), Some(output), Some(entry)) = (input, output, entry) else {
        die("usage: mix-part IN.bc -o OUT.bc --entry NAME [--prefix P --names FILE]")
    };
    let shared: HashSet<String> = match names {
        Some(file) => std::fs::read_to_string(&file)
            .unwrap_or_else(|e| die(&format!("{file}: {e}")))
            .lines()
            .filter(|l| !l.is_empty())
            .map(|l| l.to_string())
            .collect(),
        None => HashSet::new(),
    };
    unsafe {
        let m = ir::read_module(&input);
        LLVMSetModuleInlineAsm2(m, c"".as_ptr(), 0);
        let start = LLVMGetNamedFunction(m, c"_start_c".as_ptr());
        if start.is_null() || LLVMCountBasicBlocks(start) == 0 {
            die("no function _start_c with a body");
        }
        let mut values: Vec<LLVMValueRef> = ir::functions(m);
        values.extend(ir::globals(m));
        let mut a = LLVMGetFirstGlobalAlias(m);
        while !a.is_null() {
            values.push(a);
            a = LLVMGetNextGlobalAlias(a);
        }
        let (mut renamed, mut private) = (0, 0);
        for v in values {
            let name = ir::name(v);
            if name.starts_with("llvm.") {
                continue;
            }
            if v == start {
                rename(v, &entry);
                LLVMSetLinkage(v, llvm_sys::LLVMLinkage::LLVMExternalLinkage);
                LLVMSetVisibility(v, llvm_sys::LLVMVisibility::LLVMDefaultVisibility);
                continue;
            }
            if shared.contains(&name) {
                rename(v, &format!("{prefix}{name}"));
                renamed += 1;
                continue;
            }
            if LLVMIsDeclaration(v) == 0 {
                LLVMSetVisibility(v, llvm_sys::LLVMVisibility::LLVMDefaultVisibility);
                if LLVMIsAGlobalAlias(v).is_null() {
                    llvm_sys::comdat::LLVMSetComdat(v, std::ptr::null_mut());
                }
                LLVMSetLinkage(v, llvm_sys::LLVMLinkage::LLVMInternalLinkage);
                private += 1;
            }
        }
        ir::run_passes(m, "globaldce");
        if let Some(reset) = &share {
            for_shared_memory(m, reset);
        }
        ir::verify(m);
        let out = CString::new(output.clone()).unwrap();
        if llvm_sys::bit_writer::LLVMWriteBitcodeToFile(m, out.as_ptr()) != 0 {
            die(&format!("cannot write {output}"));
        }
        eprintln!("mix-part: entry {entry}, {renamed} shared names prefixed, {private} definitions made private");
    }
}
