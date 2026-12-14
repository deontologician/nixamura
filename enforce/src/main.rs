// SPDX-License-Identifier: GPL-2.0
//! Checks compiled into programs that are linked into the kernel image.
//!
//!   nixamura-enforce stores < module.ll > checked.ll
//!
//! A program in ring 0 can write anywhere the kernel can. The hardware
//! would have stopped a ring-3 program's store to kernel memory; here the
//! program's own code checks instead. Before every instruction of the
//! module that writes memory through a pointer, a call is put that lets the
//! write through only if all of it lies in the lower half of the address
//! space (the program's stack, heap and mappings) or in the range of the
//! image that holds the programs' own writable data, and otherwise stops
//! the program with an invalid instruction.
//!
//! What is checked: `store`, `atomicrmw`, `cmpxchg`, the memory intrinsics
//! (`llvm.memcpy`, `llvm.memmove`, `llvm.memset`), masked vector stores
//! (over the vector's whole extent), and calls to the C
//! library's `memcpy`, `memmove` and `memset`, which are assembly there.
//! An intrinsic that writes memory and is not one of these stops the build.
//!
//! What is not, and is counted on stderr: inline assembly, and anything the
//! module calls that is machine code. Control flow is not checked at all.
//! So this catches a wild store written in C; it does not hold against
//! code that sets out to get around it.

use std::io::{self, BufRead, BufWriter, Write};
use std::process::ExitCode;

