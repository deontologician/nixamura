//! `nixamura ir-program`: turn a linked program module into one the kernel's
//! link can take.
//!
//! The input is textual LLVM IR on stdin, the output goes to stdout. Three
//! things are done to it.
//!
//! Names. A program module is linked into the kernel's LTO link with
//! everything but its entry point internal. Internal is not enough: the link
//! produces one object file, and inside one object a reference to `memset`
//! binds to a local symbol called `memset` if there is one. The kernel's own
//! calls would land in the program's C library. So each defined name gets a
//! prefix unique to the program. Names the module only declares are left
//! alone; those are the kernel's.
//!
//! Constructors. `@llvm.global_ctors` in a module linked into the kernel
//! would join the kernel's own constructors and run at boot. It becomes an
//! ordinary constant array, `nxm_ctors`, with its length in
//! `nxm_ctors_count`; the program's start code (userland/start.c) runs them
//! before main in every process. `@llvm.global_dtors` becomes `nxm_dtors`
//! the same way, run at exit.
//!
//! The wchar_t flag. The kernel is built with a two-byte wchar_t and the
//! linker refuses to merge modules that disagree. The flag only labels the
//! module: the code keeps its four-byte wchar_t, and no wide string crosses
//! into the kernel.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::io::{Read, Write};

fn ident_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'-' | b'$' | b'.' | b'_')
}

/// Rewrite `@name`, `@"name"`, `$name` and `$"name"` to the new name `to`
/// gives for each (None: unchanged). Quoted strings and comments are copied
/// through untouched. `to` is told whether the name is a symbol (`@`) or a
/// comdat (`$`).
pub fn rename_by(ir: &[u8], to: &dyn Fn(u8, &[u8]) -> Option<Vec<u8>>) -> Result<Vec<u8>, String> {
    let mut out = Vec::with_capacity(ir.len() + ir.len() / 8);
    let mut i = 0;
    while i < ir.len() {
        let b = ir[i];
        match b {
            b';' => {
                let end = ir[i..].iter().position(|&c| c == b'\n').map_or(ir.len(), |n| i + n);
                out.extend_from_slice(&ir[i..end]);
                i = end;
            }
            b'"' => {
                // LLVM escapes a quote inside a string as \22, so the next
                // quote always closes it.
                let close = ir[i + 1..]
                    .iter()
                    .position(|&c| c == b'"')
                    .ok_or("unterminated string in the module")?;
                out.extend_from_slice(&ir[i..=i + 1 + close]);
                i += close + 2;
            }
            b'@' | b'$' => {
                out.push(b);
                i += 1;
                let quoted = ir.get(i) == Some(&b'"');
                let (name, next) = if quoted {
                    let close = ir[i + 1..]
                        .iter()
                        .position(|&c| c == b'"')
                        .ok_or("unterminated quoted name in the module")?;
                    (&ir[i + 1..i + 1 + close], i + close + 2)
                } else {
                    let len = ir[i..].iter().take_while(|&&c| ident_byte(c)).count();
                    (&ir[i..i + len], i + len)
                };
                if quoted {
                    out.push(b'"');
                }
                match to(b, name) {
                    Some(new) => out.extend_from_slice(&new),
                    None => out.extend_from_slice(name),
                }
                if quoted {
                    out.push(b'"');
                }
                i = next;
            }
            _ => {
                out.push(b);
                i += 1;
            }
        }
    }
    Ok(out)
}

/// The text of the assembly on a line: `module asm "TEXT"` or
/// `... asm [flags] "TEXT", "constraints"`. (start, end) of TEXT.
fn asm_text(line: &str) -> Option<(usize, usize)> {
    let at = if line.starts_with("module asm \"") { 0 } else { line.find(" asm ")? + 1 };
    let open = at + line[at..].find('"')?;
    // Only flag words may stand between `asm` and its text.
    if !line[at + 3..open].bytes().all(|b| b == b' ' || b.is_ascii_lowercase()) {
        return None;
    }
    let close = open + 1 + line[open + 1..].find('"')?;
    Some((open + 1, close))
}

fn asm_word_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'$')
}

/// The words of a line's assembly text that can name a symbol, with where
/// each starts in the line: the operands of its statements. Not a
/// statement's label, instruction prefixes (`lock`, `rep`), its mnemonic
/// or directive, or a register (`%rax`).
fn asm_words(line: &str) -> Vec<(usize, &str)> {
    const PREFIXES: [&str; 12] =
        ["lock", "rep", "repe", "repz", "repne", "repnz", "data16", "addr32", "notrack", "bnd", "xacquire", "xrelease"];
    let Some((start, end)) = asm_text(line) else { return Vec::new() };
    let bytes = line.as_bytes();
    let mut words = Vec::new();
    let mut i = start;
    // Until a statement's mnemonic or directive has gone by.
    let mut head = true;
    while i < end {
        // An escape (\0A, \09, \22) is two hex digits, never a name; a
        // line feed ends the statement.
        if bytes[i] == b'\\' {
            let stop = (i + 3).min(end);
            if &line[i..stop] == "\\0A" {
                head = true;
            }
            i = stop;
        } else if bytes[i] == b';' {
            head = true;
            i += 1;
        } else if asm_word_byte(bytes[i]) {
            let len = bytes[i..end].iter().take_while(|&&b| asm_word_byte(b)).count();
            let word = &line[i..i + len];
            let label = bytes.get(i + len) == Some(&b':');
            let register = i > start && bytes[i - 1] == b'%';
            if head {
                // A label or a prefix leaves the mnemonic still to come.
                head = label || PREFIXES.contains(&word);
            } else if !register && !word.as_bytes()[0].is_ascii_digit() {
                words.push((i, word));
            }
            i += len;
        } else {
            i += 1;
        }
    }
    words
}

/// Names assembly mentions that the module defines for itself alone
/// (`internal`). In an object file the two are one symbol; in a link of
/// many modules' bitcode the compiler may rename the definition and the
/// assembly's text would not follow (FRR's note about its `xref_array`
/// section names the section's two bounds, which `section_bounds` defines).
/// Here the definition becomes a hidden one under the copy's prefix, and
/// every mention of it, in code and in assembly, is of that name. With an
/// empty prefix nothing is changed and the names are only listed.
pub fn asm_own(ir: &str, with: &str) -> (String, Vec<String>) {
    let mut mentioned: BTreeSet<&str> = BTreeSet::new();
    for line in ir.lines() {
        mentioned.extend(asm_words(line).into_iter().map(|(_, word)| word));
    }
    if mentioned.is_empty() {
        return (ir.to_string(), Vec::new());
    }
    let own: BTreeSet<&str> = ir
        .lines()
        .filter_map(|line| {
            let (name, value) = line.strip_prefix('@')?.split_once(" = ")?;
            (value.starts_with("internal ") && mentioned.contains(name)).then_some(name)
        })
        .collect();
    let names: Vec<String> = own.iter().map(|name| name.to_string()).collect();
    if own.is_empty() || with.is_empty() {
        return (ir.to_string(), names);
    }
    let mut out = String::with_capacity(ir.len() + 64 * own.len());
    for line in ir.split_inclusive('\n') {
        let words = asm_words(line);
        // The definition itself: no longer the module's alone.
        let defined = line
            .strip_prefix('@')
            .and_then(|rest| rest.split_once(" = "))
            .is_some_and(|(name, value)| own.contains(name) && value.starts_with("internal "));
        let line: std::borrow::Cow<str> =
            if defined { line.replacen(" = internal ", " = hidden ", 1).into() } else { line.into() };
        let bytes = line.as_bytes();
        let mut i = 0;
        let mut next = words.iter().filter(|(_, word)| own.contains(word)).map(|(at, _)| *at).peekable();
        while i < bytes.len() {
            if !defined && next.peek() == Some(&i) {
                next.next();
                out.push_str(with);
            }
            if bytes[i] == b'@' {
                let len = bytes[i + 1..].iter().take_while(|&&b| ident_byte(b)).count();
                let name = &line[i + 1..i + 1 + len];
                out.push('@');
                if own.contains(name) {
                    out.push_str(with);
                }
                out.push_str(name);
                i += 1 + len;
            } else {
                let len = line[i..].chars().next().map_or(1, char::len_utf8);
                out.push_str(&line[i..i + len]);
                i += len;
            }
        }
    }
    (out, names)
}

/// Names a module refers to that only its assembly defines, as a label
/// (libpsx's signal restorer is one). The compiler does not know such a
/// name is defined, so nothing lists it as the module's own and nothing
/// would make it unique to the program. Here the label and every mention
/// of it in assembly get the prefix; the names are returned so that the
/// references from code get it too.
pub fn asm_labels(ir: &str, with: &str) -> (String, Vec<String>) {
    let mut labels: BTreeSet<&str> = BTreeSet::new();
    for line in ir.lines() {
        let Some((start, end)) = asm_text(line) else { continue };
        for statement in line[start..end].split("\\0A").flat_map(|l| l.split(';')) {
            let statement = statement.trim_start_matches("\\09").trim_start();
            let len = statement.bytes().take_while(|&b| asm_word_byte(b)).count();
            let name = &statement[..len];
            if len > 0 && statement[len..].starts_with(':') && !name.as_bytes()[0].is_ascii_digit() {
                labels.insert(name);
            }
        }
    }
    // Only those the code refers to; any other label is the assembly's own
    // business.
    labels.retain(|name| {
        let needle = format!("@{name}");
        ir.match_indices(&needle).any(|(at, _)| !ir.as_bytes().get(at + needle.len()).copied().is_some_and(ident_byte))
    });
    if labels.is_empty() {
        return (ir.to_string(), Vec::new());
    }
    let mut out = String::with_capacity(ir.len() + 64);
    for line in ir.split_inclusive('\n') {
        let Some((start, end)) = asm_text(line) else {
            out.push_str(line);
            continue;
        };
        out.push_str(&line[..start]);
        let text = &line[start..end];
        let bytes = text.as_bytes();
        let mut i = 0;
        while i < bytes.len() {
            // An escape (\0A, \09, \22) is two hex digits, never a name.
            if bytes[i] == b'\\' {
                let stop = (i + 3).min(bytes.len());
                out.push_str(&text[i..stop]);
                i = stop;
            } else if asm_word_byte(bytes[i]) {
                let len = bytes[i..].iter().take_while(|&&b| asm_word_byte(b)).count();
                let word = &text[i..i + len];
                if labels.contains(word) {
                    out.push_str(with);
                }
                out.push_str(word);
                i += len;
            } else {
                let len = text[i..].chars().next().map_or(1, char::len_utf8);
                out.push_str(&text[i..i + len]);
                i += len;
            }
        }
        out.push_str(&line[end..]);
    }
    (out, labels.into_iter().map(str::to_string).collect())
}

/// Where the type at the start of `s` ends.
fn type_end(s: &str) -> Option<usize> {
    let bytes = s.as_bytes();
    if !matches!(bytes.first()?, b'[' | b'{' | b'<') {
        return Some(s.find([' ', ',']).unwrap_or(s.len()));
    }
    let mut depth = 0;
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'"' => i += 1 + s[i + 1..].find('"')?,
            b'[' | b'{' | b'<' => depth += 1,
            b']' | b'}' | b'>' => {
                depth -= 1;
                if depth == 0 {
                    return Some(i + 1);
                }
            }
            _ => {}
        }
        i += 1;
    }
    None
}

