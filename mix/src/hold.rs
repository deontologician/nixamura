//! --hold-sigchld: link the helper of src/hold.c into the module and send
//! every rt_sigprocmask the module makes through it.

use crate::ir;
use llvm_sys::core::*;
use llvm_sys::prelude::*;
use llvm_sys::LLVMTypeKind;

/// src/hold.c compiled by the pinned clang:
/// clang --target=x86_64-unknown-linux-musl -O2 -ffreestanding
///   -fno-stack-protector -fno-pic -S -emit-llvm src/hold.c -o src/hold.ll
const HELPER: &str = include_str!("hold.ll");

pub unsafe fn link(m: LLVMModuleRef) {
    // The calls to rewrite, found before the helper (which makes the call
    // itself) is in the module.
    let mut sites: Vec<LLVMValueRef> = Vec::new();
    for f in ir::functions(m) {
        for b in ir::blocks(f) {
            for i in ir::instructions(b) {
                if LLVMIsACallInst(i).is_null() || LLVMGetNumArgOperands(i) != 5 {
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
                let n = LLVMGetOperand(i, 0);
                if LLVMIsAConstantInt(n).is_null() || LLVMConstIntGetZExtValue(n) != 14 {
                    continue;
                }
                if LLVMGetTypeKind(LLVMTypeOf(i)) != LLVMTypeKind::LLVMIntegerTypeKind || LLVMGetIntTypeWidth(LLVMTypeOf(i)) != 64 {
                    continue;
                }
                sites.push(i);
            }
        }
    }
    ir::link_text(m, HELPER);
    let ctx = LLVMGetModuleContext(m);
    let i64t = LLVMInt64TypeInContext(ctx);
    let ptrt = LLVMPointerTypeInContext(ctx, 0);
    let through = LLVMGetNamedFunction(m, c"mix.hold.sigprocmask".as_ptr());
    let mut params = [i64t, ptrt, ptrt, i64t];
    let fty = LLVMFunctionType(i64t, params.as_mut_ptr(), 4, 0);
    let b = LLVMCreateBuilderInContext(ctx);
    for i in sites {
        LLVMPositionBuilderBefore(b, i);
        let word = |v: LLVMValueRef| {
            if LLVMGetTypeKind(LLVMTypeOf(v)) == LLVMTypeKind::LLVMPointerTypeKind {
                LLVMBuildPtrToInt(b, v, i64t, c"".as_ptr())
            } else {
                LLVMBuildIntCast2(b, v, i64t, 1, c"".as_ptr())
            }
        };
        let place = |v: LLVMValueRef| {
            if LLVMGetTypeKind(LLVMTypeOf(v)) == LLVMTypeKind::LLVMPointerTypeKind {
                v
            } else {
                LLVMBuildIntToPtr(b, v, ptrt, c"".as_ptr())
            }
        };
        let mut a = [word(LLVMGetOperand(i, 1)), place(LLVMGetOperand(i, 2)), place(LLVMGetOperand(i, 3)), word(LLVMGetOperand(i, 4))];
        let c = LLVMBuildCall2(b, fty, through, a.as_mut_ptr(), 4, c"".as_ptr());
        LLVMReplaceAllUsesWith(i, c);
        LLVMInstructionEraseFromParent(i);
    }
    LLVMDisposeBuilder(b);
    // Kept out of line, so that what reads the result finds the call
    // numbers as constants in three places and not in every caller.
    for name in [c"mix.hold.begin", c"mix.hold.end", c"mix.hold.sigprocmask"] {
        let f = LLVMGetNamedFunction(m, name.as_ptr());
        if !f.is_null() {
            LLVMSetLinkage(f, llvm_sys::LLVMLinkage::LLVMInternalLinkage);
        }
    }
}