const CHECK: &str = "nxm_enforce_store";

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
fn libc_writer(name: &str) -> bool {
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
    matches!(bare, "memcpy" | "memmove" | "memset")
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

#[derive(Default)]
struct Counts {
    stores: u64,
    atomics: u64,
    copies: u64,
    assembly: u64,
}

/// The check to put before `line`, if it writes memory through a pointer.
fn check_for(line: &str, counts: &mut Counts) -> Result<Option<String>, String> {
    let text = line.trim_start();
    let body = match text.find(" = ") {
        Some(i) if text.starts_with('%') => &text[i + 3..],
        _ => text,
    };
    let dbg = debug_location(line);
    let bad = |what: &str| format!("cannot read the {what} of: {text}");

    if let Some(rest) = body.strip_prefix("store ") {
        let rest = rest.strip_prefix("atomic ").unwrap_or(rest);
        let rest = rest.strip_prefix("volatile ").unwrap_or(rest);
        let parts = split_top(rest);
        let ty = first_token(parts[0]);
        let pointer = parts.get(1).and_then(|p| pointer_operand(p)).ok_or_else(|| bad("pointer"))?;
        counts.stores += 1;
        return Ok(Some(format!("  call void @{CHECK}(ptr {pointer}, {}){dbg}", size_of(ty))));
    }
    for op in ["atomicrmw ", "cmpxchg "] {
        if let Some(rest) = body.strip_prefix(op) {
            let parts = split_top(rest);
            let at = parts[0].find("ptr ").ok_or_else(|| bad("pointer"))?;
            let pointer = pointer_operand(&parts[0][at..]).ok_or_else(|| bad("pointer"))?;
            let ty = first_token(parts.get(1).ok_or_else(|| bad("type"))?);
            counts.atomics += 1;
            return Ok(Some(format!("  call void @{CHECK}(ptr {pointer}, {}){dbg}", size_of(ty))));
        }
    }
    let is_call = ["call ", "tail call ", "musttail call ", "notail call ", "invoke "]
        .iter()
        .any(|p| body.starts_with(p));
    if !is_call {
        return Ok(None);
    }
    let asm = body.find(" asm ");
    if asm.is_some_and(|a| body.find(['@', '"']).is_none_or(|n| a < n)) {
        counts.assembly += 1;
        return Ok(None);
    }
    let Some((name, args)) = callee(body) else {
        return Ok(None);
    };
    // A masked store writes some lanes of a vector at the pointer. All of
    // the vector's extent is checked, lanes the mask leaves out included.
    if name.starts_with("llvm.masked.store.") || name.starts_with("llvm.masked.compressstore.") {
        let args = split_top(args);
        let ty = first_token(args[0]);
        let pointer = args.get(1).and_then(|p| pointer_operand(p)).ok_or_else(|| bad("pointer"))?;
        counts.stores += 1;
        return Ok(Some(format!("  call void @{CHECK}(ptr {pointer}, {}){dbg}", size_of(ty))));
    }
    if unhandled_writer(name) {
        return Err(format!("no check is known for a call of {name}: {text}"));
    }
    let intrinsic = ["llvm.memcpy.", "llvm.memmove.", "llvm.memset."].iter().any(|p| name.starts_with(p));
    if !intrinsic && !libc_writer(name) {
        return Ok(None);
    }
    let args = split_top(args);
    if args.len() < 3 {
        return Err(bad("arguments"));
    }
    let pointer = pointer_operand(args[0]).ok_or_else(|| bad("pointer"))?;
    let length = args[2].trim();
    // "i64 [noundef] <operand>"; the operand may be a constant expression.
    // Attributes (`noundef`, `range(i64 1, 0)`) may stand before it.
    let length = length.strip_prefix("i64 ").and_then(integer_operand).ok_or_else(|| bad("length"))?;
    counts.copies += 1;
    Ok(Some(format!("  call void @{CHECK}(ptr {pointer}, i64 {length}){dbg}")))
}

fn definitions(declare_trap: bool) -> String {
    let mut out = String::new();
    out.push_str(
        r#"
@__nxm_pdata_start = external global i8
@__nxm_pdata_end = external global i8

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
    if declare_trap {
        out.push_str("\ndeclare void @llvm.trap()\n");
    }
    out
}

fn stores() -> Result<(), String> {
    let stdin = io::stdin().lock();
    let mut out = BufWriter::new(io::stdout().lock());
    let mut counts = Counts::default();
    let mut in_function = false;
    let mut naked = false;
    let mut has_trap = false;
    let mut attributes: Vec<(String, bool)> = Vec::new();
    let mut held: Vec<String> = Vec::new();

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
        if (line.starts_with("define ") || line.starts_with("declare ")) && line.contains(&format!("@{CHECK}(")) {
            return Err(format!("the module already has a {CHECK}"));
        }
    }
    let w = |out: &mut BufWriter<io::StdoutLock>, s: &str| writeln!(out, "{s}").map_err(|e| e.to_string());
    for line in &held {
        if line.starts_with("define ") {
            in_function = true;
            naked = line.split(' ').any(|word| {
                word == "naked" || attributes.iter().any(|(id, is_naked)| *is_naked && word == id)
            });
        } else if line == "}" {
            in_function = false;
        } else if in_function && !naked && line.starts_with("  ") {
            if let Some(check) = check_for(line, &mut counts)? {
                w(&mut out, &check)?;
            }
        }
        w(&mut out, line)?;
    }
    out.write_all(definitions(!has_trap).as_bytes()).map_err(|e| e.to_string())?;
    out.flush().map_err(|e| e.to_string())?;
    eprintln!(
        "enforce: checked {} stores, {} atomic updates, {} copies and fills; not checked: {} uses of inline assembly, and machine code",
        counts.stores, counts.atomics, counts.copies, counts.assembly
    );
    Ok(())
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let result = match args.first().map(String::as_str) {
        Some("stores") if args.len() == 1 => stores(),
        _ => Err("usage: nixamura-enforce stores < module.ll > checked.ll".to_string()),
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

    fn check(line: &str) -> Option<String> {
        check_for(line, &mut Counts::default()).unwrap()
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
        assert!(check_for(
            "  call void @llvm.masked.scatter.v4i32.v4p0(<4 x i32> %v, <4 x ptr> %p, i32 4, <4 x i1> %m)",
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
        assert!(check_for("  call void asm \"lock; orl $$0,(%rsp)\", \"~{memory}\"()", &mut counts).unwrap().is_none());
        assert_eq!(counts.assembly, 1);
    }
}
