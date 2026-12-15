// SPDX-License-Identifier: GPL-2.0
//! Checks compiled into programs that are linked into the kernel image.
//!
//!   nixamura-enforce stores [loads] [calls] < module.ll > checked.ll
//!
//! A program in ring 0 can reach anything the kernel can. The hardware
//! would have stopped a ring-3 program at the kernel's memory; here the
//! program's own code checks instead, and stops the program with an invalid
//! instruction when a check fails.
//!
//! `stores`: before every instruction of the module that writes memory
//! through a pointer, a check that all of the write lies in the lower half
//! of the address space (the program's stack, heap and mappings) or in the
//! range of the image that holds the programs' own writable data. Checked:
//! `store`, `atomicrmw`, `cmpxchg`, the memory intrinsics (`llvm.memcpy`,
//! `llvm.memmove`, `llvm.memset`), masked vector stores (over the vector's
//! whole extent), and calls to the C library's `memcpy`, `memmove` and
//! `memset`, which are assembly there.
//!
//! `loads`: the same before every instruction that reads memory through a
//! pointer (`load`, the source of a copy, a masked vector load, and the
//! atomic updates), where a read may also be of the programs' code and
//! constants or of the image's thread-local segment. A read of a global the
//! module itself defines, named as such, is not checked.
//!
//! `calls`: before every call through a pointer, a check that the target is
//! in the range of the image that holds the programs' code.
//!
//! For `loads` and `calls` the module's functions and constants are put in
//! sections of their own (`.nxm_ptext`, `.nxm_prodata`), which the image's
//! linker script gathers into one range.
//!
//! An intrinsic that reads or writes memory and is not one of these stops
//! the build. What is not checked, and is counted on stderr: inline
//! assembly, and anything the module calls that is machine code. Returns
//! and jumps are not checked. So this catches a wild pointer in C or C++;
//! it does not hold against code that sets out to get around it.

use std::io::{self, BufRead, BufWriter, Write};
use std::process::ExitCode;

const CHECK: &str = "nxm_enforce_store";
const CHECK_LOAD: &str = "nxm_enforce_load";
const CHECK_CALL: &str = "nxm_enforce_call";
const TEXT_SECTION: &str = ".nxm_ptext";
const RODATA_SECTION: &str = ".nxm_prodata";

/// Which checks are asked for.
#[derive(Clone, Copy, Default)]
struct Modes {
    stores: bool,
    loads: bool,
    calls: bool,
}

/// What the module defines that a read may name directly.
#[derive(Default)]
struct Module {
    globals: std::collections::HashSet<String>,
}

/// Split at commas that are outside every bracket and string.
fn split_top(s: &str) -> Vec<&str> {
    let mut parts = Vec::new();
    let mut depth = 0i32;
    let mut quoted = false;
    let mut start = 0;
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let c = bytes[i];
        if quoted {
            if c == b'"' {
                quoted = false;
            }
        } else {
            match c {
                b'"' => quoted = true,
                b'(' | b'[' | b'{' | b'<' => depth += 1,
                b')' | b']' | b'}' | b'>' => depth -= 1,
                b',' if depth == 0 => {
                    parts.push(&s[start..i]);
                    start = i + 1;
                }
                _ => {}
            }
        }
        i += 1;
    }
    parts.push(&s[start..]);
    parts
}

/// The first token of `s`, where a bracketed group or a quoted name is one
/// token: a type, at the start of "<type> <value>".
fn first_token(s: &str) -> &str {
    let s = s.trim_start();
    let bytes = s.as_bytes();
    let mut depth = 0i32;
    let mut quoted = false;
    for (i, &c) in bytes.iter().enumerate() {
        if quoted {
            if c == b'"' {
                quoted = false;
            }
            continue;
        }
        match c {
            b'"' => quoted = true,
            b'(' | b'[' | b'{' | b'<' => depth += 1,
            b')' | b']' | b'}' | b'>' => depth -= 1,
            b' ' if depth == 0 => return &s[..i],
            _ => {}
        }
    }
    s
}

/// The operand of "ptr [attributes] <operand>": from the first name or
/// constant at the top level to the end.
fn pointer_operand(arg: &str) -> Option<&str> {
    let arg = arg.trim();
    let rest = arg.strip_prefix("ptr")?;
    if !rest.starts_with(' ') {
        return None;
    }
    let bytes = rest.as_bytes();
    let mut depth = 0i32;
    let mut at_start = true;
    for (i, &c) in bytes.iter().enumerate() {
        if depth == 0 && at_start {
            let tail = &rest[i..];
            let word = tail.split([' ', '(']).next().unwrap_or("");
            if c == b'%'
                || c == b'@'
                || matches!(
                    word,
                    "getelementptr" | "inttoptr" | "bitcast" | "addrspacecast" | "null" | "undef" | "poison"
                )
            {
                return Some(operand_only(tail));
            }
        }
        match c {
            b'(' => depth += 1,
            b')' => depth -= 1,
            _ => {}
        }
        at_start = c == b' ';
    }
    None
}

/// The operand of an integer argument, after any attributes: the first
/// top-level word that is a name, a number or a constant expression.
fn integer_operand(arg: &str) -> Option<&str> {
    let bytes = arg.as_bytes();
    let mut depth = 0i32;
    let mut at_start = true;
    for (i, &c) in bytes.iter().enumerate() {
        if depth == 0 && at_start {
            let tail = &arg[i..];
            let word = tail.split([' ', '(']).next().unwrap_or("");
            if c == b'%'
                || c == b'-'
                || c.is_ascii_digit()
                || matches!(word, "sub" | "add" | "mul" | "shl" | "ptrtoint")
            {
                return Some(tail.trim());
            }
        }
        match c {
            b'(' => depth += 1,
            b')' => depth -= 1,
            _ => {}
        }
        at_start = c == b' ';
    }
    None
}

