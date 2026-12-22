//! mix-slots IN.bc -o OUT.bc [--entry NAME]
//!
//! Moves the fixed-size stack slots of the program's entry function into
//! static storage. The specialized entry function is entered once and
//! never again, so a slot of its entry block lives as long as the
//! program does and may as well be a zero-filled static. A specialized
//! shell script can have several hundred thousand of them, which is more
//! stack than a process gets and more than the code generator can hold.

use llvm_sys::core::*;
use std::ffi::CString;

#[path = "ir.rs"]
#[allow(dead_code)]
mod ir;

pub fn die(msg: &str) -> ! {
    eprintln!("mix-slots: {msg}");
    std::process::exit(1)
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let (mut input, mut output, mut entry) = (None, None, "_start_c".to_string());
    let mut k = 0;
    while k < args.len() {
        match args[k].as_str() {
            "-o" => {
                k += 1;
                output = args.get(k).cloned();
            }
            "--entry" => {
                k += 1;
                entry = args.get(k).cloned().unwrap_or_else(|| die("--entry needs a name"));
            }
            a => input = Some(a.to_string()),
        }
        k += 1;
    }
    let (Some(input), Some(output)) = (input, output) else { die("usage: mix-slots IN.bc -o OUT.bc [--entry NAME]") };
    unsafe {
        let m = ir::read_module(&input);
        let name = CString::new(entry.clone()).unwrap();
        let f = LLVMGetNamedFunction(m, name.as_ptr());
        if f.is_null() || LLVMCountBasicBlocks(f) == 0 {
            die(&format!("no function {entry} with a body"));
        }
        // Entered once: nothing in the module calls it or takes its address.
        if !LLVMGetFirstUse(f).is_null() {
            die(&format!("{entry} is used inside the module, so it may be entered more than once"));
        }
        let td = llvm_sys::target::LLVMGetModuleDataLayout(m);
        let mut slots = Vec::new();
        let mut i = LLVMGetFirstInstruction(LLVMGetEntryBasicBlock(f));
        while !i.is_null() {
            if !LLVMIsAAllocaInst(i).is_null() && !LLVMIsAConstantInt(LLVMGetOperand(i, 0)).is_null() {
                slots.push(i);
            }
            i = LLVMGetNextInstruction(i);
        }
        let mut moved = 0usize;
        let mut bytes = 0u64;
        for a in slots {
            // Lifetime markers are for stack slots only.
            let mut uses = Vec::new();
            let mut u = LLVMGetFirstUse(a);
            while !u.is_null() {
                uses.push(LLVMGetUser(u));
                u = LLVMGetNextUse(u);
            }
            for user in uses {
                if LLVMIsACallInst(user).is_null() {
                    continue;
                }
                let callee = LLVMGetCalledValue(user);
                if !LLVMIsAFunction(callee).is_null() && ir::name(callee).starts_with("llvm.lifetime.") {
                    LLVMInstructionEraseFromParent(user);
                }
            }
            let one = LLVMGetAllocatedType(a);
            let count = LLVMConstIntGetZExtValue(LLVMGetOperand(a, 0));
            let ty = if count == 1 { one } else { LLVMArrayType2(one, count) };
            let g = LLVMAddGlobal(m, ty, c"mix.static".as_ptr());
            LLVMSetInitializer(g, LLVMConstNull(ty));
            LLVMSetLinkage(g, llvm_sys::LLVMLinkage::LLVMInternalLinkage);
            LLVMSetAlignment(g, LLVMGetAlignment(a));
            bytes += llvm_sys::target::LLVMStoreSizeOfType(td, ty);
            LLVMReplaceAllUsesWith(a, g);
            LLVMInstructionEraseFromParent(a);
            moved += 1;
        }
        ir::verify(m);
        let out = CString::new(output.clone()).unwrap();
        if llvm_sys::bit_writer::LLVMWriteBitcodeToFile(m, out.as_ptr()) != 0 {
            die(&format!("cannot write {output}"));
        }
        eprintln!("mix-slots: {moved} slots of {entry} moved to static storage, {bytes} bytes");
    }
}
