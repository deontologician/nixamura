//! Small helpers over the LLVM C interface.

use crate::die;
use llvm_sys::core::*;
use llvm_sys::prelude::*;
use std::ffi::{CStr, CString};

pub unsafe fn read_module(path: &str) -> LLVMModuleRef {
    let ctx = LLVMContextCreate();
    let cpath = CString::new(path).unwrap();
    let mut buf = std::ptr::null_mut();
    let mut msg = std::ptr::null_mut();
    if LLVMCreateMemoryBufferWithContentsOfFile(cpath.as_ptr(), &mut buf, &mut msg) != 0 {
        die(&format!("{path}: {}", CStr::from_ptr(msg).to_string_lossy()));
    }
    let mut m = std::ptr::null_mut();
    if llvm_sys::ir_reader::LLVMParseIRInContext(ctx, buf, &mut m, &mut msg) != 0 {
        die(&format!("{path}: {}", CStr::from_ptr(msg).to_string_lossy()));
    }
    llvm_sys::debuginfo::LLVMStripModuleDebugInfo(m);
    m
}

/// Parse IR text into the module's context and link it in.
pub unsafe fn link_text(m: LLVMModuleRef, text: &str) {
    let ctx = LLVMGetModuleContext(m);
    let buf = LLVMCreateMemoryBufferWithMemoryRangeCopy(
        text.as_ptr() as *const _,
        text.len(),
        c"mix".as_ptr(),
    );
    let mut part = std::ptr::null_mut();
    let mut msg = std::ptr::null_mut();
    if llvm_sys::ir_reader::LLVMParseIRInContext(ctx, buf, &mut part, &mut msg) != 0 {
        die(&format!(
            "generated IR does not parse: {}\n{text}",
            CStr::from_ptr(msg).to_string_lossy()
        ));
    }
    if llvm_sys::linker::LLVMLinkModules2(m, part) != 0 {
        die("generated IR does not link");
    }
}

pub unsafe fn verify(m: LLVMModuleRef) {
    let mut msg = std::ptr::null_mut();
    if llvm_sys::analysis::LLVMVerifyModule(
        m,
        llvm_sys::analysis::LLVMVerifierFailureAction::LLVMReturnStatusAction,
        &mut msg,
    ) != 0
    {
        let text = CStr::from_ptr(msg).to_string_lossy().into_owned();
        let head: String = text.lines().take(30).collect::<Vec<_>>().join("\n");
        die(&format!("the result does not verify:\n{head}"));
    }
}

pub unsafe fn run_passes(m: LLVMModuleRef, passes: &str) {
    let p = CString::new(passes).unwrap();
    let opts = llvm_sys::transforms::pass_builder::LLVMCreatePassBuilderOptions();
    let err =
        llvm_sys::transforms::pass_builder::LLVMRunPasses(m, p.as_ptr(), std::ptr::null_mut(), opts);
    if !err.is_null() {
        let msg = llvm_sys::error::LLVMGetErrorMessage(err);
        die(&format!("{passes}: {}", CStr::from_ptr(msg).to_string_lossy()));
    }
    llvm_sys::transforms::pass_builder::LLVMDisposePassBuilderOptions(opts);
}

pub unsafe fn name(v: LLVMValueRef) -> String {
    let mut len = 0;
    let p = LLVMGetValueName2(v, &mut len);
    if p.is_null() {
        return String::new();
    }
    String::from_utf8_lossy(std::slice::from_raw_parts(p as *const u8, len)).into_owned()
}

pub unsafe fn attr_kind(name: &str) -> u32 {
    LLVMGetEnumAttributeKindForName(name.as_ptr() as *const _, name.len())
}

pub unsafe fn has_fn_attr(f: LLVMValueRef, kind: u32) -> bool {
    !LLVMGetEnumAttributeAtIndex(f, llvm_sys::LLVMAttributeFunctionIndex, kind).is_null()
}

pub unsafe fn functions(m: LLVMModuleRef) -> Vec<LLVMValueRef> {
    let mut out = Vec::new();
    let mut f = LLVMGetFirstFunction(m);
    while !f.is_null() {
        out.push(f);
        f = LLVMGetNextFunction(f);
    }
    out
}

pub unsafe fn globals(m: LLVMModuleRef) -> Vec<LLVMValueRef> {
    let mut out = Vec::new();
    let mut g = LLVMGetFirstGlobal(m);
    while !g.is_null() {
        out.push(g);
        g = LLVMGetNextGlobal(g);
    }
    out
}

pub unsafe fn blocks(f: LLVMValueRef) -> Vec<LLVMBasicBlockRef> {
    let mut out = Vec::new();
    let mut b = LLVMGetFirstBasicBlock(f);
    while !b.is_null() {
        out.push(b);
        b = LLVMGetNextBasicBlock(b);
    }
    out
}

pub unsafe fn instructions(b: LLVMBasicBlockRef) -> Vec<LLVMValueRef> {
    let mut out = Vec::new();
    let mut i = LLVMGetFirstInstruction(b);
    while !i.is_null() {
        out.push(i);
        i = LLVMGetNextInstruction(i);
    }
    out
}

/// A string as an IR `c"..."` literal body.
pub fn c_literal(bytes: &[u8]) -> String {
    let mut s = String::new();
    for &b in bytes {
        if b.is_ascii_alphanumeric() || b == b' ' || b == b'/' || b == b'.' || b == b'-' || b == b'_' {
            s.push(b as char);
        } else {
            s.push_str(&format!("\\{b:02X}"));
        }
    }
    s
}

/// A value as LLVM prints it.
pub unsafe fn text(v: LLVMValueRef) -> String {
    let p = LLVMPrintValueToString(v);
    let s = std::ffi::CStr::from_ptr(p).to_string_lossy().into_owned();
    LLVMDisposeMessage(p);
    s
}