/// Code a package placed in a section of its own name goes where all code
/// goes. libc++ keeps `operator new` in `__lcxx_override`; the kernel's
/// linker script has no place for such a section, and the linker would put
/// it after the last code it knows of, which is the part of the image that
/// is freed once the kernel has started. A section whose bounds the program
/// asks for is refused before this (section_bounds).
pub fn code_in_the_text(ir: &str) -> String {
    const ATTRIBUTE: &str = " section \"";
    let mut out = String::with_capacity(ir.len());
    for line in ir.split_inclusive('\n') {
        let at = if line.starts_with("define ") { line.rfind(ATTRIBUTE) } else { None };
        match at.and_then(|at| line[at + ATTRIBUTE.len()..].find('"').map(|end| (at, at + ATTRIBUTE.len() + end + 1))) {
            Some((at, end)) => {
                out.push_str(&line[..at]);
                out.push_str(&line[end..]);
            }
            None => out.push_str(line),
        }
    }
    out
}

/// `__start_X` and `__stop_X` are symbols a linker defines around the
/// output section X, for code that collects records from every object by
/// putting them in that section (systemd's error maps and destructor
/// lists). Here the module is all there is of the program and no linker
/// lays the section out, so the pass does: the section's variables become
/// the fields of one variable, in the module's order, each old name an
/// alias of its field, and the two symbols aliases of its start and end.
/// Fields are aligned as their types are, which is what the linker's
/// placement comes to when the records have one alignment, as in an array
/// they must. Returns the text and the names it defined.
pub fn section_bounds(ir: &str) -> Result<(String, Vec<String>), String> {
    let mut sections: BTreeSet<&str> = BTreeSet::new();
    let mut weak: HashSet<&str> = HashSet::new();
    fn bound(line: &str) -> Option<(&str, bool)> {
        let rest = line.strip_prefix("@__start_").or_else(|| line.strip_prefix("@__stop_"))?;
        let (section, value) = rest.split_once(" = ")?;
        let weak = value.starts_with("extern_weak ");
        (weak || value.starts_with("external ")).then_some((section, weak))
    }
    for line in ir.lines() {
        if let Some((section, is_weak)) = bound(line) {
            sections.insert(section);
            if is_weak {
                weak.insert(section);
            }
        }
    }
    if sections.is_empty() {
        return Ok((ir.to_string(), Vec::new()));
    }
    struct Member<'a> {
        name: &'a str,
        attributes: &'a str,
        ty: &'a str,
        init: &'a str,
        align: u64,
        writable: bool,
    }
    let mut members: BTreeMap<&str, Vec<Member>> = BTreeMap::new();
    /// Where a line's `section "X"` attribute starts (at its comma, on a
    /// variable) and the name.
    fn section_of(line: &str) -> Option<(usize, &str)> {
        const ATTRIBUTE: &str = " section \"";
        let at = line.rfind(ATTRIBUTE)?;
        let name = line[at + ATTRIBUTE.len()..].split('"').next()?;
        Some((if line[..at].ends_with(',') { at - 1 } else { at }, name))
    }
    for line in ir.lines() {
        let Some((at, name)) = section_of(line) else { continue };
        let Some(&section) = sections.get(name) else { continue };
        if !line.starts_with('@') {
            return Err(format!("code is placed in section {section}, whose bounds the program asks for"));
        }
        let parsed = (|| {
            let (name, value) = line[1..].split_once(" = ")?;
            let (kind_at, writable) = match (value.find("constant "), value.find("global ")) {
                (Some(c), Some(g)) if g < c => (g, true),
                (Some(c), _) => (c, false),
                (None, Some(g)) => (g, true),
                (None, None) => return None,
            };
            let attributes = &value[..kind_at];
            let body_at = kind_at + if writable { "global ".len() } else { "constant ".len() };
            let body = &value[body_at..value.len() - (line.len() - at)];
            let end = type_end(body)?;
            let init = body[end..].trim();
            if init.is_empty() || attributes.contains("external") || attributes.contains("thread_local") {
                return None;
            }
            let align = line[at..]
                .split(", align ")
                .nth(1)
                .and_then(|a| a.split([',', ' ']).next())
                .and_then(|a| a.parse().ok())
                .unwrap_or(1);
            Some(Member { name, attributes, ty: &body[..end], init, align, writable })
        })()
        .ok_or_else(|| format!("a variable in section {section} is in a form the projection does not read: {line}"))?;
        members.entry(section).or_default().push(parsed);
    }
    // Weak bounds of a section nothing is in stay undefined, which reads
    // as an empty section.
    sections.retain(|s| members.contains_key(s) || !weak.contains(s));
    let mut out = String::with_capacity(ir.len() + 4096);
    let mut defined = Vec::new();
    for line in ir.split_inclusive('\n') {
        let text = line.trim_end_matches('\n');
        if bound(text).is_some_and(|(s, _)| sections.contains(s)) {
            continue;
        }
        let in_section = section_of(text).is_some_and(|(_, s)| sections.contains(s));
        if !in_section {
            out.push_str(line);
        }
    }
    let empty = Vec::new();
    for section in &sections {
        let fields = members.get(section).unwrap_or(&empty);
        let whole = format!("nxm_bounds_{section}");
        let types: Vec<&str> = fields.iter().map(|m| m.ty).collect();
        let ty = if types.is_empty() { "{}".to_string() } else { format!("{{ {} }}", types.join(", ")) };
        let init = if fields.is_empty() {
            "zeroinitializer".to_string()
        } else {
            format!("{{ {} }}", fields.iter().map(|m| format!("{} {}", m.ty, m.init)).collect::<Vec<_>>().join(", "))
        };
        let kind = if fields.iter().any(|m| m.writable) { "global" } else { "constant" };
        let align = fields.iter().map(|m| m.align).max().unwrap_or(1);
        out.push_str(&format!("@{whole} = internal {kind} {ty} {init}, align {align}\n"));
        for (i, m) in fields.iter().enumerate() {
            out.push_str(&format!(
                "@{} = {}alias {}, getelementptr inbounds ({ty}, ptr @{whole}, i32 0, i32 {i})\n",
                m.name, m.attributes, m.ty
            ));
        }
        out.push_str(&format!("@__start_{section} = internal alias i8, ptr @{whole}\n"));
        out.push_str(&format!("@__stop_{section} = internal alias i8, getelementptr ({ty}, ptr @{whole}, i32 1)\n"));
        defined.extend([whole, format!("__start_{section}"), format!("__stop_{section}")]);
    }
    Ok((out, defined))
}

/// Replace `@llvm.global_ctors` and `@llvm.global_dtors` by `@nxm_ctors`
/// and `@nxm_dtors` with their lengths, which start.c declares.
pub fn constructors(ir: &str) -> Result<String, String> {
    constructors_as(ir, "internal")
}

/// The same with the arrays given another linkage: `hidden` for a module
/// whose constructors another module of the image runs.
pub fn constructors_as(ir: &str, linkage: &str) -> Result<String, String> {
    const LISTS: [(&str, &str); 2] = [("@llvm.global_ctors", "nxm_ctors"), ("@llvm.global_dtors", "nxm_dtors")];
    let mut out = String::with_capacity(ir.len() + 512);
    let mut counts: [Option<u64>; 2] = [None, None];
    'lines: for line in ir.split_inclusive('\n') {
        for (_, name) in LISTS {
            if line.starts_with(&format!("@{name} = external")) || line.starts_with(&format!("@{name}_count = external")) {
                continue 'lines;
            }
        }
        for (which, (llvm, name)) in LISTS.iter().enumerate() {
            let Some(rest) = line.strip_prefix(&format!("{llvm} = appending global [")) else { continue };
            let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
            let n: u64 = digits.parse().map_err(|_| format!("cannot read {llvm}"))?;
            if !rest[digits.len()..].starts_with(" x { i32, ptr, ptr }]") {
                return Err(format!("{llvm} has an unexpected element type"));
            }
            counts[which] = Some(n);
            out.push_str(&format!("@{name} = {linkage} constant ["));
            out.push_str(rest);
            continue 'lines;
        }
        out.push_str(line);
    }
    for (which, (_, name)) in LISTS.iter().enumerate() {
        if counts[which].is_none() {
            out.push_str(&format!("@{name} = {linkage} constant [0 x {{ i32, ptr, ptr }}] zeroinitializer\n"));
        }
        out.push_str(&format!("@{name}_count = {linkage} constant i64 {}\n", counts[which].unwrap_or(0)));
    }
    Ok(out)
}

/// Floating-point intrinsics that the code generator turns back into calls
/// to the C library by its plain names (`ceil`), which inside the kernel's
/// link nobody defines: the program's own `ceil` has been renamed and is
/// dropped as unused. Call the program's function while it still has its
/// name. Each is listed without the type suffix the name takes.
/// sqrt is not among them: it is an instruction on every x86-64.
const LIBM: [&str; 19] = [
    "ceil", "floor", "trunc", "rint", "nearbyint", "round", "roundeven", "log", "log2", "log10",
    "exp", "exp2", "pow", "sin", "cos", "tan", "fma", "ldexp", "fmod",
];

pub fn libcalls(ir: &str, defined: &HashSet<Vec<u8>>) -> Result<String, String> {
    let mut out = String::with_capacity(ir.len());
    for line in ir.split_inclusive('\n') {
        if line.starts_with("declare") || !line.contains("@llvm.") {
            out.push_str(line);
            continue;
        }
        let mut line = line.to_string();
        for name in LIBM {
            for (ty, suffix) in [("f32", "f"), ("f64", ""), ("f80", "l")] {
                let intrinsic = format!("@llvm.{name}.{ty}(");
                if !line.contains(&intrinsic) {
                    continue;
                }
                let function = format!("{name}{suffix}");
                // Not in the module: a static link takes a C library member
                // only for a name something asks for, and an intrinsic asks
                // for none. The call the code generator makes then finds
                // the image's shared copy (source/runtime.sh).
                if !defined.contains(function.as_bytes()) {
                    continue;
                }
                line = line.replace(&intrinsic, &format!("@{function}("));
            }
        }
        out.push_str(&line);
    }
    Ok(out)
}

/// The registers of the x86-64 system-call convention, in the order of
/// nxm_sys()'s arguments.
const SYSCALL_REGISTERS: [&str; 7] = ["{ax}", "{di}", "{si}", "{dx}", "{r10}", "{r8}", "{r9}"];

/// Turn inline `syscall` instructions into calls to nxm_sys(), which the
/// kernel defines to be inlined. Only the shape every C library uses is
/// taken: result in rax, arguments in the convention's registers in order.
/// Anything else stays an instruction, which still works: it traps into the
/// kernel the ordinary way. Returns the text and how many were rewritten.
pub fn syscalls(ir: &str) -> (String, usize) {
    const ASM: &str = "asm sideeffect \"syscall\", \"";
    const DECLARATION: &str = "declare i64 @nxm_sys(i64, i64, i64, i64, i64, i64, i64)\n";
    let mut out = String::with_capacity(ir.len());
    let mut count = 0;
    let mut declared = false;
    for line in ir.split_inclusive('\n') {
        declared |= line.starts_with("declare") && line.contains("@nxm_sys(");
        let rewritten = (|| {
            let at = line.find(ASM)?;
            let constraints_at = at + ASM.len();
            let constraints_len = line[constraints_at..].find('"')?;
            let constraints = &line[constraints_at..constraints_at + constraints_len];
            let mut inputs = 0;
            for (i, c) in constraints.split(',').enumerate() {
                match (i, c) {
                    (0, "={ax}") => {}
                    (_, c) if c.starts_with('~') => {}
                    (i, c) if SYSCALL_REGISTERS.get(i - 1) == Some(&c) && i - 1 == inputs => inputs += 1,
                    _ => return None,
                }
            }
            let open = constraints_at + constraints_len + 1;
            if inputs == 0 || line.as_bytes().get(open) != Some(&b'(') {
                return None;
            }
            let mut depth = 0;
            let close = open
                + line[open..].bytes().position(|b| {
                    match b {
                        b'(' => depth += 1,
                        b')' => depth -= 1,
                        _ => {}
                    }
                    depth == 0
                })?;
            let mut new = String::with_capacity(line.len() + 64);
            new.push_str(&line[..at]);
            new.push_str("@nxm_sys");
            new.push_str(&line[open..close]);
            for _ in inputs..SYSCALL_REGISTERS.len() {
                new.push_str(", i64 0");
            }
            new.push_str(&line[close..]);
            Some(new)
        })();
        match rewritten {
            Some(new) => {
                count += 1;
                out.push_str(&new);
            }
            // A crash in the C library is `hlt`, which in ring 0 would only
            // wait for an interrupt.
            None => out.push_str(&line.replace("asm sideeffect \"hlt\", \"", "asm sideeffect \"ud2\", \"")),
        }
    }
    if count > 0 && !declared {
        out.push_str(DECLARATION);
    }
    (out, count)
}

