//! mix-part IN.bc -o OUT.bc --entry NAME [--prefix P --names FILE]
//!
//! Makes a specialized program a part of another one. The program's
//! entry function (_start_c) gets the name given, each global named in
//! FILE gets the prefix before its name (those are the names that
//! objects without bitcode share with the module, which get the same
//! prefix), and every other definition becomes private to the module.
//! Module-level assembly, which only defines the C library's start
//! symbols, is dropped. What the entry does not reach is removed.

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

fn main() {
    let mut args = std::env::args().skip(1);
    let (mut input, mut output, mut entry, mut prefix, mut names) = (None, None, None, String::new(), None);
    while let Some(a) = args.next() {
        let mut value = || args.next().unwrap_or_else(|| die("an option needs a value"));
        match a.as_str() {
            "-o" => output = Some(value()),
            "--entry" => entry = Some(value()),
            "--prefix" => prefix = value(),
            "--names" => names = Some(value()),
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
        ir::verify(m);
        let out = CString::new(output.clone()).unwrap();
        if llvm_sys::bit_writer::LLVMWriteBitcodeToFile(m, out.as_ptr()) != 0 {
            die(&format!("cannot write {output}"));
        }
        eprintln!("mix-part: entry {entry}, {renamed} shared names prefixed, {private} definitions made private");
    }
}