/// One operand at the start of `s`, without what may follow it (the
/// ordering of an atomic store): a name, a word, or a constant expression
/// up to its closing bracket.
fn operand_only(s: &str) -> &str {
    let s = s.trim();
    let bytes = s.as_bytes();
    let mut depth = 0i32;
    let mut quoted = false;
    let mut opened = false;
    for (i, &c) in bytes.iter().enumerate() {
        if quoted {
            quoted = c != b'"';
            continue;
        }
        match c {
            b'"' => quoted = true,
            b'(' => {
                depth += 1;
                opened = true;
            }
            b')' => {
                depth -= 1;
                if depth == 0 {
                    return &s[..=i];
                }
            }
            b' ' if depth == 0 && !opened => {
                // "getelementptr inbounds (...)": the bracket is still to come.
                let word = &s[..i];
                if word.starts_with(['%', '@']) || matches!(word, "null" | "undef" | "poison") {
                    return word;
                }
            }
            _ => {}
        }
    }
    s
}

/// The size in bytes of a type, as a constant the assembler works out.
fn size_of(ty: &str) -> String {
    format!("i64 ptrtoint (ptr getelementptr ({ty}, ptr null, i32 1) to i64)")
}

/// ", !dbg !N" of an instruction, to give the check the same location.
fn debug_location(line: &str) -> &str {
    match line.find(", !dbg !") {
        Some(i) => {
            let tail = &line[i..];
            let end = tail[8..].find(|c: char| !c.is_ascii_digit()).map_or(tail.len(), |n| n + 8);
            &tail[..end]
        }
        None => "",
    }
}

/// The name a call instruction calls, and its arguments; None for a call
/// through a pointer or of inline assembly.
fn callee(line: &str) -> Option<(&str, &str)> {
    let at = {
        let bytes = line.as_bytes();
        let mut depth = 0i32;
        let mut found = None;
        for (i, &c) in bytes.iter().enumerate() {
            match c {
                b'(' => depth += 1,
                b')' => depth -= 1,
                b'@' if depth == 0 => {
                    found = Some(i);
                    break;
                }
                _ => {}
            }
        }
        found?
    };
    let tail = &line[at + 1..];
    let (name, after) = if let Some(quoted) = tail.strip_prefix('"') {
        let end = quoted.find('"')?;
        (&quoted[..end], &quoted[end + 1..])
    } else {
        let end = tail.find('(')?;
        (&tail[..end], &tail[end..])
    };
    let after = after.strip_prefix('(')?;
    let mut depth = 1i32;
    let mut quoted = false;
    for (i, c) in after.bytes().enumerate() {
        if quoted {
            quoted = c != b'"';
            continue;
        }
        match c {
            b'"' => quoted = true,
            b'(' => depth += 1,
            b')' => {
                depth -= 1;
                if depth == 0 {
                    return Some((name, &after[..i]));
                }
            }
            _ => {}
        }
    }
    None
}

/// The C library's routines that are assembly, under the name one bound
/// copy of the library has in the module (`nxu12_memcpy`).
fn libc_writer_name(name: &str) -> Option<&str> {
    let bare = match name.strip_prefix("nxu") {
        Some(rest) => {
            let digits = rest.bytes().take_while(u8::is_ascii_digit).count();
            match rest[digits..].strip_prefix('_') {
                Some(bare) if digits > 0 => bare,
                _ => name,
            }
        }
        None => name,
    };
    matches!(bare, "memcpy" | "memmove" | "memset").then_some(bare)
}

fn unhandled_writer(name: &str) -> bool {
    (name.starts_with("llvm.masked.") && name.contains("scatter"))
        || (name.starts_with("llvm.vp.") && (name.contains("store") || name.contains("scatter")))
        || name.starts_with("llvm.memset.pattern")
        || name.starts_with("llvm.experimental.memset")
        || name.starts_with("llvm.memcpy.element")
        || name.starts_with("llvm.memmove.element")
        || name.starts_with("llvm.memset.element")
        || (name.starts_with("llvm.x86.") && (name.contains("store") || name.contains("maskmov")))
}

fn unhandled_reader(name: &str) -> bool {
    (name.starts_with("llvm.masked.") && name.contains("gather"))
        || (name.starts_with("llvm.vp.") && (name.contains("load") || name.contains("gather")))
        || name.starts_with("llvm.memcpy.element")
        || name.starts_with("llvm.memmove.element")
        || (name.starts_with("llvm.x86.") && (name.contains("load") || name.contains("gather")))
}

#[derive(Default)]
struct Counts {
    stores: u64,
    atomics: u64,
    copies: u64,
    loads: u64,
    own: u64,
    calls: u64,
    assembly: u64,
}