/// A call site's own kernel entry, by name: `nxm_s<number>` and then, for
/// each of the six arguments, `_d` where the value is only known at run time
/// and `_c<hex>` where the site passes that constant. The name is all the
/// kernel's side needs to generate the entry (programs.rs).
pub fn parse_site(name: &str) -> Option<(u64, [Option<u64>; 6])> {
    let rest = name.strip_prefix("nxm_s")?;
    let mut parts = rest.split('_');
    let number = parts.next()?.parse().ok()?;
    let mut args = [None; 6];
    for slot in &mut args {
        let part = parts.next()?;
        *slot = match part.split_at_checked(1)? {
            ("d", "") => None,
            ("c", hex) => Some(u64::from_str_radix(hex, 16).ok()?),
            _ => return None,
        };
    }
    parts.next().is_none().then_some((number, args))
}

/// Calls to nxm_sys() whose number and at least one argument the call
/// takes are literal constants go to an entry of their own, named after the
/// constants (parse_site). The kernel generates that entry with the
/// constants compiled into a private copy of the handler. `arity` says how
/// many arguments each call takes: a constant in a position the call does
/// not read (the zeros a C library pads with) specializes nothing. The
/// arguments stay in the call; the entry ignores the ones it has as
/// constants. Returns the text and the entries it names.
pub fn sites(ir: &str, arity: &HashMap<u64, u32>) -> (String, BTreeSet<String>) {
    const CALL: &str = " @nxm_sys(";
    let mut out = String::with_capacity(ir.len());
    let mut names = BTreeSet::new();
    for line in ir.split_inclusive('\n') {
        let rewritten = (|| {
            if line.starts_with("declare") {
                return None;
            }
            let at = line.find(CALL)?;
            let open = at + CALL.len() - 1;
            let mut depth = 0;
            let mut args = Vec::new();
            let mut start = open + 1;
            let mut close = None;
            for (i, b) in line.bytes().enumerate().skip(open) {
                match b {
                    b'(' => depth += 1,
                    b')' => {
                        depth -= 1;
                        if depth == 0 {
                            args.push(line[start..i].trim());
                            close = Some(i);
                            break;
                        }
                    }
                    b',' if depth == 1 => {
                        args.push(line[start..i].trim());
                        start = i + 1;
                    }
                    _ => {}
                }
            }
            let close = close?;
            if args.len() != 7 {
                return None;
            }
            let literal = |a: &str| -> Option<i64> { a.strip_prefix("i64 ")?.parse().ok() };
            let number = u64::try_from(literal(args[0])?).ok()?;
            let count = *arity.get(&number)? as usize;
            let mut name = format!("nxm_s{number}");
            let mut any = false;
            for (i, a) in args[1..].iter().enumerate() {
                match literal(a).filter(|_| i < count) {
                    Some(v) => {
                        any = true;
                        name.push_str(&format!("_c{:x}", v as u64));
                    }
                    None => name.push_str("_d"),
                }
            }
            if !any {
                return None;
            }
            let new = format!("{} @{name}({}{}", &line[..at], args[1..].join(", "), &line[close..]);
            names.insert(name);
            Some(new)
        })();
        match rewritten {
            Some(new) => out.push_str(&new),
            None => out.push_str(line),
        }
    }
    for name in &names {
        out.push_str(&format!("declare i64 @{name}(i64, i64, i64, i64, i64, i64)\n"));
    }
    (out, names)
}

/// `nixamura ir-sites --table <syscalls.tsv> --list <file>`: stdin to
/// stdout, and the entries named, one a line, to the list.
pub fn sites_main(args: &[String]) -> Result<(), String> {
    let [t, table, l, list] = args else {
        return Err("usage: nixamura ir-sites --table <syscalls.tsv> --list <file> < module.ll".into());
    };
    if t != "--table" || l != "--list" {
        return Err("usage: nixamura ir-sites --table <syscalls.tsv> --list <file> < module.ll".into());
    }
    let text = std::fs::read_to_string(table).map_err(|e| format!("{table}: {e}"))?;
    let mut arity = HashMap::new();
    for line in text.lines() {
        let mut f = line.split('\t');
        if let (Some(Ok(nr)), Some(Ok(count))) = (f.next().map(str::parse::<u64>), f.next().map(str::parse::<u32>)) {
            arity.insert(nr, count);
        }
    }
    if arity.is_empty() {
        return Err(format!("{table}: no system calls"));
    }
    let mut ir = String::new();
    std::io::stdin().read_to_string(&mut ir).map_err(|e| e.to_string())?;
    let (out, names) = sites(&ir, &arity);
    eprintln!("ir-sites: {} call-site entries", names.len());
    let listed: String = names.iter().map(|n| format!("{n}\n")).collect();
    std::fs::write(list, listed).map_err(|e| format!("{list}: {e}"))?;
    std::io::stdout().write_all(out.as_bytes()).map_err(|e| e.to_string())
}

/// Writable data goes to the sections the kernel copies per address space.
/// clang's `#pragma clang section` records exactly these attributes; here
/// they are put on every writable global of a module that was compiled
/// without the pragma.
pub fn place_data(ir: &str) -> Result<String, String> {
    const ATTRIBUTES: &str = "\"bss-section\"=\".nxm_pbss\" \"data-section\"=\".nxm_pdata\"";
    let mut groups: Vec<(u64, bool)> = Vec::new();
    for line in ir.lines() {
        if let Some(rest) = line.strip_prefix("attributes #") {
            let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
            if let Ok(n) = digits.parse() {
                groups.push((n, rest.contains("\"data-section\"=\".nxm_pdata\"")));
            }
        }
    }
    let ours = groups.iter().map(|g| g.0 + 1).max().unwrap_or(0);
    let mut used = false;
    let mut out = String::with_capacity(ir.len() + 4096);
    for line in ir.split_inclusive('\n') {
        let writable = (|| -> Result<bool, String> {
            if !line.starts_with('@') || line.starts_with("@llvm.") {
                return Ok(false);
            }
            let name_end = if line.as_bytes().get(1) == Some(&b'"') {
                2 + line[2..].find('"').ok_or("unterminated name")? + 1
            } else {
                line.find(' ').unwrap_or(line.len())
            };
            let name = &line[..name_end];
            let Some(rest) = line[name_end..].strip_prefix(" = ") else { return Ok(false) };
            let mut thread_local = false;
            for word in rest.split(' ') {
                match word {
                    "external" | "extern_weak" | "constant" | "alias" => return Ok(false),
                    "ifunc" => return Err(format!("{name} is an ifunc, which needs a dynamic linker")),
                    // A thread-local variable is not placed: it goes to the
                    // image's one thread-local segment, which the C library
                    // copies for each thread.
                    "global" => return Ok(!thread_local),
                    w if w.starts_with("thread_local") => thread_local = true,
                    w if w.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"_()".contains(&b)) => {}
                    _ => return Ok(false),
                }
            }
            Ok(false)
        })()?;
        if !writable {
            out.push_str(line);
            continue;
        }
        let body = line.trim_end_matches('\n');
        // An attribute group, if any, is the last thing on the line.
        let existing = body.rsplit_once(" #").and_then(|(_, n)| n.parse::<u64>().ok());
        match existing {
            Some(n) if groups.iter().any(|g| *g == (n, true)) => out.push_str(line),
            Some(_) => {
                return Err(format!(
                    "{} already has attributes; cannot place it",
                    body.split(' ').next().unwrap_or("")
                ))
            }
            None => {
                used = true;
                out.push_str(body);
                out.push_str(&format!(" #{ours}\n"));
            }
        }
    }
    if used {
        out.push_str(&format!("attributes #{ours} = {{ {ATTRIBUTES} }}\n"));
    }
    Ok(out)
}

/// The text of a line of module-level assembly, without the indentation
/// the source gave it.
fn module_asm(line: &str) -> Option<&str> {
    let mut text = line.strip_prefix("module asm \"")?.strip_suffix('"')?;
    loop {
        let trimmed = text.trim_start();
        match trimmed.strip_prefix("\\09") {
            Some(rest) => text = rest,
            None => return Some(trimmed),
        }
    }
}

/// The default versions a module declares: (name, the function behind it).
pub fn default_versions(ir: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for line in ir.lines() {
        let Some(rest) = module_asm(line).and_then(|text| text.strip_prefix(".symver ")) else { continue };
        let Some((implementation, versioned)) = rest.split_once(',') else { continue };
        if let Some((name, _)) = versioned.trim().split_once("@@") {
            out.push((name.to_string(), implementation.trim().to_string()));
        }
    }
    out
}

/// The names a module defines, each with what it is: `func`, `glob` or
/// `alias`.
pub fn definitions(ir: &str) -> HashMap<Vec<u8>, &'static str> {
    let mut out = HashMap::new();
    for line in ir.lines() {
        let (at, kind) = if line.starts_with("define ") {
            (line.find(" @").map(|i| i + 1), "func")
        } else if line.starts_with('@') && !line.contains(" = external ") && !line.contains(" = extern_weak ") {
            let alias = line.split(" = ").nth(1).is_some_and(|rest| {
                rest.split(' ').take_while(|w| *w != "global" && *w != "constant").any(|w| w == "alias" || w == "ifunc")
            });
            (Some(0), if alias { "alias" } else { "glob" })
        } else {
            (None, "")
        };
        let Some(at) = at else { continue };
        let rest = &line[at + 1..];
        let name = match rest.strip_prefix('"') {
            Some(quoted) => quoted.split('"').next().unwrap_or(""),
            None => &rest[..rest.bytes().position(|b| !ident_byte(b)).unwrap_or(rest.len())],
        };
        if !name.is_empty() {
            out.insert(name.as_bytes().to_vec(), kind);
        }
    }
    out
}

/// The names a module defines.
pub fn defined_names(ir: &str) -> HashSet<Vec<u8>> {
    definitions(ir).into_keys().collect()
}

/// What stands for a file of the closure at run time: its constructors and
/// destructors, and whether they have run in this process. The program's
/// start code runs them for the files the program is linked against, and
/// dlopen for the ones it opens (userland/start.c, userland/dl.c).
fn unit_descriptor(ir: &str) -> String {
    let mut out = String::with_capacity(ir.len() + 256);
    out.push_str(ir);
    out.push_str("@nxm_unit_state = internal global i32 0\n");
    out.push_str(
        "@nxm_unit = hidden constant { ptr, ptr, ptr, ptr, ptr } { ptr @nxm_ctors, ptr @nxm_dtors, ptr @nxm_ctors_count, ptr @nxm_dtors_count, ptr @nxm_unit_state }\n",
    );
    out
}

/// What dlsym reads for a shared object: its path and the address of each
/// name it exports. A name that is the default version of a function is
/// that function (symbol_versions takes the name itself away).
fn dl_descriptor(ir: &str, path: &str, exports: &[String]) -> String {
    let versions: HashMap<String, String> = default_versions(ir).into_iter().collect();
    let c_string = |text: &str| {
        let mut out = String::new();
        for b in text.bytes() {
            if b.is_ascii_alphanumeric() || b"_./-+ ".contains(&b) {
                out.push(b as char);
            } else {
                out.push_str(&format!("\\{b:02X}"));
            }
        }
        (format!("c\"{out}\\00\""), text.len() + 1)
    };
    let mut known: HashSet<&str> = HashSet::new();
    for line in ir.lines() {
        let at = if line.starts_with("define ") || line.starts_with("declare ") {
            line.find(" @").map(|i| i + 1)
        } else if line.starts_with('@') {
            Some(0)
        } else {
            None
        };
        let Some(at) = at else { continue };
        let rest = &line[at + 1..];
        let name = match rest.strip_prefix('"') {
            Some(quoted) => quoted.split('"').next().unwrap_or(""),
            None => &rest[..rest.bytes().position(|b| !ident_byte(b)).unwrap_or(rest.len())],
        };
        known.insert(name);
    }
    let mut out = String::with_capacity(ir.len() + exports.len() * 160);
    out.push_str(ir);
    let mut rows = Vec::new();
    for (i, exported) in exports.iter().enumerate() {
        let name = versions.get(exported).unwrap_or(exported);
        if !known.contains(name.as_str()) {
            // Defined in the object's machine code.
            out.push_str(&format!("@\"{name}\" = external global i8\n"));
        }
        let (text, len) = c_string(exported);
        out.push_str(&format!("@nxm_dl_name_{i} = internal constant [{len} x i8] {text}\n"));
        rows.push(format!("{{ ptr, ptr }} {{ ptr @nxm_dl_name_{i}, ptr @\"{name}\" }}"));
    }
    let (text, len) = c_string(path);
    out.push_str(&format!("@nxm_dl_path = internal constant [{len} x i8] {text}\n"));
    out.push_str(&format!(
        "@nxm_dl_syms = internal constant [{} x {{ ptr, ptr }}] [{}]\n",
        rows.len(),
        rows.join(", ")
    ));
    out.push_str(&format!(
        "@nxm_dl = hidden constant {{ ptr, ptr, i64 }} {{ ptr @nxm_dl_path, ptr @nxm_dl_syms, i64 {} }}\n",
        rows.len()
    ));
    out
}

/// Symbol versions are a contract with the dynamic loader. A library gives
/// an old name to one of its functions with `.symver impl, name@VERSION`,
/// for programs linked long ago; a program linked today never binds to it,
/// so in a module where every reference is already resolved the directive
/// only names a function this tool is about to rename. Those are dropped.
/// A default version (`@@`) defines the name programs do bind to: every
/// reference to that name becomes a reference to the function, and the
/// name's declaration goes.
///
/// The implementation behind an old version is often not a function of its
/// own but a second name for the current one, given in assembly as well
/// (elfutils: `.globl _compat.V.f`, `_compat.V.f = _new.f`, `.symver
/// _compat.V.f, f@V`). With the directive gone nothing uses that name, and
/// its two lines go too: they would otherwise refer, from assembly that no
/// rename reaches, to a function that is about to be renamed.
pub fn symbol_versions(ir: &str) -> Result<String, String> {
    let asm = module_asm;
    // name -> the function that is its default version.
    let mut defaults: Vec<(String, String)> = Vec::new();
    // Implementations of old versions.
    let mut old: HashSet<&str> = HashSet::new();
    for line in ir.lines() {
        let Some(rest) = asm(line).and_then(|text| text.strip_prefix(".symver ")) else { continue };
        let Some((implementation, versioned)) = rest.split_once(',') else {
            return Err(format!("a symbol version that was not understood: {line}"));
        };
        match versioned.trim().split_once("@@") {
            Some((name, _)) => defaults.push((name.to_string(), implementation.trim().to_string())),
            None => {
                old.insert(implementation.trim());
            }
        }
    }
    // A name that is the default version of something is never dropped.
    for (_, implementation) in &defaults {
        old.remove(implementation.as_str());
    }
    // What a line of assembly defines or exports, if it is one of the two
    // forms above.
    let alias_of = |text: &str| -> Option<String> {
        if let Some(name) = text.strip_prefix(".globl ") {
            return Some(name.trim().to_string());
        }
        let (name, value) = text.split_once('=')?;
        let name = name.trim();
        let plain = |s: &str| !s.is_empty() && s.bytes().all(|b| ident_byte(b));
        (plain(name) && plain(value.trim())).then(|| name.to_string())
    };
    let is_named = |line: &str, name: &str| {
        line.find('@').is_some_and(|at| {
            let rest = &line[at + 1..];
            rest.strip_prefix(name).is_some_and(|after| !after.bytes().next().is_some_and(ident_byte))
        })
    };
    for (name, implementation) in &defaults {
        for line in ir.lines() {
            let defines = (line.starts_with("define ") && is_named(line, name))
                || (line.starts_with('@') && is_named(line, name) && !line.contains(" = external ") && !line.contains(" = extern_weak "));
            if defines {
                return Err(format!("{name} is defined, and is also the default version of {implementation}"));
            }
        }
    }
    let mut out = String::with_capacity(ir.len());
    for line in ir.split_inclusive('\n') {
        if let Some(text) = asm(line.trim_end_matches('\n')) {
            if text.starts_with(".symver ") {
                continue;
            }
            if alias_of(text).is_some_and(|name| old.contains(name.as_str())) {
                continue;
            }
        }
        // The declaration of a name that is now another function's.
        let declares = line.starts_with("declare ") || (line.starts_with('@') && line.contains(" = external "));
        if declares && defaults.iter().any(|(name, _)| is_named(line, name)) {
            continue;
        }
        if defaults.is_empty() {
            out.push_str(line);
            continue;
        }
        let mut rest = line;
        let mut quoted = false;
        while let Some(at) = rest.find(|c| c == '@' || c == '"') {
            out.push_str(&rest[..at]);
            rest = &rest[at..];
            if rest.starts_with('"') {
                quoted = !quoted;
                out.push('"');
                rest = &rest[1..];
                continue;
            }
            let len = rest[1..].bytes().take_while(|&b| ident_byte(b)).count();
            let name = &rest[1..1 + len];
            match defaults.iter().find(|(n, _)| !quoted && n == name) {
                Some((_, implementation)) => {
                    out.push('@');
                    out.push_str(implementation);
                }
                None => out.push_str(&rest[..1 + len]),
            }
            rest = &rest[1 + len..];
        }
        out.push_str(rest);
    }
    Ok(out)
}

/// A weak reference to a name that nothing in the program defines is null,
/// as it is in a static link. The module still asks for the name, though,
/// and in the kernel's link that either finds an unrelated symbol or, since
/// the compiler loads the address of a possibly missing symbol from a table,
/// needs a table the kernel does not have. Such references become null here.
pub fn weak_undefined(ir: &str, defined: &HashSet<Vec<u8>>) -> String {
    fn name_at(text: &str) -> Option<&str> {
        let rest = text.strip_prefix('@')?;
        if let Some(quoted) = rest.strip_prefix('"') {
            return quoted.find('"').map(|end| &text[..end + 3]);
        }
        let end = rest.bytes().position(|b| !ident_byte(b)).unwrap_or(rest.len());
        (end > 0).then(|| &text[..end + 1])
    }
    let mut missing: HashSet<&str> = HashSet::new();
    for line in ir.lines() {
        let name = if line.starts_with('@') && line.contains(" = extern_weak ") {
            name_at(line)
        } else if line.starts_with("declare extern_weak ") {
            line.find('@').and_then(|at| name_at(&line[at..]))
        } else {
            None
        };
        if let Some(name) = name {
            let bare = name[1..].trim_matches('"');
            if !defined.contains(bare.as_bytes()) {
                missing.insert(name);
            }
        }
    }
    if missing.is_empty() {
        return ir.to_string();
    }
    let mut out = String::with_capacity(ir.len());
    for line in ir.split_inclusive('\n') {
        let declares = (line.starts_with('@') && line.contains(" = extern_weak "))
            || line.starts_with("declare extern_weak ");
        if declares && line.find('@').and_then(|at| name_at(&line[at..])).is_some_and(|n| missing.contains(n)) {
            continue;
        }
        let mut rest = line;
        let mut quoted = false;
        while let Some(at) = rest.find(|c| c == '@' || c == '"') {
            out.push_str(&rest[..at]);
            rest = &rest[at..];
            if rest.starts_with('"') {
                quoted = !quoted;
                out.push('"');
                rest = &rest[1..];
                continue;
            }
            match name_at(rest) {
                Some(name) if !quoted && missing.contains(name) => {
                    out.push_str("null");
                    rest = &rest[name.len()..];
                }
                Some(name) if !quoted => {
                    out.push_str(name);
                    rest = &rest[name.len()..];
                }
                _ => {
                    out.push('@');
                    rest = &rest[1..];
                }
            }
        }
        out.push_str(rest);
    }
    out
}