/// The operand a call instruction calls through, when that is a value and
/// not a name: `%f` in "call i32 (ptr, ...) %f(ptr %a)".
fn indirect_target(body: &str) -> Option<&str> {
    let bytes = body.as_bytes();
    let mut depth = 0i32;
    let mut quoted = false;
    let mut i = 0;
    while i < bytes.len() {
        let c = bytes[i];
        if quoted {
            quoted = c != b'"';
            i += 1;
            continue;
        }
        match c {
            b'"' => quoted = true,
            b'(' | b'[' | b'{' | b'<' => depth += 1,
            b')' | b']' | b'}' | b'>' => depth -= 1,
            b'@' if depth == 0 => return None,
            // A constant in the place of the target: "null(...)", or a
            // constant expression, "inttoptr (i64 4096 to ptr)(...)".
            _ if depth == 0 && i > 0 && bytes[i - 1] == b' ' && c.is_ascii_lowercase() => {
                let tail = &body[i..];
                let word = tail.split([' ', '(']).next().unwrap_or("");
                if matches!(word, "null" | "undef" | "poison") && tail[word.len()..].starts_with('(') {
                    return Some(&tail[..word.len()]);
                }
                if matches!(word, "inttoptr" | "bitcast" | "getelementptr" | "addrspacecast") {
                    let expression = operand_only(tail);
                    if expression.ends_with(')') && tail[expression.len()..].starts_with('(') {
                        return Some(expression);
                    }
                }
            }
            b'%' if depth == 0 && i > 0 && bytes[i - 1] == b' ' => {
                // The token: a name, quoted or not, up to a space or a bracket.
                let mut j = i + 1;
                if bytes.get(j) == Some(&b'"') {
                    j += 1;
                    while j < bytes.len() && bytes[j] != b'"' {
                        j += 1;
                    }
                    j += 1;
                } else {
                    while j < bytes.len() && !b" (,".contains(&bytes[j]) {
                        j += 1;
                    }
                }
                if bytes.get(j) == Some(&b'(') {
                    return Some(&body[i..j]);
                }
                i = j;
                continue;
            }
            _ => {}
        }
        i += 1;
    }
    None
}

/// Whether a pointer operand is, as written, a global this module defines.
fn own_global(module: &Module, pointer: &str) -> bool {
    pointer.strip_prefix('@').is_some_and(|name| module.globals.contains(name))
}

/// The checks to put before `line`, if it reads or writes memory through
/// a pointer or calls through one.
fn checks_for(line: &str, modes: Modes, module: &Module, counts: &mut Counts) -> Result<Vec<String>, String> {
    let text = line.trim_start();
    let body = match text.find(" = ") {
        Some(i) if text.starts_with('%') => &text[i + 3..],
        _ => text,
    };
    let dbg = debug_location(line);
    let bad = |what: &str| format!("cannot read the {what} of: {text}");
    let store = |pointer: &str, size: &str| format!("  call void @{CHECK}(ptr {pointer}, {size}){dbg}");
    let load = |pointer: &str, size: &str| format!("  call void @{CHECK_LOAD}(ptr {pointer}, {size}){dbg}");
    let mut out = Vec::new();

    if let Some(rest) = body.strip_prefix("store ") {
        if !modes.stores {
            return Ok(out);
        }
        let rest = rest.strip_prefix("atomic ").unwrap_or(rest);
        let rest = rest.strip_prefix("volatile ").unwrap_or(rest);
        let parts = split_top(rest);
        let ty = first_token(parts[0]);
        let pointer = parts.get(1).and_then(|p| pointer_operand(p)).ok_or_else(|| bad("pointer"))?;
        counts.stores += 1;
        out.push(store(pointer, &size_of(ty)));
        return Ok(out);
    }
    if let Some(rest) = body.strip_prefix("load ") {
        if !modes.loads {
            return Ok(out);
        }
        let rest = rest.strip_prefix("atomic ").unwrap_or(rest);
        let rest = rest.strip_prefix("volatile ").unwrap_or(rest);
        let parts = split_top(rest);
        let ty = first_token(parts[0]);
        let pointer = parts.get(1).and_then(|p| pointer_operand(p)).ok_or_else(|| bad("pointer"))?;
        if own_global(module, pointer) {
            counts.own += 1;
        } else {
            counts.loads += 1;
            out.push(load(pointer, &size_of(ty)));
        }
        return Ok(out);
    }
    for op in ["atomicrmw ", "cmpxchg "] {
        if let Some(rest) = body.strip_prefix(op) {
            let parts = split_top(rest);
            let at = parts[0].find("ptr ").ok_or_else(|| bad("pointer"))?;
            let pointer = pointer_operand(&parts[0][at..]).ok_or_else(|| bad("pointer"))?;
            let ty = first_token(parts.get(1).ok_or_else(|| bad("type"))?);
            // What may be written may be read, so one check serves both.
            if modes.stores {
                counts.atomics += 1;
                out.push(store(pointer, &size_of(ty)));
            } else if modes.loads {
                counts.atomics += 1;
                out.push(load(pointer, &size_of(ty)));
            }
            return Ok(out);
        }
    }
    let is_call = ["call ", "tail call ", "musttail call ", "notail call ", "invoke "]
        .iter()
        .any(|p| body.starts_with(p));
    if !is_call {
        return Ok(out);
    }
    let asm = body.find(" asm ");
    if asm.is_some_and(|a| body.find(['@', '"']).is_none_or(|n| a < n)) {
        counts.assembly += 1;
        return Ok(out);
    }
    let Some((name, args)) = callee(body) else {
        if modes.calls {
            let target = indirect_target(body).ok_or_else(|| bad("target"))?;
            counts.calls += 1;
            out.push(format!("  call void @{CHECK_CALL}(ptr {target}){dbg}"));
        }
        return Ok(out);
    };
    // A masked store writes some lanes of a vector at the pointer. All of
    // the vector's extent is checked, lanes the mask leaves out included.
    if name.starts_with("llvm.masked.store.") || name.starts_with("llvm.masked.compressstore.") {
        if modes.stores {
            let args = split_top(args);
            let ty = first_token(args[0]);
            let pointer = args.get(1).and_then(|p| pointer_operand(p)).ok_or_else(|| bad("pointer"))?;
            counts.stores += 1;
            out.push(store(pointer, &size_of(ty)));
        }
        return Ok(out);
    }
    // A masked load likewise reads up to the extent of the vector it returns.
    if name.starts_with("llvm.masked.load.") || name.starts_with("llvm.masked.expandload.") {
        if modes.loads {
            let before = &body[..body.find('@').unwrap_or(0)];
            let ty = before.find('<').map(|i| first_token(&before[i..])).ok_or_else(|| bad("type"))?;
            let args = split_top(args);
            let pointer = pointer_operand(args[0]).ok_or_else(|| bad("pointer"))?;
            counts.loads += 1;
            out.push(load(pointer, &size_of(ty)));
        }
        return Ok(out);
    }
    if modes.stores && unhandled_writer(name) {
        return Err(format!("no check is known for a call of {name}: {text}"));
    }
    if modes.loads && unhandled_reader(name) {
        return Err(format!("no check is known for a call of {name}: {text}"));
    }
    let copies = ["llvm.memcpy.", "llvm.memmove."].iter().any(|p| name.starts_with(p))
        || matches!(libc_writer_name(name), Some("memcpy" | "memmove"));
    let fills = name.starts_with("llvm.memset.") || libc_writer_name(name) == Some("memset");
    if !copies && !fills {
        return Ok(out);
    }
    let args = split_top(args);
    if args.len() < 3 {
        return Err(bad("arguments"));
    }
    let length = args[2].trim();
    // "i64 [noundef] <operand>"; the operand may be a constant expression.
    // Attributes (`noundef`, `range(i64 1, 0)`) may stand before it.
    let length = length.strip_prefix("i64 ").and_then(integer_operand).ok_or_else(|| bad("length"))?;
    if modes.stores {
        let pointer = pointer_operand(args[0]).ok_or_else(|| bad("pointer"))?;
        counts.copies += 1;
        out.push(store(pointer, &format!("i64 {length}")));
    }
    if modes.loads && copies {
        let source = pointer_operand(args[1]).ok_or_else(|| bad("source"))?;
        counts.loads += 1;
        out.push(load(source, &format!("i64 {length}")));
    }
    Ok(out)
}