/// A function that passes one of its own parameters on as the system call
/// number is a forwarder: musl has a few (`__syscall_cp`, and behind it the
/// function that stands in for the cancellable call when nothing cancels
/// threads), and every blocking call goes through them. Left as calls, the
/// number is not a constant where `nxm_sys()` is, and the kernel entry is
/// found by table at run time. They are marked to be inlined into each
/// caller, where the number is known; a call through an internal alias is
/// sent to the function itself so that the inliner sees it.
pub fn forwarders(ir: &str) -> String {
    use std::collections::HashMap;
    fn callee_and_first(line: &str) -> Option<(&str, &str)> {
        // `... call <ty> @NAME(<ty> [noundef] %ARG, ...`
        let call = line.find(" call ").or_else(|| line.strip_prefix("call ").map(|_| 0))?;
        let at = call + line[call..].find(" @")? + 2;
        let open = at + line[at..].find('(')?;
        let name = &line[at..open];
        if name.is_empty() || !name.bytes().all(ident_byte) {
            return None;
        }
        let first = line[open + 1..].split(',').next()?.trim_end_matches(')');
        let arg = first.rsplit(' ').next()?;
        arg.starts_with('%').then_some((name, arg))
    }
    struct Function<'a> {
        params: Vec<String>,
        calls: Vec<(&'a str, &'a str)>,
        blocked: bool,
    }
    let mut aliases: HashMap<&str, &str> = HashMap::new();
    let mut blocked_groups: HashSet<&str> = HashSet::new();
    let mut functions: HashMap<&str, Function> = HashMap::new();
    let mut current: Option<&str> = None;
    // Attribute groups come after the functions that name them.
    for line in ir.lines() {
        if let Some((group, body)) = line.strip_prefix("attributes ").and_then(|rest| rest.split_once(" = ")) {
            if [" noinline ", " optnone ", " naked "].iter().any(|a| body.contains(a)) {
                blocked_groups.insert(group);
            }
        }
    }
    for line in ir.lines() {
        if let Some(rest) = line.strip_prefix('@') {
            if let Some((name, value)) = rest.split_once(" = ") {
                if value.contains(" alias ") && value.starts_with("internal ") {
                    if let Some(target) = value.rsplit(" @").next() {
                        aliases.insert(name, target.trim());
                    }
                }
            }
        } else if line.starts_with("define ") {
            let Some(at) = line.find(" @") else { continue };
            let Some(open) = line[at..].find('(').map(|i| at + i) else { continue };
            let name = &line[at + 2..open];
            let mut depth = 0usize;
            let mut close = None;
            for (i, c) in line[open..].char_indices() {
                match c {
                    '(' => depth += 1,
                    ')' => {
                        depth -= 1;
                        if depth == 0 {
                            close = Some(open + i);
                            break;
                        }
                    }
                    _ => {}
                }
            }
            let Some(close) = close else { continue };
            let list = &line[open + 1..close];
            let mut params = Vec::new();
            if !list.trim().is_empty() {
                let mut depth = 0usize;
                let mut start = 0;
                let mut pieces = Vec::new();
                for (i, c) in list.char_indices() {
                    match c {
                        '(' | '[' | '{' | '<' => depth += 1,
                        ')' | ']' | '}' | '>' => depth = depth.saturating_sub(1),
                        ',' if depth == 0 => {
                            pieces.push(&list[start..i]);
                            start = i + 1;
                        }
                        _ => {}
                    }
                }
                pieces.push(&list[start..]);
                for (n, piece) in pieces.iter().enumerate() {
                    match piece.trim().rsplit(' ').next() {
                        Some(named) if named.starts_with('%') => params.push(named.to_string()),
                        _ => params.push(format!("%{n}")),
                    }
                }
            }
            let tail = &line[close..];
            let blocked = list.contains("...")
                || tail.split(' ').any(|w| w.starts_with('#') && blocked_groups.contains(w))
                || [" noinline", " optnone", " naked"].iter().any(|a| tail.contains(a));
            functions.insert(name, Function { params, calls: Vec::new(), blocked });
            current = Some(name);
        } else if line == "}" {
            current = None;
        } else if let (Some(name), Some(call)) = (current, callee_and_first(line)) {
            if let Some(function) = functions.get_mut(name) {
                function.calls.push(call);
            }
        }
    }
    let resolve = |name: &'_ str| -> String {
        let mut name = name.to_string();
        for _ in 0..8 {
            match aliases.get(name.as_str()) {
                Some(target) => name = target.to_string(),
                None => break,
            }
        }
        name
    };
    let mut forward: HashSet<String> = HashSet::new();
    forward.insert("nxm_sys".to_string());
    loop {
        let mut grew = false;
        for (name, function) in &functions {
            if function.blocked || forward.contains(*name) {
                continue;
            }
            if function.calls.iter().any(|(callee, arg)| {
                forward.contains(&resolve(callee)) && function.params.iter().any(|p| p == arg)
            }) {
                forward.insert(name.to_string());
                grew = true;
            }
        }
        if !grew {
            break;
        }
    }
    forward.remove("nxm_sys");
    if forward.is_empty() {
        return ir.to_string();
    }
    let mut out = String::with_capacity(ir.len() + 64);
    for line in ir.split_inclusive('\n') {
        if line.starts_with("define ") {
            let name = line.find(" @").and_then(|at| line[at + 2..].find('(').map(|open| &line[at + 2..at + 2 + open]));
            if name.is_some_and(|n| forward.contains(n)) && !line.contains(" alwaysinline") {
                if let Some(brace) = line.rfind(" {") {
                    // Function attributes go before any metadata attachment.
                    let cut = line[..brace].find(" !").unwrap_or(brace);
                    out.push_str(&line[..cut]);
                    out.push_str(" alwaysinline");
                    out.push_str(&line[cut..]);
                    continue;
                }
            }
            out.push_str(line);
        } else if let Some((callee, _)) = callee_and_first(line) {
            let target = resolve(callee);
            if target != callee && forward.contains(&target) {
                out.push_str(&line.replacen(&format!(" @{callee}("), &format!(" @{target}("), 1));
            } else {
                out.push_str(line);
            }
        } else {
            out.push_str(line);
        }
    }
    out
}

/// Stack protectors are compiled out. The check they add compares a value
/// on the stack with one in the thread's control block, found through a
/// segment register that the kernel's code model takes to be the kernel's
/// own; and a failed check calls `__stack_chk_fail` by its plain name.
/// This is one of the protections a ring-0 image states it gives up.
pub fn no_stack_protector(ir: &str) -> String {
    let mut out = String::with_capacity(ir.len());
    for line in ir.split_inclusive('\n') {
        if line.starts_with("attributes #") || line.starts_with("define ") {
            let mut line = line.to_string();
            for attribute in [" sspstrong ", " sspreq ", " ssp "] {
                while line.contains(attribute) {
                    line = line.replace(attribute, " ");
                }
            }
            out.push_str(&line);
        } else {
            out.push_str(line);
        }
    }
    out
}

/// A package may ask for retpolines (OpenSSH's configure does, where the
/// compiler has them). The compiler then emits its thunks next to the
/// program's code, in the kernel's text, where the kernel's own check of
/// its code (objtool) refuses them; the kernel brings its own thunks and
/// decides at boot whether to use them. The programs' indirect calls are
/// compiled as plain ones: a speculation mitigation a ring-0 image gives
/// up along with the boundary it guarded.
pub fn no_retpolines(ir: &str) -> String {
    const FEATURES: [&str; 3] = ["+retpoline-indirect-calls", "+retpoline-indirect-branches", "+retpoline-external-thunk"];
    let mut out = String::with_capacity(ir.len());
    for line in ir.split_inclusive('\n') {
        if (line.starts_with("attributes #") || line.starts_with("define ")) && line.contains("+retpoline-") {
            let mut line = line.to_string();
            for feature in FEATURES {
                line = line.replace(&format!("{feature},"), "").replace(&format!(",{feature}"), "").replace(feature, "");
            }
            out.push_str(&line);
        } else {
            out.push_str(line);
        }
    }
    out
}

/// The optimizer turns a loop that measures a wide string into a call to
/// `wcslen`, by that plain name, which nothing in the image defines: each
/// copy of the C library has its own under its prefix. It takes the width
/// of a wide character from the module's flag, which says two bytes here
/// (see the wchar_t flag above), so the loops it finds are over 16-bit
/// strings. The kernel's own code is built with this substitution off; so
/// is the programs', through every attribute group.
pub fn no_wide_strlen(ir: &str) -> String {
    let mut out = String::with_capacity(ir.len());
    for line in ir.split_inclusive('\n') {
        match line.strip_prefix("attributes #").and_then(|rest| rest.split_once(" = { ")) {
            Some((n, rest)) if !rest.contains("\"no-builtin-wcslen\"") => {
                out.push_str(&format!("attributes #{n} = {{ \"no-builtin-wcslen\" {rest}"));
            }
            _ => out.push_str(line),
        }
    }
    out
}

/// The kernel keeps its stack aligned to 8 bytes, and in its link that is
/// how every function is compiled, a program's included. That is sound
/// where everything a program calls is compiled the same way. On glibc it
/// is not: the C library is machine code that GCC compiled for the usual
/// 16 bytes, and it stores to its stack with instructions that fault on
/// anything less (redis ended in `__pthread_attr_copy`). So there every
/// function of a program aligns its own frame to 16 bytes, which also
/// aligns the calls it makes. The attribute is added to every attribute
/// group; a function with no group at all is not covered.
pub fn stack16(ir: &str) -> String {
    let mut out = String::with_capacity(ir.len());
    for line in ir.split_inclusive('\n') {
        match line.strip_prefix("attributes #").and_then(|rest| rest.split_once(" = { ")) {
            Some((n, rest)) if !rest.contains("alignstack") => {
                out.push_str(&format!("attributes #{n} = {{ alignstack=16 {rest}"));
            }
            _ => out.push_str(line),
        }
    }
    out
}

/// A module compiled as position-independent code says so in its flags, and
/// in the kernel's relocatable link the flags decide how everything in the
/// link is compiled. The program is at a fixed address like the rest.
pub fn fixed_address(ir: &str) -> String {
    let mut out = ir.to_string();
    for level in ["PIC Level", "PIE Level"] {
        for n in 1..=2 {
            out = out.replace(&format!("!\"{level}\", i32 {n}}}"), &format!("!\"{level}\", i32 0}}"));
        }
    }
    out
}

/// `nixamura ir-program prepare [--unit] [--dl-path <path> --dl-exports <file>]
///     [--aliases <file>] [--labels <file>] [--kinds <file>] < in.ll > out.ll`
///
/// One file's module (an executable's or a shared library's, as its own
/// link left it), made fit for the kernel's link in every respect but its
/// names. `--unit` adds the descriptor of its constructors (`nxm_unit`),
/// `--dl-path` the table dlsym reads (`nxm_dl`) for the names listed.
/// `--aliases` gets a line `<name> <function>` for each default symbol
/// version, `--labels` the labels its inline assembly defines, `--kinds` a
/// line `<name> func|glob|alias` for each definition.
///
/// `nixamura ir-program bind --map <file> --prefix <prefix> < in.ll > out.ll`
///
/// The names. The map has a line `<name> <new name>` for each name the
/// module defines and each it takes from another module of the image, and
/// `<name> 0` for a weak reference nothing satisfies, which becomes null.
/// Labels in inline assembly get the prefix, and `--labels` lists them.
/// `--undefine` names a file of lines `<kind> <name>`: definitions of the
/// module that another module's take the place of (undefine()).
pub fn main(args: &[String]) -> Result<(), String> {
    let usage = "usage: nixamura ir-program prepare [--unit] [--dl-path <path> --dl-exports <file>] [--aliases <file>] [--labels <file>] [--kinds <file>] | bind --map <file> --prefix <prefix> [--labels <file>] [--undefine <file>], < in.ll > out.ll";
    let (mode, rest) = args.split_first().ok_or(usage)?;
    if mode != "prepare" && mode != "bind" {
        return Err(usage.into());
    }
    let mut opt: HashMap<&str, &str> = HashMap::new();
    let mut flags: HashSet<&str> = HashSet::new();
    let mut it = rest.iter();
    while let Some(k) = it.next() {
        if k == "--unit" {
            flags.insert(k.as_str());
        } else {
            opt.insert(k.as_str(), it.next().ok_or(usage)?.as_str());
        }
    }
    let mut ir = String::new();
    std::io::stdin().read_to_string(&mut ir).map_err(|e| e.to_string())?;
    let out = match mode.as_str() {
        "prepare" => {
            if let Some(file) = opt.get("--aliases") {
                let text: String = default_versions(&ir).iter().map(|(n, f)| format!("{n} {f}\n")).collect();
                std::fs::write(file, text).map_err(|e| format!("{file}: {e}"))?;
            }
            let mut ir = constructors(&ir)?.replace("!\"wchar_size\", i32 4}", "!\"wchar_size\", i32 2}");
            if flags.contains("--unit") {
                ir = unit_descriptor(&ir);
            }
            if let Some(path) = opt.get("--dl-path") {
                let file = opt.get("--dl-exports").copied().ok_or(usage)?;
                let exports: Vec<String> =
                    std::fs::read_to_string(file).map_err(|e| format!("{file}: {e}"))?.lines().map(str::to_string).collect();
                ir = dl_descriptor(&ir, path, &exports);
            }
            // The module comes from packages compiled as nixpkgs compiles
            // anything, for an ordinary process; the rest makes it fit the
            // kernel's link.
            let (ir, count) = syscalls(&ir);
            eprintln!("ir-program: {count} inline system calls became calls");
            let ir = forwarders(&ir);
            let ir = no_dependent_libraries(&ir);
            let (ir, _) = section_bounds(&ir)?;
            let ir = code_in_the_text(&ir);
            let ir = no_retpolines(&ir);
            let ir = no_wide_strlen(&no_stack_protector(&fixed_address(&place_data(&symbol_versions(&ir)?)?)));
            // LIBC_LINK is set where the C library is machine code (glibc).
            let ir = if std::env::var_os("LIBC_LINK").is_some() { stack16(&ir) } else { ir };
            let ir = libcalls(&ir, &defined_names(&ir))?;
            let ir = dso_handle(&ir);
            if let Some(file) = opt.get("--kinds") {
                let mut lines: Vec<String> = definitions(&ir)
                    .into_iter()
                    .map(|(name, kind)| format!("{} {kind}\n", String::from_utf8_lossy(&name)))
                    .collect();
                lines.sort();
                std::fs::write(file, lines.concat()).map_err(|e| format!("{file}: {e}"))?;
            }
            let (_, mut labels) = asm_labels(&ir, "");
            labels.extend(asm_own(&ir, "").1);
            match opt.get("--labels") {
                Some(file) => {
                    let text: String = labels.iter().map(|l| format!("{l}\n")).collect();
                    std::fs::write(file, text).map_err(|e| format!("{file}: {e}"))?;
                }
                None if !labels.is_empty() => {
                    return Err(format!("assembly in the module defines {}, and no file was given to list them in", labels.join(" ")));
                }
                None => {}
            }
            ir.into_bytes()
        }
        "bind" => {
            let with = opt.get("--prefix").copied().ok_or(usage)?;
            if with.is_empty() || !with.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') {
                return Err(format!("'{with}' is not a usable prefix"));
            }
            let file = opt.get("--map").copied().ok_or(usage)?;
            let mut map: HashMap<Vec<u8>, Vec<u8>> = HashMap::new();
            let mut bound: HashSet<Vec<u8>> = HashSet::new();
            for line in std::fs::read_to_string(file).map_err(|e| format!("{file}: {e}"))?.lines() {
                let Some((name, new)) = line.split_once(' ') else { continue };
                if new != "0" {
                    bound.insert(name.as_bytes().to_vec());
                    map.insert(name.as_bytes().to_vec(), new.as_bytes().to_vec());
                }
            }
            let mut gone: HashSet<String> = HashSet::new();
            if let Some(file) = opt.get("--undefine") {
                for line in std::fs::read_to_string(file).map_err(|e| format!("{file}: {e}"))?.lines() {
                    if let Some((_, name)) = line.split_once(' ') {
                        gone.insert(name.to_string());
                    }
                }
            }
            let ir = undefine(&ir, &gone, with);
            let ir = weak_undefined(&ir, &bound);
            let (ir, mut labels) = asm_labels(&ir, with);
            let (ir, own) = asm_own(&ir, with);
            labels.extend(own);
            if let Some(file) = opt.get("--labels") {
                let text: String = labels.iter().map(|l| format!("{with}{l}\n")).collect();
                std::fs::write(file, text).map_err(|e| format!("{file}: {e}"))?;
            }
            for label in labels {
                map.insert(label.clone().into_bytes(), format!("{with}{label}").into_bytes());
            }
            bind(&ir, &map, with)?
        }
        _ => return Err(usage.into()),
    };
    std::io::stdout().write_all(&out).map_err(|e| e.to_string())
}

/// The rename that binds one copy of a file: symbols as `map` says, and
/// every comdat under the copy's prefix.
///
/// A comdat tells a linker that of the groups with its name in the modules
/// it links, one is enough. Here every copy of a file is bound for good and
/// each needs its own: comdats get the prefix whatever they are named
/// after. All but those `undefine` has already named for this copy
/// (`<with>own.<name>`): a definition that says `comdat` without a name
/// means the comdat of its own name, so that name has to stay the
/// definition's (C++ type information that a file ahead in the search order
/// also defines is such a definition).
pub fn bind(ir: &str, map: &HashMap<Vec<u8>, Vec<u8>>, with: &str) -> Result<Vec<u8>, String> {
    let own = format!("{with}own.");
    let ir = named_comdats(ir);
    rename_by(ir.as_bytes(), &|sigil, name| {
        if sigil == b'$' {
            (!name.is_empty() && !name.starts_with(own.as_bytes())).then(|| [with.as_bytes(), name].concat())
        } else {
            map.get(name).cloned()
        }
    })
}

/// `comdat` without a name on a definition means the comdat named as the
/// definition is. The rename gives comdats the copy's prefix and symbols
/// what the map says, which for a name the file keeps to itself is nothing:
/// the two then no longer agree (boost's singletons in i2pd, internal and
/// in a comdat). So the name is written out first.
fn named_comdats(ir: &str) -> String {
    let mut out = String::with_capacity(ir.len() + 1024);
    for line in ir.split_inclusive('\n') {
        let name_at = if line.starts_with('@') {
            Some(1)
        } else if line.starts_with("define ") {
            line.find(" @").map(|at| at + 2)
        } else {
            None
        };
        let Some(name_at) = name_at else {
            out.push_str(line);
            continue;
        };
        let rest = &line[name_at..];
        let len = match rest.strip_prefix('"') {
            Some(quoted) => quoted.find('"').map(|end| end + 2),
            None => Some(rest.bytes().position(|b| !ident_byte(b)).unwrap_or(rest.len())),
        };
        // The last ` comdat` of the line that is a word of its own and has
        // no name: what follows a definition's type and initializer.
        let at = line.rfind(" comdat").filter(|at| {
            let after = line.as_bytes().get(at + 7).copied();
            // Not inside a string (a quote in one is written \22).
            matches!(after, Some(b',' | b' ' | b'{' | b'\n') | None) && line[..*at].bytes().filter(|b| *b == b'"').count() % 2 == 0
        });
        match (len, at) {
            (Some(len), Some(at)) if at > name_at + len => {
                out.push_str(&line[..at + 7]);
                out.push_str("($");
                out.push_str(&rest[..len]);
                out.push(')');
                out.push_str(&line[at + 7..]);
            }
            _ => out.push_str(line),
        }
    }
    out
}

/// A file's own definition of a name gives way when a file ahead of it in
/// the loader's search order defines the name too (the C library's malloc,
/// with an allocator in front of it): every use of the name, in this file
/// as in any other, is of that other definition. Here the definition gets
/// a name of its own, `<with>own.<name>`, which nothing uses, so that the
/// rename that follows sends the uses elsewhere, and the name itself is
/// declared. (The declaration's type is beside the point: a use says what
/// it takes the name to be, and the link puts the real definition in.) An
/// alias of the name is another name for the same code, and stays with it.
pub fn undefine(ir: &str, names: &HashSet<String>, with: &str) -> String {
    if names.is_empty() {
        return ir.to_string();
    }
    // The name at `at` (after its sigil), with its quotes, if it is one of them.
    let token = |text: &str| -> Option<(usize, String)> {
        let (name, len) = match text.strip_prefix('"') {
            Some(rest) => {
                let end = rest.find('"')?;
                (&rest[..end], end + 2)
            }
            None => {
                let end = text.bytes().position(|b| !ident_byte(b)).unwrap_or(text.len());
                (&text[..end], end)
            }
        };
        names.contains(name).then(|| (len, format!("\"{with}own.{name}\"")))
    };
    let mut out = String::with_capacity(ir.len() + 1024);
    let mut declarations = String::new();
    let mut declare = |line: &str, name: &str, function: bool| {
        let name = name.trim_matches('"');
        if function {
            declarations.push_str(&format!("declare void @\"{name}\"()\n"));
        } else {
            let tls = line.split(' ').find(|w| w.starts_with("thread_local")).map(|w| format!("{w} ")).unwrap_or_default();
            declarations.push_str(&format!("@\"{name}\" = external {tls}global i8\n"));
        }
    };
    for line in ir.split_inclusive('\n') {
        let mut line = line.to_string();
        // Its comdat, wherever it is named.
        if line.starts_with('$') || line.contains("comdat($") {
            let mut rebuilt = String::with_capacity(line.len() + 32);
            let mut rest = line.as_str();
            while let Some(at) = rest.find('$') {
                rebuilt.push_str(&rest[..=at]);
                rest = &rest[at + 1..];
                if let Some((len, new)) = token(rest) {
                    rebuilt.push_str(&new);
                    rest = &rest[len..];
                }
            }
            rebuilt.push_str(rest);
            line = rebuilt;
        }
        if line.starts_with("define ") {
            if let Some(at) = line.find(" @") {
                if let Some((len, new)) = token(&line[at + 2..]) {
                    declare(&line, &line[at + 2..at + 2 + len], true);
                    line.replace_range(at + 2..at + 2 + len, &new);
                }
            }
        } else if line.starts_with('@') {
            let alias = line.split(" = ").nth(1).is_some_and(|rest| {
                rest.split(' ').take_while(|w| *w != "global" && *w != "constant").any(|w| w == "alias" || w == "ifunc")
            });
            if let Some((len, new)) = token(&line[1..]) {
                // An alias says what it is an alias of: `alias <type>, ptr @x`.
                let function = alias
                    && line.split(" alias ").nth(1).or(line.split(" ifunc ").nth(1)).is_some_and(|t| {
                        t.split(", ptr @").next().is_some_and(|ty| ty.contains('('))
                    });
                declare(&line, &line[1..1 + len], function);
                line.replace_range(1..1 + len, &new);
            }
            if alias {
                if let Some(at) = line.rfind("ptr @") {
                    if let Some((len, new)) = token(&line[at + 5..]) {
                        line.replace_range(at + 5..at + 5 + len, &new);
                    }
                }
            }
        }
        out.push_str(&line);
    }
    out.push_str(&declarations);
    out
}