fn definitions(modes: Modes, declare_trap: bool) -> String {
    let mut out = String::new();
    if modes.stores || modes.loads {
        out.push_str("\n@__nxm_pdata_start = external global i8\n@__nxm_pdata_end = external global i8\n");
    }
    if modes.loads {
        out.push_str("@__nxm_pro_start = external global i8\n@__nxm_pro_end = external global i8\n");
        out.push_str("@__nxm_tls_start = external global i8\n@__nxm_tls_end = external global i8\n");
    }
    if modes.calls {
        out.push_str("@__nxm_ptext_start = external global i8\n@__nxm_ptext_end = external global i8\n");
    }
    if modes.stores {
        out.push_str(
            r#"
; A write of %n bytes at %p goes on only if all of it is in the lower half
; of the address space or in the image's range of program data.
define internal void @nxm_enforce_store(ptr %p, i64 %n) alwaysinline nounwind {
entry:
  %a = ptrtoint ptr %p to i64
  %e = add i64 %a, %n
  %both = or i64 %a, %e
  %low = icmp sgt i64 %both, -1
  %forward = icmp uge i64 %e, %a
  %user = and i1 %low, %forward
  br i1 %user, label %ok, label %image

image:
  %above = icmp uge i64 %a, ptrtoint (ptr @__nxm_pdata_start to i64)
  %below = icmp ule i64 %e, ptrtoint (ptr @__nxm_pdata_end to i64)
  %inside = and i1 %above, %below
  %own = and i1 %inside, %forward
  br i1 %own, label %ok, label %stop

stop:
  call void @llvm.trap()
  unreachable

ok:
  ret void
}
"#,
        );
    }
    if modes.loads {
        out.push_str(
            r#"
; A read of %n bytes at %p goes on only if all of it is in the lower half
; of the address space or in one of the image's ranges that are the
; programs' own: their data, their code and constants, the initial values
; of their thread-local variables. The second case is out of line, and
; called so that the caller keeps its registers.
define internal void @nxm_enforce_load(ptr %p, i64 %n) alwaysinline nounwind {
entry:
  %a = ptrtoint ptr %p to i64
  %e = add i64 %a, %n
  %both = or i64 %a, %e
  %low = icmp sgt i64 %both, -1
  %forward = icmp uge i64 %e, %a
  %user = and i1 %low, %forward
  br i1 %user, label %ok, label %image

image:
  call preserve_mostcc void @nxm_enforce_load_image(i64 %a, i64 %e)
  br label %ok

ok:
  ret void
}

define internal preserve_mostcc void @nxm_enforce_load_image(i64 %a, i64 %e) noinline nounwind cold section ".nxm_ptext" {
entry:
  %forward = icmp uge i64 %e, %a
  %d0 = icmp uge i64 %a, ptrtoint (ptr @__nxm_pdata_start to i64)
  %d1 = icmp ule i64 %e, ptrtoint (ptr @__nxm_pdata_end to i64)
  %data = and i1 %d0, %d1
  %r0 = icmp uge i64 %a, ptrtoint (ptr @__nxm_pro_start to i64)
  %r1 = icmp ule i64 %e, ptrtoint (ptr @__nxm_pro_end to i64)
  %readonly = and i1 %r0, %r1
  %t0 = icmp uge i64 %a, ptrtoint (ptr @__nxm_tls_start to i64)
  %t1 = icmp ule i64 %e, ptrtoint (ptr @__nxm_tls_end to i64)
  %tls = and i1 %t0, %t1
  %any0 = or i1 %data, %readonly
  %any = or i1 %any0, %tls
  %own = and i1 %any, %forward
  br i1 %own, label %ok, label %stop

stop:
  call void @llvm.trap()
  unreachable

ok:
  ret void
}
"#,
        );
    }
    if modes.calls {
        out.push_str(
            r#"
; A call through a pointer goes on only if the target is in the image's
; range of program code.
define internal void @nxm_enforce_call(ptr %f) alwaysinline nounwind {
entry:
  %a = ptrtoint ptr %f to i64
  %above = icmp uge i64 %a, ptrtoint (ptr @__nxm_ptext_start to i64)
  %below = icmp ult i64 %a, ptrtoint (ptr @__nxm_ptext_end to i64)
  %inside = and i1 %above, %below
  br i1 %inside, label %ok, label %stop

stop:
  call void @llvm.trap()
  unreachable

ok:
  ret void
}
"#,
        );
    }
    if declare_trap {
        out.push_str("\ndeclare void @llvm.trap()\n");
    }
    out
}

/// The name a line that starts with `@` defines, and the rest of the line
/// after " = ".
fn global_line(line: &str) -> Option<(&str, &str)> {
    let rest = line.strip_prefix('@')?;
    let (name, after) = if let Some(quoted) = rest.strip_prefix('"') {
        let end = quoted.find('"')?;
        (&quoted[..end], &quoted[end + 1..])
    } else {
        let end = rest.find(' ')?;
        (&rest[..end], &rest[end..])
    };
    Some((name, after.strip_prefix(" = ")?))
}

/// What a global's line says it is, from the words before its type.
#[derive(PartialEq, Debug)]
enum Global {
    Constant,
    Variable,
    Other,
}

fn global_kind(rest: &str) -> Global {
    for word in rest.split(' ') {
        match word {
            "external" | "extern_weak" | "alias" | "ifunc" => return Global::Other,
            "constant" => return Global::Constant,
            "global" => return Global::Variable,
            w if w.starts_with("thread_local") => return Global::Other,
            w if w.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"_()".contains(&b)) => {}
            _ => return Global::Other,
        }
    }
    Global::Other
}

/// A constant's line with the constant put in the programs' read-only
/// section; None if it names a section already. The section is named on
/// the constant itself and not by an attribute, because the kernel's link
/// merges equal constants that name no section: a program's string would
/// become one with the kernel's and lie among the kernel's data.
fn place_constant(line: &str) -> Result<Option<String>, String> {
    let bad = || format!("cannot read the constant: {line}");
    let at = line.find(" constant ").ok_or_else(bad)? + " constant ".len();
    // "<type> <initializer>" has no comma outside a bracket or a string;
    // what follows it is a list of properties.
    let parts = split_top(&line[at..]);
    if parts[1..].iter().any(|p| p.trim_start().starts_with("section ")) {
        return Ok(None);
    }
    let end = at + parts[0].len();
    // An attribute group, with no comma before it, ends the line.
    let (value, group) = match line[..end].rsplit_once(" #") {
        Some((before, n)) if parts.len() == 1 && n.bytes().all(|b| b.is_ascii_digit()) && !n.is_empty() => {
            (before.len(), &line[before.len()..end])
        }
        _ => (end, ""),
    };
    Ok(Some(format!("{}, section \"{RODATA_SECTION}\"{}{}", &line[..value], &line[end..], group)))
}

/// A function's `define` line with the function put in the programs' code
/// section; None if it names a section already.
fn place_function(line: &str) -> Result<Option<String>, String> {
    let bad = || format!("cannot read the definition: {line}");
    let at = line.find('@').ok_or_else(bad)?;
    let bytes = line.as_bytes();
    // Past the name, to the bracket that opens the parameters.
    let mut i = at + 1;
    if bytes.get(i) == Some(&b'"') {
        i += 1 + line[i + 1..].find('"').ok_or_else(bad)? + 1;
    }
    i += line[i..].find('(').ok_or_else(bad)?;
    let mut depth = 0i32;
    let mut quoted = false;
    let mut close = None;
    for (j, &c) in bytes.iter().enumerate().skip(i) {
        if quoted {
            quoted = c != b'"';
            continue;
        }
        match c {
            b'"' => quoted = true,
            b'(' => depth += 1,
            b')' => {
                depth -= 1;
                if depth == 0 {
                    close = Some(j);
                    break;
                }
            }
            _ => {}
        }
    }
    let close = close.ok_or_else(bad)?;
    // The words after the parameters, each with where it starts.
    let tail = &line[close + 1..];
    let mut depth = 0i32;
    let mut quoted = false;
    let mut start = None;
    let mut insert = None;
    let tail_bytes = tail.as_bytes();
    for j in 0..=tail_bytes.len() {
        let c = tail_bytes.get(j).copied().unwrap_or(b' ');
        if quoted {
            quoted = c != b'"';
            continue;
        }
        match c {
            b'"' => {
                quoted = true;
                start.get_or_insert(j);
            }
            b'(' => depth += 1,
            b')' => depth -= 1,
            b' ' if depth == 0 => {
                if let Some(from) = start.take() {
                    let word = &tail[from..j];
                    if word == "section" {
                        // A part of the text the compiler chose (C++ puts
                        // static constructors in .text.startup) is this
                        // section as well; any other is the source's own.
                        let rest = tail[j..].trim_start();
                        let name = rest.strip_prefix('"').and_then(|r| r.split('"').next()).ok_or_else(bad)?;
                        if name != ".text" && !name.starts_with(".text.") {
                            return Ok(None);
                        }
                        let at = close + 1 + j + (tail[j..].len() - rest.len());
                        return Ok(Some(format!("{}\"{TEXT_SECTION}\"{}", &line[..at], &line[at + name.len() + 2..])));
                    }
                    if insert.is_none()
                        && (matches!(word, "partition" | "comdat" | "align" | "gc" | "prefix" | "prologue" | "personality" | "{")
                            || word.starts_with('!')
                            || word.starts_with("comdat("))
                    {
                        insert = Some(from);
                    }
                }
            }
            _ => {
                start.get_or_insert(j);
            }
        }
    }
    let insert = close + 1 + insert.ok_or_else(bad)?;
    Ok(Some(format!("{}section \"{TEXT_SECTION}\" {}", &line[..insert], &line[insert..])))
}