/// What the compiler's start files give each executable and shared object:
/// the handle C++ code passes to __cxa_atexit for its static destructors.
/// There are no start files here, so a module that uses it gets its own.
fn dso_handle(ir: &str) -> String {
    let mut out = String::with_capacity(ir.len() + 64);
    let mut declared = false;
    for line in ir.split_inclusive('\n') {
        if line.starts_with("@__dso_handle = external ") || line.starts_with("@__dso_handle = extern_weak ") {
            declared = true;
            continue;
        }
        out.push_str(line);
    }
    if declared {
        out.push_str("@__dso_handle = hidden constant ptr null\n");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_comdat_of_a_name_the_file_keeps_follows_its_prefix() {
        let ir = "$_ZN1AE = comdat any\n$f = comdat any\n@_ZN1AE = internal global i8 0, comdat, align 1 #0\ndefine internal void @f() comdat {\n  ret void\n}\n@s = constant [8 x i8] c\" comdat,\"\n";
        let out = String::from_utf8(bind(ir, &HashMap::new(), "nxu3_").unwrap()).unwrap();
        assert!(out.contains("$nxu3__ZN1AE = comdat any"), "{out}");
        assert!(out.contains("@_ZN1AE = internal global i8 0, comdat($nxu3__ZN1AE), align 1 #0"), "{out}");
        assert!(out.contains("define internal void @f() comdat($nxu3_f) {"), "{out}");
        assert!(out.contains("c\" comdat,\""), "{out}");
    }

    #[test]
    fn a_replaced_definition_keeps_the_comdat_of_its_own_name() {
        let ir = "$_ZTI1A = comdat any\n$f = comdat any\n@_ZTI1A = weak_odr constant { ptr } { ptr @_ZTS1A }, comdat, align 8\ndefine void @f() comdat {\n  ret void\n}\n";
        let names: HashSet<String> = ["_ZTI1A"].iter().map(|s| s.to_string()).collect();
        let ir = undefine(ir, &names, "nxu3_");
        let mut map = HashMap::new();
        map.insert(b"f".to_vec(), b"nxu3_f".to_vec());
        let out = String::from_utf8(bind(&ir, &map, "nxu3_").unwrap()).unwrap();
        assert!(out.contains("$\"nxu3_own._ZTI1A\" = comdat any"), "{out}");
        assert!(out.contains("@\"nxu3_own._ZTI1A\" = weak_odr constant"), "{out}");
        assert!(out.contains("$nxu3_f = comdat any"), "{out}");
        assert!(out.contains("define void @nxu3_f() comdat($nxu3_f) {"), "{out}");
    }

    #[test]
    fn a_definition_another_file_replaces_gets_out_of_the_way() {
        let ir = "$malloc = comdat any\n@malloc = weak alias ptr (i64), ptr @default_malloc\n@other = alias ptr (i64), ptr @calloc\ndefine ptr @calloc(i64 %n) comdat {\n  %p = call ptr @malloc(i64 %n)\n  ret ptr %p\n}\n";
        let names: HashSet<String> = ["malloc", "calloc"].iter().map(|s| s.to_string()).collect();
        let out = undefine(ir, &names, "nxu3_");
        assert!(out.contains("$\"nxu3_own.malloc\" = comdat any"));
        assert!(out.contains("@\"nxu3_own.malloc\" = weak alias ptr (i64), ptr @default_malloc"));
        assert!(out.contains("@other = alias ptr (i64), ptr @\"nxu3_own.calloc\""));
        assert!(out.contains("define ptr @\"nxu3_own.calloc\"(i64 %n) comdat {"));
        assert!(out.contains("call ptr @malloc(i64 %n)"));
        assert!(out.contains("declare void @\"malloc\"()"));
        assert!(out.contains("declare void @\"calloc\"()"));
    }


    #[test]
    fn labels_defined_in_assembly_get_the_prefix() {
        let ir = "define void @f() {\n\
                  \x20 store ptr @restorer, ptr %p\n\
                  \x20 tail call void asm sideeffect \"\\0Arestorer:\\0A\\09mov $$15,%rax\\0A\\09syscall\\0A1:\\09jmp 1b\\0Aother:\\0A\", \"~{dirflag}\"() #1\n\
                  }\n\
                  declare hidden void @restorer()\n";
        let (out, labels) = asm_labels(ir, "p1_");
        assert_eq!(labels, ["restorer"]);
        assert!(out.contains("asm sideeffect \"\\0Ap1_restorer:\\0A\\09mov $$15,%rax\\0A\\09syscall\\0A1:\\09jmp 1b\\0Aother:\\0A\", \"~{dirflag}\"()"));
        assert!(out.contains("store ptr @restorer, ptr %p"));
        assert_eq!(asm_labels("define void @f() {\n  ret void\n}\n", "p1_").1, Vec::<String>::new());
    }

    #[test]
    fn code_in_a_named_section_goes_to_the_text() {
        let ir = "define weak ptr @_Znwm(i64 %0) #3 section \"__lcxx_override\" comdat {\n@c = global i32 0, section \"OTHER\"\n";
        assert_eq!(code_in_the_text(ir), "define weak ptr @_Znwm(i64 %0) #3 comdat {\n@c = global i32 0, section \"OTHER\"\n");
    }

    #[test]
    fn assembly_follows_a_name_the_module_keeps_to_itself() {
        let ir = "module asm \".lto_discard __stop_X, __start_X\"\n\
                  module asm \"\\09.quad\\09__start_X-.\"\n\
                  @b = internal global { ptr } { ptr @__start_X }\n\
                  @__start_X = internal alias i8, ptr @w\n\
                  @__stop_X = internal alias i8, getelementptr (i8, ptr @w, i32 1)\n\
                  @other = internal global i8 0\n";
        assert_eq!(asm_own(ir, "").1, ["__start_X", "__stop_X"]);
        assert_eq!(asm_own(ir, "").0, ir);
        let (out, names) = asm_own(ir, "p1_");
        assert_eq!(names, ["__start_X", "__stop_X"]);
        assert!(out.contains("module asm \"\\09.quad\\09p1___start_X-.\"\n"));
        assert!(out.contains("module asm \".lto_discard p1___stop_X, p1___start_X\"\n"));
        assert!(out.contains("@b = internal global { ptr } { ptr @p1___start_X }\n"));
        assert!(out.contains("@p1___start_X = hidden alias i8, ptr @w\n"));
        assert!(out.contains("@p1___stop_X = hidden alias i8, getelementptr (i8, ptr @w, i32 1)\n"));
        assert!(out.contains("@other = internal global i8 0\n"));
        assert_eq!(asm_own("@x = internal global i8 0\n", "p1_").1, Vec::<String>::new());
        // A variable named as a prefix, a mnemonic or a register is not
        // what the assembly means by the word.
        let ir = "@lock = internal global i32 0\n\
                  @rax = internal global i32 0\n\
                  @cmpxchg = internal global i32 0\n\
                  @v = internal global i32 0\n\
                  define void @f() {\n\
                  \x20 call void asm \"lock ; cmpxchg %ecx, 140(%rsi)\\0A\\09lock cmpxchg %rax, v(%rip)\\0A1: rep movsb\", \"\"()\n\
                  }\n";
        assert_eq!(asm_own(ir, "").1, ["v"]);
        let (out, _) = asm_own(ir, "p1_");
        assert!(out.contains("asm \"lock ; cmpxchg %ecx, 140(%rsi)\\0A\\09lock cmpxchg %rax, p1_v(%rip)\\0A1: rep movsb\""));
        assert!(out.contains("@lock = internal global i32 0\n@rax = internal global i32 0\n@cmpxchg = internal global i32 0\n@p1_v = hidden global i32 0\n"));
    }

    #[test]
    fn section_bounds_are_laid_out_in_the_module() {
        let ir = "@__start_MAP = external constant [0 x %struct.I], align 8\n\
                  @__stop_MAP = external constant [0 x %struct.I], align 8\n\
                  @__start_NONE = extern_weak constant [0 x %struct.I], align 8\n\
                  @a = dso_local constant [2 x { ptr, i32 }] [{ ptr, i32 } { ptr @.s, i32 2 }, { ptr, i32 } zeroinitializer], section \"MAP\", align 8\n\
                  @b = internal global %struct.I { i32 1 }, section \"MAP\", align 16, !dbg !4\n\
                  @c = global i32 0, section \"OTHER\"\n";
        let (out, defined) = section_bounds(ir).unwrap();
        assert_eq!(defined, ["nxm_bounds_MAP", "__start_MAP", "__stop_MAP"]);
        let ty = "{ [2 x { ptr, i32 }], %struct.I }";
        assert!(out.contains(&format!(
            "@nxm_bounds_MAP = internal global {ty} {{ [2 x {{ ptr, i32 }}] [{{ ptr, i32 }} {{ ptr @.s, i32 2 }}, {{ ptr, i32 }} zeroinitializer], %struct.I {{ i32 1 }} }}, align 16\n"
        )), "{out}");
        assert!(out.contains(&format!("@a = dso_local alias [2 x {{ ptr, i32 }}], getelementptr inbounds ({ty}, ptr @nxm_bounds_MAP, i32 0, i32 0)\n")));
        assert!(out.contains(&format!("@b = internal alias %struct.I, getelementptr inbounds ({ty}, ptr @nxm_bounds_MAP, i32 0, i32 1)\n")));
        assert!(out.contains("@__start_MAP = internal alias i8, ptr @nxm_bounds_MAP\n"));
        assert!(out.contains(&format!("@__stop_MAP = internal alias i8, getelementptr ({ty}, ptr @nxm_bounds_MAP, i32 1)\n")));
        assert!(!out.contains("section \"MAP\""));
        assert!(out.contains("@__start_NONE = extern_weak"));
        assert!(out.contains("@c = global i32 0, section \"OTHER\"\n"));
        assert!(section_bounds("@__start_X = external global i8\ndefine void @f() section \"X\" {\n").is_err());
    }

    #[test]
    fn constant_arguments_name_a_site() {
        let arity: HashMap<u64, u32> = [(72, 3), (0, 3), (39, 0)].into_iter().collect();
        let ir = "declare i64 @nxm_sys(i64, i64, i64, i64, i64, i64, i64)\n\
                  \x20 %a = call i64 @nxm_sys(i64 72, i64 range(i64 0, 9) %fd, i64 4, i64 -1, i64 0, i64 0, i64 0) #1, !dbg !2\n\
                  \x20 %b = call i64 @nxm_sys(i64 0, i64 %fd, i64 %p, i64 %n, i64 0, i64 0, i64 0)\n\
                  \x20 %c = call i64 @nxm_sys(i64 %n, i64 1, i64 2, i64 3, i64 0, i64 0, i64 0)\n\
                  \x20 %d = call i64 @nxm_sys(i64 39, i64 0, i64 0, i64 0, i64 0, i64 0, i64 0)\n";
        let (out, names) = sites(ir, &arity);
        let name = "nxm_s72_d_c4_cffffffffffffffff_d_d_d";
        assert_eq!(names.iter().collect::<Vec<_>>(), [name]);
        assert!(out.contains(&format!("  %a = call i64 @{name}(i64 range(i64 0, 9) %fd, i64 4, i64 -1, i64 0, i64 0, i64 0) #1, !dbg !2\n")));
        assert!(out.contains("%b = call i64 @nxm_sys(i64 0, i64 %fd"));
        assert!(out.contains("%c = call i64 @nxm_sys(i64 %n"));
        assert!(out.contains("%d = call i64 @nxm_sys(i64 39"));
        assert!(out.ends_with(&format!("declare i64 @{name}(i64, i64, i64, i64, i64, i64)\n")));
        assert_eq!(parse_site(name), Some((72, [None, Some(4), Some(u64::MAX), None, None, None])));
        assert_eq!(parse_site("nxm_sys"), None);
        assert_eq!(parse_site("nxm_s1_d_d"), None);
    }

    #[test]
    fn inline_syscalls_become_calls() {
        let ir = "  %3 = tail call i64 asm sideeffect \"syscall\", \"={ax},{ax},{di},~{rcx},~{r11},~{memory}\"(i64 231, i64 range(i64 -8, 8) %2) #56, !dbg !1\n  call void asm sideeffect \"hlt\", \"~{memory}\"()\n  %4 = call i64 asm sideeffect \"syscall\", \"={ax},{ax},{si},~{rcx}\"(i64 1, i64 2)\n";
        let (out, count) = syscalls(ir);
        assert_eq!(count, 1);
        assert!(out.contains("  %3 = tail call i64 @nxm_sys(i64 231, i64 range(i64 -8, 8) %2, i64 0, i64 0, i64 0, i64 0, i64 0) #56, !dbg !1\n"));
        assert!(out.contains("asm sideeffect \"ud2\", \"~{memory}\"()"));
        assert!(out.contains("\"={ax},{ax},{si},~{rcx}\"(i64 1, i64 2)"));
        assert!(out.ends_with("declare i64 @nxm_sys(i64, i64, i64, i64, i64, i64, i64)\n"));
    }

    #[test]
    fn library_requests_are_dropped() {
        let ir = "@a = global i32 0\n!llvm.dependent-libraries = !{!0, !1}\n!0 = !{!\"dl\"}\n";
        assert_eq!(no_dependent_libraries(ir), "@a = global i32 0\n!0 = !{!\"dl\"}\n");
    }

    #[test]
    fn weak_references_to_nothing_become_null() {
        let ir = "@_DYNAMIC = extern_weak hidden global [0 x i64]\n@have = extern_weak global i32\n@s = constant [10 x i8] c\"@_DYNAMIC\\00\"\ndeclare extern_weak void @\"odd name\"()\ndefine void @f() {\n  %a = icmp ne ptr @_DYNAMIC, null\n  call void @\"odd name\"()\n  %b = load i32, ptr @have\n  %c = load i32, ptr @_DYNAMIC2\n}\n";
        let defined: HashSet<Vec<u8>> = [b"have".to_vec()].into_iter().collect();
        let out = weak_undefined(ir, &defined);
        assert!(!out.contains("@_DYNAMIC = "));
        assert!(out.contains("@have = extern_weak global i32\n"));
        assert!(out.contains("c\"@_DYNAMIC\\00\""));
        assert!(!out.contains("declare extern_weak"));
        assert!(out.contains("  %a = icmp ne ptr null, null\n"));
        assert!(out.contains("  call void null()\n"));
        assert!(out.contains("ptr @have\n"));
        assert!(out.contains("ptr @_DYNAMIC2\n"));
    }

    #[test]
    fn syscall_forwarders_are_inlined() {
        let ir = "@cp_c = internal alias i64 (i64, i64), ptr @sccp\n@other = internal alias void (), ptr @leaf\ndefine internal i64 @sccp(i64 noundef %0, i64 noundef %1) #1 !dbg !5 {\n  %3 = tail call i64 @nxm_sys(i64 noundef %0, i64 %1, i64 0, i64 0, i64 0, i64 0, i64 0)\n  ret i64 %3\n}\ndefine internal i64 @cp(i64 noundef %0, i64 noundef %1) #1 {\n  %3 = tail call i64 @cp_c(i64 noundef %0, i64 noundef %1)\n  ret i64 %3\n}\ndefine i64 @read(i32 %0) #1 {\n  %2 = sext i32 %0 to i64\n  %3 = tail call i64 @cp(i64 noundef 0, i64 noundef %2)\n  ret i64 %3\n}\ndefine i64 @held(i64 %0) #2 {\n  %2 = tail call i64 @nxm_sys(i64 %0, i64 0, i64 0, i64 0, i64 0, i64 0, i64 0)\n  ret i64 %2\n}\ndefine void @leaf() {\n  ret void\n}\nattributes #1 = { nounwind }\nattributes #2 = { noinline nounwind }\n";
        let out = forwarders(ir);
        assert!(out.contains("define internal i64 @sccp(i64 noundef %0, i64 noundef %1) #1 alwaysinline !dbg !5 {\n"));
        assert!(out.contains("define internal i64 @cp(i64 noundef %0, i64 noundef %1) #1 alwaysinline {\n"));
        assert!(out.contains("  %3 = tail call i64 @sccp(i64 noundef %0, i64 noundef %1)\n"));
        assert!(out.contains("define i64 @read(i32 %0) #1 {\n"));
        assert!(out.contains("define i64 @held(i64 %0) #2 {\n"));
        assert!(out.contains("define void @leaf() {\n"));
    }

    #[test]
    fn stack_protectors_are_removed() {
        let ir = "attributes #0 = { nounwind sspstrong uwtable \"x\"=\"ssp \" }\ndefine void @f() ssp {\n  ; sspstrong stays here\n";
        let out = no_stack_protector(ir);
        assert!(out.contains("attributes #0 = { nounwind uwtable \"x\"=\"ssp \" }\n"));
        assert!(out.contains("define void @f() {\n"));
        assert!(out.contains("; sspstrong stays here"));
    }

    #[test]
    fn old_symbol_versions_are_dropped() {
        let ir = "module asm \".symver libattr_getxattr, getxattr@ATTR_1.0\"\nmodule asm \".globl x\"\n";
        assert_eq!(symbol_versions(ir).unwrap(), "module asm \".globl x\"\n");
        let ir = "module asm \".symver _impl_f,f@@V_2\"\n@s = constant [3 x i8] c\"@f\\00\"\ndeclare ptr @f(ptr)\ndeclare void @f2()\ndefine ptr @_impl_f(ptr %0) {\n  ret ptr %0\n}\ndefine void @g() {\n  %1 = call ptr @f(ptr null)\n  call void @f2()\n}\n";
        let out = symbol_versions(ir).unwrap();
        assert!(!out.contains("symver") && !out.contains("declare ptr @f("));
        assert!(out.contains("  %1 = call ptr @_impl_f(ptr null)\n"));
        assert!(out.contains("declare void @f2()\n") && out.contains("call void @f2()"));
        assert!(out.contains("c\"@f\\00\""));
        assert!(symbol_versions("module asm \".symver a, b@@V\"\ndefine void @b() {\n}\n").is_err());
        // elfutils: an old version whose implementation is an assembly
        // alias of the current function.
        let ir = "module asm \".symver _new.f, f@@V_2\"\nmodule asm \".globl _compat.V_1.f\"\nmodule asm \"\\09_compat.V_1.f = _new.f\"\nmodule asm \"\\09.symver _compat.V_1.f,f@V_1\"\nmodule asm \".globl keep\"\ndeclare i32 @f()\ndefine i32 @_new.f() {\n  ret i32 0\n}\ndefine i32 @g() {\n  %1 = call i32 @f()\n  ret i32 %1\n}\n";
        let out = symbol_versions(ir).unwrap();
        assert!(!out.contains("_compat") && !out.contains("symver") && out.contains(".globl keep"), "{out}");
        assert!(out.contains("call i32 @_new.f()") && !out.contains("declare i32 @f("), "{out}");
    }

    #[test]
    fn writable_globals_are_placed() {
        let ir = "@a = internal global i32 0, align 4, !dbg !3\n@b = private unnamed_addr constant [7 x i8] c\"global\\00\"\n@c = external global i32\n@d = dso_local global ptr @a #2\nattributes #2 = { \"bss-section\"=\".nxm_pbss\" \"data-section\"=\".nxm_pdata\" }\n";
        let out = place_data(ir).unwrap();
        assert!(out.contains("@a = internal global i32 0, align 4, !dbg !3 #3\n"));
        assert!(out.contains("c\"global\\00\"\n"));
        assert!(out.contains("@c = external global i32\n"));
        assert!(out.contains("@d = dso_local global ptr @a #2\n"));
        assert!(out.contains("attributes #3 = { \"bss-section\"=\".nxm_pbss\" \"data-section\"=\".nxm_pdata\" }\n"));
        let t = "@t = internal thread_local(initialexec) global i32 0\n";
        assert_eq!(place_data(t).unwrap(), t);
        assert!(place_data("@e = global i32 0 #1\nattributes #1 = { \"x\" }\n").is_err());
    }

    #[test]
    fn math_intrinsics_call_the_programs_own_functions() {
        let defined: HashSet<Vec<u8>> = [&b"ceil"[..], b"floorf"].iter().map(|n| n.to_vec()).collect();
        let ir = "declare double @llvm.ceil.f64(double)\n  %a = tail call double @llvm.ceil.f64(double %x)\n  %b = call float @llvm.floor.f32(float %y)\n  %c = call double @llvm.sqrt.f64(double %x)\n";
        let out = libcalls(ir, &defined).unwrap();
        assert!(out.contains("declare double @llvm.ceil.f64(double)\n"));
        assert!(out.contains("%a = tail call double @ceil(double %x)\n"));
        assert!(out.contains("%b = call float @floorf(float %y)\n"));
        assert!(out.contains("@llvm.sqrt.f64"));
        let absent = "  %a = call double @llvm.log10.f64(double %x)\n";
        assert_eq!(libcalls(absent, &defined).unwrap(), absent);
    }

    #[test]
    fn retpolines_are_not_asked_for() {
        let ir = "attributes #0 = { \"target-features\"=\"+cx8,+retpoline-indirect-branches,+retpoline-indirect-calls,+sse2\" }\nattributes #1 = { \"target-features\"=\"+retpoline-indirect-calls\" }\n";
        let out = no_retpolines(ir);
        assert!(out.contains("attributes #0 = { \"target-features\"=\"+cx8,+sse2\" }\n"));
        assert!(out.contains("attributes #1 = { \"target-features\"=\"\" }\n"));
    }

    #[test]
    fn stack16_adds_to_every_group_once() {
        let ir = "define void @f() #0 {\n}\nattributes #0 = { nounwind }\nattributes #1 = { alignstack=32 cold }\n";
        let out = stack16(ir);
        assert!(out.contains("attributes #0 = { alignstack=16 nounwind }"));
        assert!(out.contains("attributes #1 = { alignstack=32 cold }"));
        assert_eq!(stack16(&out), out);
    }

    #[test]
    fn wide_string_loops_stay_loops() {
        let ir = "define void @f() #0 {\n  ret void\n}\nattributes #0 = { nounwind }\nattributes #1 = { \"no-builtin-wcslen\" }\n";
        let out = no_wide_strlen(ir);
        assert!(out.contains("attributes #0 = { \"no-builtin-wcslen\" nounwind }\n"));
        assert!(out.contains("attributes #1 = { \"no-builtin-wcslen\" }\n"));
    }

    #[test]
    fn renames_defined_names_only() {
        let ir = br#"; a comment with @memset and a " quote
$memset = comdat any
@.str = private constant [9 x i8] c"@memset\22\00"
@"odd name" = internal global i32 0
define internal ptr @memset(ptr %d) comdat {
  %r = call ptr @memset(ptr %d)
  %s = call i64 @nxm_sys(i64 1, ptr @.str, ptr @"odd name")
  call void @llvm.memset.p0.i64(ptr %d, i8 0, i64 8, i1 false)
  ret ptr %r
}
"#;
        let names: HashSet<Vec<u8>> =
            [&b"memset"[..], b".str", b"odd name"].iter().map(|n| n.to_vec()).collect();
        let to = |_: u8, name: &[u8]| names.contains(name).then(|| [&b"p1_"[..], name].concat());
        let out = String::from_utf8(rename_by(ir, &to).unwrap()).unwrap();
        assert!(out.contains("; a comment with @memset and a \" quote\n"));
        assert!(out.contains("$p1_memset = comdat any"));
        assert!(out.contains("@p1_.str = private constant [9 x i8] c\"@memset\\22\\00\""));
        assert!(out.contains("@\"p1_odd name\" = internal global"));
        assert!(out.contains("define internal ptr @p1_memset(ptr %d)"));
        assert!(out.contains("call ptr @p1_memset(ptr %d)"));
        assert!(out.contains("@nxm_sys(i64 1, ptr @p1_.str, ptr @\"p1_odd name\")"));
        assert!(out.contains("@llvm.memset.p0.i64(ptr %d"));
    }

    #[test]
    fn constructors_become_an_array() {
        let ir = "@nxm_ctors = external constant [0 x %struct.c]\n@nxm_ctors_count = external constant i64\n\
                  @llvm.global_ctors = appending global [2 x { i32, ptr, ptr }] [{ i32, ptr, ptr } { i32 65535, ptr @a, ptr null }, { i32, ptr, ptr } { i32 65535, ptr @b, ptr null }]\n\
                  define void @a() {\n  ret void\n}\n";
        let out = constructors(ir).unwrap();
        assert!(!out.contains("external"));
        assert!(out.contains("@nxm_ctors = internal constant [2 x { i32, ptr, ptr }] [{ i32, ptr, ptr } { i32 65535, ptr @a"));
        assert!(out.contains("@nxm_ctors_count = internal constant i64 2\n"));
        assert!(out.contains("@nxm_dtors_count = internal constant i64 0\n"));
        let none = constructors("define void @a() {\n  ret void\n}\n").unwrap();
        assert!(none.contains("[0 x { i32, ptr, ptr }] zeroinitializer"));
        assert!(none.contains("@nxm_ctors_count = internal constant i64 0\n"));
        let dtors = constructors("@llvm.global_dtors = appending global [1 x { i32, ptr, ptr }] [{ i32, ptr, ptr } { i32 65535, ptr @a, ptr null }]\n").unwrap();
        assert!(dtors.contains("@nxm_dtors = internal constant [1 x { i32, ptr, ptr }]"));
        assert!(dtors.contains("@nxm_dtors_count = internal constant i64 1\n"));
    }
}

/// A module can ask its linker for libraries (`#pragma comment(lib, "dl")`
/// in libunwind). The program is whole already, and the kernel's link has
/// no such libraries to find, so the request is dropped.
fn no_dependent_libraries(ir: &str) -> String {
    ir.lines()
        .filter(|l| !l.starts_with("!llvm.dependent-libraries = "))
        .flat_map(|l| [l, "\n"])
        .collect()
}