fn run(modes: Modes) -> Result<(), String> {
    let stdin = io::stdin().lock();
    let mut out = BufWriter::new(io::stdout().lock());
    let mut counts = Counts::default();
    let mut module = Module::default();
    let mut in_function = false;
    let mut naked = false;
    let mut has_trap = false;
    let mut attributes: Vec<(String, bool)> = Vec::new();
    let mut held: Vec<String> = Vec::new();
    let place = modes.loads || modes.calls;
    let (mut placed_functions, mut placed_constants, mut kept_sections) = (0u64, 0u64, 0u64);

    // A function's attribute group comes after it in the file, so whether
    // it is naked (assembly only: no call may be put in it) is known only
    // once the whole module is read.
    for line in stdin.lines() {
        held.push(line.map_err(|e| e.to_string())?);
    }
    for line in &held {
        if let Some(rest) = line.strip_prefix("attributes #") {
            if let Some((id, body)) = rest.split_once(" = ") {
                attributes.push((format!("#{id}"), body.split([' ', '{', '}']).any(|w| w == "naked")));
            }
        }
        if line.starts_with("declare ") && line.contains("@llvm.trap(") {
            has_trap = true;
        }
        if line.starts_with("define ") || line.starts_with("declare ") {
            for name in [CHECK, CHECK_LOAD, CHECK_CALL] {
                if line.contains(&format!("@{name}(")) {
                    return Err(format!("the module already has a {name}"));
                }
            }
        }
        if let Some((name, rest)) = global_line(line) {
            if !name.starts_with("llvm.") && global_kind(rest) != Global::Other {
                module.globals.insert(name.to_string());
            }
        }
    }
    let w = |out: &mut BufWriter<io::StdoutLock>, s: &str| writeln!(out, "{s}").map_err(|e| e.to_string());
    for line in &held {
        if line.starts_with("define ") {
            in_function = true;
            naked = line.split(' ').any(|word| {
                word == "naked" || attributes.iter().any(|(id, is_naked)| *is_naked && word == id)
            });
            if place {
                match place_function(line)? {
                    Some(placed) => {
                        placed_functions += 1;
                        w(&mut out, &placed)?;
                    }
                    None => {
                        kept_sections += 1;
                        w(&mut out, line)?;
                    }
                }
                continue;
            }
        } else if line == "}" {
            in_function = false;
        } else if in_function && !naked && line.starts_with("  ") {
            for check in checks_for(line, modes, &module, &mut counts)? {
                w(&mut out, &check)?;
            }
        } else if place && !in_function {
            // A constant goes to the programs' read-only section.
            if let Some((name, rest)) = global_line(line) {
                if !name.starts_with("llvm.") && global_kind(rest) == Global::Constant {
                    match place_constant(line)? {
                        Some(placed) => {
                            placed_constants += 1;
                            w(&mut out, &placed)?;
                            continue;
                        }
                        None => kept_sections += 1,
                    }
                }
            }
        }
        w(&mut out, line)?;
    }
    out.write_all(definitions(modes, !has_trap).as_bytes()).map_err(|e| e.to_string())?;
    out.flush().map_err(|e| e.to_string())?;
    eprintln!(
        "enforce: checked {} stores, {} atomic updates, {} copies and fills, {} reads, {} calls through a pointer; not checked: {} reads of the module's own globals by name, {} uses of inline assembly, and machine code",
        counts.stores, counts.atomics, counts.copies, counts.loads, counts.calls, counts.own, counts.assembly
    );
    if place {
        eprintln!(
            "enforce: placed {placed_functions} functions and {placed_constants} constants; {kept_sections} keep a section of their own"
        );
    }
    Ok(())
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut modes = Modes::default();
    let mut usage = args.is_empty();
    for arg in &args {
        match arg.as_str() {
            "stores" => modes.stores = true,
            "loads" => modes.loads = true,
            "calls" => modes.calls = true,
            _ => usage = true,
        }
    }
    let result = if usage {
        Err("usage: nixamura-enforce stores|loads|calls... < module.ll > checked.ll".to_string())
    } else {
        run(modes)
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("nixamura-enforce: {e}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const STORES: Modes = Modes { stores: true, loads: false, calls: false };
    const ALL: Modes = Modes { stores: true, loads: true, calls: true };

    fn check(line: &str) -> Option<String> {
        checks_for(line, STORES, &Module::default(), &mut Counts::default()).unwrap().pop()
    }

    fn all(line: &str) -> Vec<String> {
        let mut module = Module::default();
        module.globals.insert("own".to_string());
        checks_for(line, ALL, &module, &mut Counts::default()).unwrap()
    }

    #[test]
    fn plain_store() {
        assert_eq!(
            check("  store i32 %v, ptr %p, align 4").unwrap(),
            "  call void @nxm_enforce_store(ptr %p, i64 ptrtoint (ptr getelementptr (i32, ptr null, i32 1) to i64))"
        );
    }

    #[test]
    fn store_of_a_pointer_and_a_vector() {
        assert!(check("  store ptr %a, ptr %b, align 8").unwrap().contains("(ptr %b, i64 ptrtoint (ptr getelementptr (ptr, "));
        let v = check("  store <4 x i32> <i32 1, i32 2, i32 3, i32 4>, ptr %q, align 16, !dbg !12").unwrap();
        assert!(v.contains("(ptr %q, ") && v.contains("(<4 x i32>, ptr null") && v.ends_with(", !dbg !12"));
    }

    #[test]
    fn store_to_a_constant_expression() {
        let c = check("  store volatile i8 0, ptr getelementptr inbounds (i8, ptr @buf, i64 4), align 1").unwrap();
        assert!(c.contains("(ptr getelementptr inbounds (i8, ptr @buf, i64 4), i64 "));
    }

    #[test]
    fn atomic_store_has_an_ordering_after_the_pointer() {
        assert!(check("  store atomic i64 %v, ptr %40 release, align 8").unwrap().contains("(ptr %40, i64 "));
        assert!(check("  store atomic i8 0, ptr getelementptr inbounds nuw (i8, ptr @g, i64 2) seq_cst, align 1")
            .unwrap()
            .contains("(ptr getelementptr inbounds nuw (i8, ptr @g, i64 2), i64 "));
    }

    #[test]
    fn atomics() {
        assert!(check("  %old = atomicrmw add ptr %p, i64 1 seq_cst, align 8").unwrap().contains("(ptr %p, i64 ptrtoint (ptr getelementptr (i64,"));
        assert!(check("  %r = cmpxchg weak ptr %p, i32 %c, i32 %n seq_cst seq_cst").unwrap().contains("(ptr %p, i64 ptrtoint (ptr getelementptr (i32,"));
    }

    #[test]
    fn copies() {
        assert_eq!(
            check("  tail call void @llvm.memcpy.p0.p0.i64(ptr noundef nonnull align 1 dereferenceable(16) %d, ptr align 1 %s, i64 16, i1 false)").unwrap(),
            "  call void @nxm_enforce_store(ptr %d, i64 16)"
        );
        assert_eq!(
            check("  %r = call ptr @nxu12_memset(ptr noundef %d, i32 noundef 0, i64 noundef %n) #4").unwrap(),
            "  call void @nxm_enforce_store(ptr %d, i64 %n)"
        );
        assert_eq!(
            check("  call void @llvm.memset.p0.i64(ptr @data, i8 0, i64 sub (i64 0, i64 ptrtoint (ptr @data to i64)), i1 false)").unwrap(),
            "  call void @nxm_enforce_store(ptr @data, i64 sub (i64 0, i64 ptrtoint (ptr @data to i64)))"
        );
        assert_eq!(
            check("  tail call void @llvm.memcpy.p0.p0.i64(ptr noundef %d, ptr readonly %s, i64 range(i64 1, 0) %n, i1 false)").unwrap(),
            "  call void @nxm_enforce_store(ptr %d, i64 %n)"
        );
        assert!(check("  %r = call ptr @nxu12_memchr(ptr %d, i32 0, i64 %n)").is_none());
        assert!(check("  %r = call i32 @f(ptr %d)").is_none());
        assert!(check("  %x = load i32, ptr %p, align 4").is_none());
    }

    #[test]
    fn unknown_writers_stop_the_build() {
        assert!(checks_for(
            "  call void @llvm.masked.scatter.v4i32.v4p0(<4 x i32> %v, <4 x ptr> %p, i32 4, <4 x i1> %m)",
            STORES,
            &Module::default(),
            &mut Counts::default()
        )
        .is_err());
        assert_eq!(
            check("  tail call void @llvm.masked.store.v32i8.p0(<32 x i8> %842, ptr %138, i32 1, <32 x i1> %841)").unwrap(),
            "  call void @nxm_enforce_store(ptr %138, i64 ptrtoint (ptr getelementptr (<32 x i8>, ptr null, i32 1) to i64))"
        );
    }

    #[test]
    fn assembly_is_counted() {
        let mut counts = Counts::default();
        assert!(checks_for("  call void asm \"lock; orl $$0,(%rsp)\", \"~{memory}\"()", ALL, &Module::default(), &mut counts).unwrap().is_empty());
        assert_eq!(counts.assembly, 1);
    }

    #[test]
    fn loads() {
        assert_eq!(
            all("  %x = load i32, ptr %p, align 4, !dbg !7"),
            ["  call void @nxm_enforce_load(ptr %p, i64 ptrtoint (ptr getelementptr (i32, ptr null, i32 1) to i64)), !dbg !7"]
        );
        assert!(all("  %x = load atomic volatile ptr, ptr %p seq_cst, align 8")[0].contains("(ptr %p, i64 ptrtoint (ptr getelementptr (ptr,"));
        assert!(all("  %x = load i8, ptr getelementptr inbounds (i8, ptr @own, i64 4), align 1")[0].contains("@nxm_enforce_load(ptr getelementptr inbounds (i8, ptr @own, i64 4), "));
        // The module's own global, by name: nothing to check.
        assert!(all("  %x = load i64, ptr @own, align 8").is_empty());
        assert_eq!(all("  %x = load i64, ptr @other, align 8").len(), 1);
        // With stores only, a load is left alone.
        assert!(check("  %x = load i32, ptr %p, align 4").is_none());
    }

    #[test]
    fn a_copy_reads_its_source() {
        assert_eq!(
            all("  tail call void @llvm.memcpy.p0.p0.i64(ptr align 1 %d, ptr align 1 %s, i64 %n, i1 false)"),
            ["  call void @nxm_enforce_store(ptr %d, i64 %n)", "  call void @nxm_enforce_load(ptr %s, i64 %n)"]
        );
        assert_eq!(all("  %r = call ptr @nxu3_memmove(ptr %d, ptr %s, i64 8)").len(), 2);
        assert_eq!(all("  call void @llvm.memset.p0.i64(ptr %d, i8 0, i64 %n, i1 false)").len(), 1);
        assert!(all("  %v = call <4 x i32> @llvm.masked.load.v4i32.p0(ptr %p, i32 4, <4 x i1> %m, <4 x i32> poison)")[0]
            .contains("@nxm_enforce_load(ptr %p, i64 ptrtoint (ptr getelementptr (<4 x i32>, ptr null"));
        assert!(checks_for(
            "  %v = call <4 x i32> @llvm.masked.gather.v4i32.v4p0(<4 x ptr> %p, i32 4, <4 x i1> %m, <4 x i32> poison)",
            ALL,
            &Module::default(),
            &mut Counts::default()
        )
        .is_err());
    }

    #[test]
    fn atomics_with_loads_only() {
        let loads = Modes { stores: false, loads: true, calls: false };
        let got = checks_for("  %old = atomicrmw add ptr %p, i64 1 seq_cst", loads, &Module::default(), &mut Counts::default()).unwrap();
        assert!(got[0].contains("@nxm_enforce_load(ptr %p, "));
    }

    #[test]
    fn calls_through_a_pointer() {
        assert_eq!(all("  %r = tail call i32 %f(ptr noundef %a) #5, !dbg !9"), ["  call void @nxm_enforce_call(ptr %f), !dbg !9"]);
        assert_eq!(all("  call void (ptr, ...) %12(ptr %a, i32 1)"), ["  call void @nxm_enforce_call(ptr %12)"]);
        assert_eq!(
            all("  %r = invoke noundef i32 %\"fn ptr\"(ptr %this) to label %ok unwind label %pad"),
            ["  call void @nxm_enforce_call(ptr %\"fn ptr\")"]
        );
        assert_eq!(all("  %r = call %struct.pair %7(i64 1)"), ["  call void @nxm_enforce_call(ptr %7)"]);
        assert!(all("  %r = call i32 @f(ptr %d)").is_empty());
        assert!(all("  call void @g(ptr %f)").is_empty());
        assert_eq!(
            all("  %6 = invoke i32 null(ptr noundef %0, ptr noundef %1, ptr noundef %2)"),
            ["  call void @nxm_enforce_call(ptr null)"]
        );
        assert_eq!(
            all("  tail call void inttoptr (i64 4096 to ptr)(i32 noundef 1) #3"),
            ["  call void @nxm_enforce_call(ptr inttoptr (i64 4096 to ptr))"]
        );
        assert_eq!(all("  call void undef()"), ["  call void @nxm_enforce_call(ptr undef)"]);
    }

    #[test]
    fn functions_are_placed() {
        assert_eq!(
            place_function("define dso_local i32 @main(i32 noundef %0, ptr noundef %1) local_unnamed_addr #0 !dbg !5 {").unwrap().unwrap(),
            "define dso_local i32 @main(i32 noundef %0, ptr noundef %1) local_unnamed_addr #0 section \".nxm_ptext\" !dbg !5 {"
        );
        assert_eq!(
            place_function("define internal void @\"a (b)\"() {").unwrap().unwrap(),
            "define internal void @\"a (b)\"() section \".nxm_ptext\" {"
        );
        assert_eq!(
            place_function("define void @f(ptr %p) #3 align 16 personality ptr @__gxx_personality_v0 {").unwrap().unwrap(),
            "define void @f(ptr %p) #3 section \".nxm_ptext\" align 16 personality ptr @__gxx_personality_v0 {"
        );
        assert_eq!(
            place_function("define linkonce_odr void @g() comdat {").unwrap().unwrap(),
            "define linkonce_odr void @g() section \".nxm_ptext\" comdat {"
        );
        assert!(place_function("define void @h() section \".init.text\" {").unwrap().is_none());
        assert_eq!(
            place_function("define internal void @_GLOBAL__I_000100() #42 section \".text.startup\" {").unwrap().unwrap(),
            "define internal void @_GLOBAL__I_000100() #42 section \".nxm_ptext\" {"
        );
        assert_eq!(
            place_function("define void @c() section \".text.unlikely.\" align 16 !dbg !4 {").unwrap().unwrap(),
            "define void @c() section \".nxm_ptext\" align 16 !dbg !4 {"
        );
    }

    #[test]
    fn globals_are_told_apart() {
        assert_eq!(global_line("@.str.5 = private unnamed_addr constant [3 x i8] c\"ab\\00\", align 1"), Some((".str.5", "private unnamed_addr constant [3 x i8] c\"ab\\00\", align 1")));
        assert_eq!(global_kind("private unnamed_addr constant [3 x i8] c\"ab\\00\", align 1"), Global::Constant);
        assert_eq!(global_kind("internal global i32 0, align 4 #2"), Global::Variable);
        assert_eq!(global_kind("external global i32"), Global::Other);
        assert_eq!(global_kind("internal thread_local(initialexec) global i32 0"), Global::Other);
        assert_eq!(global_line("@\"a b\" = constant i8 0").unwrap().0, "a b");
    }

    #[test]
    fn constants_are_placed() {
        assert_eq!(
            place_constant("@.str = private unnamed_addr constant [3 x i8] c\"a,\\00\", align 1").unwrap().unwrap(),
            "@.str = private unnamed_addr constant [3 x i8] c\"a,\\00\", section \".nxm_prodata\", align 1"
        );
        assert_eq!(
            place_constant("@t = internal constant [2 x i32] [i32 1, i32 2]").unwrap().unwrap(),
            "@t = internal constant [2 x i32] [i32 1, i32 2], section \".nxm_prodata\""
        );
        assert_eq!(
            place_constant("@v = linkonce_odr constant { [3 x ptr] } { [3 x ptr] [ptr null, ptr @ti, ptr @f] }, comdat, align 8, !dbg !3").unwrap().unwrap(),
            "@v = linkonce_odr constant { [3 x ptr] } { [3 x ptr] [ptr null, ptr @ti, ptr @f] }, section \".nxm_prodata\", comdat, align 8, !dbg !3"
        );
        assert_eq!(
            place_constant("@w = constant i32 7 #4").unwrap().unwrap(),
            "@w = constant i32 7, section \".nxm_prodata\" #4"
        );
        assert_eq!(
            place_constant("@x = constant i32 7, align 4 #4").unwrap().unwrap(),
            "@x = constant i32 7, section \".nxm_prodata\", align 4 #4"
        );
        assert!(place_constant("@s = constant i32 1, section \"mine\", align 4").unwrap().is_none());
    }
}
