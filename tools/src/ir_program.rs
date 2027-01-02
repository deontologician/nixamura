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

use crate::ir::{self, defined, ident_byte, Kind, Module};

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
        } else if bytes[i] == b'$' && bytes.get(i + 1) == Some(&b'{') {
            // An operand of inline assembly with a modifier (`${1:k}`): the
            // letter is how to print it, not a name.
            i += line[i..end].find('}').map_or(end - i, |close| close + 1);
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
/// every mention of it, in code and in assembly, is of that name. It is
/// also listed as used: no optimizer sees the assembly's mention, and one
/// that finds an alias nothing else uses folds it into what it names,
/// leaving the assembly with a name nothing defines. With an empty prefix
/// nothing is changed and the names are only listed.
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
    let used: Vec<String> = names.iter().map(|name| format!("{with}{name}")).collect();
    let used: Vec<&str> = used.iter().map(String::as_str).collect();
    (compiler_used(&out, &used), names)
}

/// Names only a module's assembly defines, as a label. The compiler does
/// not know such a name is defined, so nothing lists it as the module's own
/// and nothing would make it unique to the copy. All of them need that:
/// one the code refers to (libpsx's signal restorer), one the assembly
/// keeps to itself, which meets its namesake when two files that carry the
/// same assembly are linked into one module (FRR's note, in every one of
/// its programs and libraries), and one it exports, which another file
/// may define as well (libglvnd's libGL and libOpenGL both define every
/// OpenGL entry point so). Here the label and every mention of it in
/// assembly get the prefix; the names are returned so that the references
/// from code get it too.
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
    labels.retain(|name| {
        let needle = format!("@{name}");
        let code_refers = ir.match_indices(&needle).any(|(at, _)| !ir.as_bytes().get(at + needle.len()).copied().is_some_and(ident_byte));
        // A name that starts with a dot is the assembler's own kind of
        // local (`.L1`), gone before any link.
        code_refers || !name.starts_with('.')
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

/// A section name of a package's own means nothing in the image. What
/// could read it is gone: no linker gathers the section (one whose bounds
/// the program asks for has been laid out by `section_bounds`, and code in
/// such a one refused there), and no loader maps it. The kernel's linker
/// script has no place for such a name either, and the linker would put
/// the section after everything it knows of: code into the part of the
/// image that is freed once the kernel has started, data outside what each
/// process has its own copy of. So code goes where all code goes (libc++
/// keeps `operator new` in `__lcxx_override`) and a variable where its
/// kind says (GLib's resources in `.gresource.<name>`, Qt's MIME database,
/// the text libbsd leaves in `.gnu.warning.<name>` for a linker to print).
/// Data sections that assembly opens are named by their flags for the
/// same reason (systemtap's probes keep a byte in `.stapsdt.base`).
const STARTUP: [&str; 7] = [".init_array", ".fini_array", ".preinit_array", ".ctors", ".dtors", ".init", ".fini"];

pub fn sections_of_the_image(ir: &str) -> String {
    const ATTRIBUTE: &str = " section \"";
    let mut out = String::with_capacity(ir.len());
    for line in ir.split_inclusive('\n') {
        let at = if line.starts_with("define ") || line.starts_with('@') { line.rfind(ATTRIBUTE) } else { None };
        let named = at.and_then(|at| {
            let end = at + ATTRIBUTE.len() + line[at + ATTRIBUTE.len()..].find('"')?;
            // (Not the compiler's own list, the image's own names, or a
            // list of constructors, which is not a name but a request.)
            let name = &line[at + ATTRIBUTE.len()..end];
            let kept = name == "llvm.metadata" || name.starts_with(".nxm_") || STARTUP.iter().any(|s| name.starts_with(s));
            (!kept).then_some((at, end + 1))
        });
        let line = match named {
            // (A variable's attribute follows a comma, which goes too.)
            Some((at, end)) => format!("{}{}", line[..at].strip_suffix(',').unwrap_or(&line[..at]), &line[end..]).into(),
            None => std::borrow::Cow::Borrowed(line),
        };
        match asm_text(&line) {
            Some((start, end)) => {
                out.push_str(&line[..start]);
                out.push_str(&asm_sections(&line[start..end]));
                out.push_str(&line[end..]);
            }
            None => out.push_str(&line),
        }
    }
    out
}

/// `.section NAME,"FLAGS"...` and `.pushsection` in assembly text (as the
/// IR escapes it), with NAME replaced where the flags say the section is
/// part of the running program and the name is not one the kernel's linker
/// script places.
fn asm_sections(text: &str) -> String {
    const PLACED: [&str; 10] =
        [".text", ".data", ".rodata", ".bss", ".tdata", ".tbss", ".note", ".eh_frame", ".gcc_except_table", ".nxm_"];
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = [".pushsection", ".section"].iter().filter_map(|d| rest.find(d).map(|at| (at, d.len()))).min() {
        let (at, len) = at;
        let after = &rest[at + len..];
        // The directive's operand: past the blanks, up to the comma.
        let blank = after.len() - after.trim_start_matches("\\09").trim_start_matches(' ').trim_start_matches("\\09").len();
        let name_len = after[blank..].bytes().take_while(|&b| asm_word_byte(b) || b == b'-').count();
        let name = &after[blank..blank + name_len];
        let flags = after[blank + name_len..]
            .strip_prefix(',')
            .map(|f| f.trim_start_matches(' '))
            .and_then(|f| f.strip_prefix("\\22"))
            .and_then(|f| f.split("\\22").next());
        out.push_str(&rest[..at + len + blank]);
        let placed = |p: &&str| name == *p || name.starts_with(&format!("{p}.")) || (p.ends_with('_') && name.starts_with(*p));
        let own = blank > 0 && !name.is_empty() && !PLACED.iter().any(placed) && !STARTUP.iter().any(placed);
        match flags.filter(|f| own && f.contains('a')) {
            // Code keeps its section: it may be data as well (libglvnd's
            // OpenGL entry points are in a writable one, padded with
            // zeros, which is no code the kernel's checker can read).
            Some(f) if f.contains('x') || f.contains('T') => out.push_str(name),
            Some(f) if f.contains('w') => out.push_str(".nxm_pdata"),
            Some(_) => out.push_str(".nxm_rodata"),
            None => out.push_str(name),
        }
        rest = &after[blank + name_len..];
    }
    out.push_str(rest);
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

/// The module with `names` added to `llvm.compiler.used`, the list of what
/// the compiler may not drop though it sees no use of it.
fn compiler_used(ir: &str, names: &[&str]) -> String {
    const LIST: &str = "@llvm.compiler.used = appending global [";
    if names.is_empty() {
        return ir.to_string();
    }
    let added: Vec<String> = names.iter().map(|name| format!("ptr @{name}")).collect();
    let mut out = String::with_capacity(ir.len() + 128);
    let mut found = false;
    for line in ir.split_inclusive('\n') {
        let parts = line.strip_prefix(LIST).and_then(|rest| {
            let (count, rest) = rest.split_once(" x ptr] [")?;
            let (items, tail) = rest.split_once(']')?;
            Some((count.parse::<usize>().ok()?, items, tail))
        });
        match parts {
            Some((count, items, tail)) => {
                found = true;
                out.push_str(&format!("{LIST}{} x ptr] [{items}, {}]{tail}", count + names.len(), added.join(", ")));
            }
            None => out.push_str(line),
        }
    }
    if !found {
        out.push_str(&format!("{LIST}{} x ptr] [{}], section \"llvm.metadata\"\n", names.len(), added.join(", ")));
    }
    out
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
    let kind = |d: &ir::Defined| match d.kind {
        Kind::Function => Some("func"),
        Kind::Variable => Some("glob"),
        Kind::Alias => Some("alias"),
        Kind::Declared => None,
    };
    ir.lines().filter_map(defined).filter_map(|d| Some((d.name.as_bytes().to_vec(), kind(&d)?))).collect()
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

/// `dladdr` of an address that is a name this file defines is a constant:
/// the file's own path (Qt finds its prefix so, ICU its data). The call
/// becomes one to a function of the file's that answers so, without the
/// symbol's name, as for a name that is not exported. Any other address is
/// left to dladdr at run time (userland/dl.c).
fn dladdr_of_own(ir: &str, known: &HashSet<&str>) -> (String, bool) {
    const CALL: &str = " @dladdr(";
    let mut out = String::with_capacity(ir.len());
    let mut any = false;
    for line in ir.split_inclusive('\n') {
        let own = line.find(CALL).is_some_and(|at| {
            let args = &line[at + CALL.len()..];
            let first = args.split(',').next().unwrap_or("");
            first.rsplit(' ').next().and_then(|a| a.strip_prefix('@')).is_some_and(|n| known.contains(n.trim_matches('"')))
        });
        if own && !line.starts_with("declare") {
            out.push_str(&line.replacen(CALL, " @nxm_dladdr_own(", 1));
            any = true;
        } else {
            out.push_str(line);
        }
    }
    (out, any)
}

/// What dlsym reads for a shared object: its path and the address of each
/// name it exports. A name that is the default version of a function is
/// that function (symbol_versions takes the name itself away).
fn dl_descriptor(ir: &str, path: &str, exports: &[String]) -> String {
    let (ir, own) = {
        let known: HashSet<&str> = ir.lines().filter_map(defined).map(|d| d.name).collect();
        dladdr_of_own(ir, &known)
    };
    let ir = ir.as_str();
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
    let known: HashSet<&str> = ir.lines().filter_map(defined).map(|d| d.name).collect();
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
    if own {
        // Dl_info: the file's name, its base (an address of its own), and
        // no symbol.
        out.push_str(
            "define internal i32 @nxm_dladdr_own(ptr %0, ptr %1) {\n\
             \x20 store ptr @nxm_dl_path, ptr %1, align 8\n\
             \x20 %3 = getelementptr i8, ptr %1, i64 8\n\
             \x20 store ptr @nxm_dl, ptr %3, align 8\n\
             \x20 %4 = getelementptr i8, ptr %1, i64 16\n\
             \x20 call void @llvm.memset.p0.i64(ptr align 8 %4, i8 0, i64 16, i1 false)\n\
             \x20 ret i32 1\n}\n",
        );
        if !ir.contains("declare void @llvm.memset.p0.i64(") {
            out.push_str("declare void @llvm.memset.p0.i64(ptr, i8, i64, i1)\n");
        }
    }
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
    let default_of = |name: &str| defaults.iter().find(|(n, _)| n == name).map(|(_, implementation)| implementation);
    for d in ir.lines().filter_map(defined).filter(|d| d.kind != Kind::Declared) {
        if let Some(implementation) = default_of(d.name) {
            return Err(format!("{} is defined, and is also the default version of {implementation}", d.name));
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
        if defined(line).is_some_and(|d| d.kind == Kind::Declared && default_of(d.name).is_some()) {
            continue;
        }
        out.push_str(line);
    }
    if defaults.is_empty() {
        return Ok(out);
    }
    let out = ir::rename(out.as_bytes(), &|sigil, name| {
        let name = std::str::from_utf8(name).ok().filter(|_| sigil == b'@')?;
        default_of(name).map(|implementation| implementation.clone().into_bytes())
    })?;
    String::from_utf8(out).map_err(|e| e.to_string())
}

/// A weak reference to a name that nothing in the program defines is null,
/// as it is in a static link. The module still asks for the name, though,
/// and in the kernel's link that either finds an unrelated symbol or, since
/// the compiler loads the address of a possibly missing symbol from a table,
/// needs a table the kernel does not have. Such references become null here.
pub fn weak_undefined(ir: &str, bound: &HashSet<Vec<u8>>) -> String {
    fn unbound<'a>(line: &'a str, bound: &HashSet<Vec<u8>>) -> Option<&'a str> {
        defined(line).filter(|d| d.weak_reference() && !bound.contains(d.name.as_bytes())).map(|d| d.name)
    }
    let missing: HashSet<&str> = ir.lines().filter_map(|line| unbound(line, bound)).collect();
    if missing.is_empty() {
        return ir.to_string();
    }
    let kept: String = ir.split_inclusive('\n').filter(|line| unbound(line, bound).is_none()).collect();
    let null = |name: &[u8]| std::str::from_utf8(name).ok().filter(|n| missing.contains(n)).map(|_| b"null".to_vec());
    match ir::replace(kept.as_bytes(), &null) {
        Ok(out) => String::from_utf8(out).unwrap_or(kept),
        Err(_) => kept,
    }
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
    let module = Module::parse(ir);
    let found = ir::reach(&[&module], "nxm_sys", 0);
    let forward: HashSet<&str> = found
        .sinks
        .iter()
        .map(|(id, _)| match id {
            ir::Id::Global(name) | ir::Id::Local(_, name) => name.as_str(),
        })
        .filter(|name| *name != "nxm_sys")
        .collect();
    if forward.is_empty() {
        return ir.to_string();
    }
    // What cannot be inlined, or was asked not to be. Attribute groups
    // come after the functions that name them.
    const BLOCKING: [&str; 3] = [" noinline", " optnone", " naked"];
    let blocked_groups: HashSet<&str> = ir
        .lines()
        .filter_map(|line| line.strip_prefix("attributes ")?.split_once(" = "))
        .filter(|(_, body)| BLOCKING.iter().any(|a| body.contains(&format!("{a} "))))
        .map(|(group, _)| group)
        .collect();
    let mut out = String::with_capacity(ir.len() + 64);
    for line in ir.split_inclusive('\n') {
        let function = defined(line).filter(|d| d.kind == Kind::Function && forward.contains(d.name));
        if let Some((d, (_, close))) = function.and_then(|d| Some((ir::params(line)?, d)).map(|(p, d)| (d, p))) {
            let tail = &line[close..];
            let blocked = line[d.at..close].contains("...")
                || tail.split(' ').any(|w| w.starts_with('#') && blocked_groups.contains(w.trim_end()))
                || BLOCKING.iter().any(|a| tail.contains(a));
            if let (false, false, Some(brace)) = (blocked, line.contains(" alwaysinline"), line.rfind(" {")) {
                // Function attributes go before any metadata attachment.
                let cut = line[..brace].find(" !").unwrap_or(brace);
                out.push_str(&line[..cut]);
                out.push_str(" alwaysinline");
                out.push_str(&line[cut..]);
                continue;
            }
        } else if let Some(((start, end), _)) = ir::call(line) {
            let callee = &line[start..end];
            let target = module.resolve(callee);
            if target != callee && module.internal.contains(callee) && forward.contains(target.as_str()) {
                out.push_str(&line[..start]);
                out.push_str(&target);
                out.push_str(&line[end..]);
                continue;
            }
        }
        out.push_str(line);
    }
    out
}

/// How the functions of a program are compiled is said in attributes, on
/// the function or in a group it names, and four things are different in
/// the kernel's link.
///
/// Stack protectors are compiled out. The check they add compares a value
/// on the stack with one in the thread's control block, found through a
/// segment register that the kernel's code model takes to be the kernel's
/// own; and a failed check calls `__stack_chk_fail` by its plain name.
/// This is one of the protections a ring-0 image states it gives up.
///
/// So are retpolines, which a package may ask for (OpenSSH's configure
/// does, where the compiler has them). The compiler then emits its thunks
/// next to the program's code, in the kernel's text, where the kernel's
/// own check of its code (objtool) refuses them; the kernel brings its own
/// thunks and decides at boot whether to use them. The programs' indirect
/// calls are compiled as plain ones: a speculation mitigation a ring-0
/// image gives up along with the boundary it guarded.
///
/// The optimizer turns a loop that measures a wide string into a call to
/// `wcslen`, by that plain name, which nothing in the image defines: each
/// copy of the C library has its own under its prefix. It takes the width
/// of a wide character from the module's flag, which says two bytes here
/// (see the wchar_t flag above), so the loops it finds are over 16-bit
/// strings. The kernel's own code is built with this substitution off; so
/// is the programs'.
///
/// And with `stack16`: the kernel keeps its stack aligned to 8 bytes, and
/// in its link that is how every function is compiled, a program's
/// included. That is sound where everything a program calls is compiled
/// the same way. Where the C library is machine code (glibc) it is not:
/// GCC compiled it for the usual 16 bytes, and it stores to its stack with
/// instructions that fault on anything less (redis ended in
/// `__pthread_attr_copy`). So there every function of a program aligns its
/// own frame to 16 bytes, which also aligns the calls it makes.
///
/// What is added is added to every group; a function with no group at all
/// is not covered.
pub fn compiled_for_the_kernel(ir: &str, stack16: bool) -> String {
    const DROPPED: [&str; 3] = [" sspstrong ", " sspreq ", " ssp "];
    const RETPOLINES: [&str; 3] = ["+retpoline-indirect-calls", "+retpoline-indirect-branches", "+retpoline-external-thunk"];
    let mut out = String::with_capacity(ir.len() + 4096);
    for line in ir.split_inclusive('\n') {
        let group = line.starts_with("attributes #");
        if !group && !line.starts_with("define ") {
            out.push_str(line);
            continue;
        }
        let mut line = line.to_string();
        if line.contains("+retpoline-") {
            for feature in RETPOLINES {
                line = line.replace(&format!("{feature},"), "").replace(&format!(",{feature}"), "").replace(feature, "");
            }
        }
        for attribute in DROPPED {
            while line.contains(attribute) {
                line = line.replace(attribute, " ");
            }
        }
        if let Some((head, rest)) = line.split_once(" = { ").filter(|_| group) {
            let mut added = String::new();
            if stack16 && !rest.contains("alignstack") {
                added.push_str("alignstack=16 ");
            }
            if !rest.contains("\"no-builtin-wcslen\"") {
                added.push_str("\"no-builtin-wcslen\" ");
            }
            line = format!("{head} = {{ {added}{rest}");
        }
        out.push_str(&line);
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
            // One copy of the text at a time: each step's input is let go
            // as its output is made (LLVM's own library is 1.5 GB as text).
            let made = constructors(&ir)?;
            ir = made.replace("!\"wchar_size\", i32 4}", "!\"wchar_size\", i32 2}");
            drop(made);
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
            let count;
            (ir, count) = syscalls(&ir);
            eprintln!("ir-program: {count} inline system calls became calls");
            ir = forwarders(&ir);
            ir = no_dependent_libraries(&ir);
            ir = section_bounds(&ir)?.0;
            ir = sections_of_the_image(&ir);
            ir = symbol_versions(&ir)?;
            ir = place_data(&ir)?;
            ir = fixed_address(&ir);
            // LIBC_LINK is set where the C library is machine code (glibc).
            ir = compiled_for_the_kernel(&ir, std::env::var_os("LIBC_LINK").is_some());
            ir = libcalls(&ir, &defined_names(&ir))?;
            ir = dso_handle(&ir);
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
            // One copy of the text at a time, as in prepare.
            ir = undefine(&ir, &gone, with);
            ir = weak_undefined(&ir, &bound);
            let (mut labels, own);
            (ir, labels) = asm_labels(&ir, with);
            (ir, own) = asm_own(&ir, with);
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
    let mut ir = named_comdats(ir);
    ir = asm_bound(&ir, map);
    ir::rename(ir.as_bytes(), &|sigil, name| {
        if sigil == b'$' {
            (!name.is_empty() && !name.starts_with(own.as_bytes())).then(|| [with.as_bytes(), name].concat())
        } else {
            map.get(name).cloned()
        }
    })
}

/// A name another file defines, where assembly mentions it: bound as the
/// map says, like a mention in code. (Mesa's OpenGL entry points read the
/// dispatch library's thread-local `_glapi_tls_Current` from assembly and
/// from nowhere else; Qt's headers mention `qt_version_tag` only so.)
fn asm_bound(ir: &str, map: &HashMap<Vec<u8>, Vec<u8>>) -> String {
    let mut out = String::with_capacity(ir.len() + 64);
    for line in ir.split_inclusive('\n') {
        let mut at = 0;
        for (i, word) in asm_words(line) {
            if let Some(new) = map.get(word.as_bytes()) {
                out.push_str(&line[at..i]);
                out.push_str(&String::from_utf8_lossy(new));
                at = i + word.len();
            }
        }
        out.push_str(&line[at..]);
    }
    out
}

/// `comdat` without a name on a definition means the comdat named as the
/// definition is. The rename gives comdats the copy's prefix and symbols
/// what the map says, which for a name the file keeps to itself is nothing:
/// the two then no longer agree (boost's singletons in i2pd, internal and
/// in a comdat). So the name is written out first.
fn named_comdats(ir: &str) -> String {
    let mut out = String::with_capacity(ir.len() + 1024);
    for line in ir.split_inclusive('\n') {
        // The last ` comdat` of the line that is a word of its own and has
        // no name: what follows a definition's type and initializer.
        let at = line.rfind(" comdat").filter(|at| {
            let after = line.as_bytes().get(at + 7).copied();
            // Not inside a string (a quote in one is written \22).
            matches!(after, Some(b',' | b' ' | b'{' | b'\n') | None) && line[..*at].bytes().filter(|b| *b == b'"').count() % 2 == 0
        });
        match (defined(line).filter(|d| d.kind != Kind::Declared), at) {
            (Some(d), Some(at)) if at > d.at + d.name.len() => {
                out.push_str(&line[..at + 7]);
                out.push_str("($");
                out.push_str(d.token(line));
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
    let mut out = String::with_capacity(ir.len() + 1024);
    let mut declarations = String::new();
    for line in ir.split_inclusive('\n') {
        let own = defined(line).filter(|d| d.kind != Kind::Declared);
        let alias = own.as_ref().is_some_and(|d| d.kind == Kind::Alias);
        // An alias says what it is an alias of: `alias <type>, ptr @x`.
        let target = line.rfind("ptr @").filter(|_| alias).map(|at| at + 5);
        let mut done = 0;
        for name in ir::names(line.as_bytes()).unwrap_or_default() {
            let (text, start, end) = (&line[name.start..name.end], name.span().0 + 1, name.span().1);
            let defines = own.as_ref().is_some_and(|d| d.at == name.start);
            // The definition, its comdat wherever that is named, and what
            // an alias stands for.
            if !names.contains(text) || !(defines || name.sigil == b'$' || Some(start) == target) {
                continue;
            }
            if defines {
                let function = match target {
                    None => !line.starts_with('@'),
                    Some(at) => [" alias ", " ifunc "].iter().find_map(|k| line[..at].split_once(k)).is_some_and(|(_, ty)| ty.contains('(')),
                };
                if function {
                    declarations.push_str(&format!("declare void @\"{text}\"()\n"));
                } else {
                    let tls = line.split(' ').find(|w| w.starts_with("thread_local")).map(|w| format!("{w} ")).unwrap_or_default();
                    declarations.push_str(&format!("@\"{text}\" = external {tls}global i8\n"));
                }
            }
            out.push_str(&line[done..start]);
            out.push_str(&format!("\"{with}own.{text}\""));
            done = end;
        }
        out.push_str(&line[done..]);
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
    fn a_label_the_assembly_keeps_to_itself_is_the_units_own() {
        let ir = "module asm \"\\09.type _note,@object\"\n\
                  module asm \"_note:\"\n\
                  module asm \"\\09.size _note, .-_note\"\n\
                  module asm \"\\09.globl shared\"\n\
                  module asm \"shared:\"\n\
                  module asm \".Llocal:\"\n";
        let (out, names) = asm_labels(ir, "p1_");
        assert_eq!(names, ["_note", "shared"]);
        assert!(out.contains("module asm \"p1__note:\"\n"));
        assert!(out.contains("module asm \"\\09.size p1__note, .-p1__note\"\n"));
        assert!(out.contains("module asm \"\\09.globl p1_shared\"\n"));
        assert!(out.contains("module asm \"p1_shared:\"\n"));
        assert!(out.contains("module asm \".Llocal:\"\n"));
    }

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
    fn dladdr_of_a_name_of_the_files_own_is_the_file() {
        let ir = "define void @here() {\n  ret void\n}\n\
            define i32 @f(ptr %i, ptr %p) {\n\
            \x20 %a = call i32 @dladdr(ptr noundef @here, ptr noundef %i)\n\
            \x20 %b = call i32 @dladdr(ptr noundef %p, ptr noundef %i)\n\
            \x20 %c = call i32 @dladdr(ptr noundef @elsewhere, ptr noundef %i)\n\
            \x20 ret i32 %a\n}\n\
            declare i32 @dladdr(ptr, ptr)\n";
        let out = dl_descriptor(ir, "/lib/libx.so", &[]);
        assert!(out.contains("%a = call i32 @nxm_dladdr_own(ptr noundef @here, ptr noundef %i)"), "{out}");
        assert!(out.contains("%b = call i32 @dladdr(ptr noundef %p"), "{out}");
        assert!(out.contains("%c = call i32 @dladdr(ptr noundef @elsewhere"), "{out}");
        assert!(out.contains("define internal i32 @nxm_dladdr_own(ptr %0, ptr %1)"), "{out}");
        assert!(!dl_descriptor("define void @g() {\n  ret void\n}\n", "/lib/liby.so", &[]).contains("nxm_dladdr_own"));
    }

    #[test]
    fn assembly_mentions_of_another_files_name_are_bound() {
        let ir = "module asm \"\\09movq\\09_tls@GOTTPOFF(%rip), %rax\"\n\
                  module asm \"\\09.quad\\09tag@GOT\"\n\
                  declare void @f()\n";
        let map = HashMap::from([(b"_tls".to_vec(), b"nxu3__tls".to_vec()), (b"tag".to_vec(), b"nxu4_tag".to_vec())]);
        let out = String::from_utf8(bind(ir, &map, "nxu1_").unwrap()).unwrap();
        assert!(out.contains("module asm \"\\09movq\\09nxu3__tls@GOTTPOFF(%rip), %rax\"\n"), "{out}");
        assert!(out.contains("module asm \"\\09.quad\\09nxu4_tag@GOT\"\n"), "{out}");
    }

    #[test]
    fn labels_defined_in_assembly_get_the_prefix() {
        let ir = "define void @f() {\n\
                  \x20 store ptr @restorer, ptr %p\n\
                  \x20 tail call void asm sideeffect \"\\0Arestorer:\\0A\\09mov $$15,%rax\\0A\\09syscall\\0A1:\\09jmp 1b\\0Aother:\\0A\", \"~{dirflag}\"() #1\n\
                  }\n\
                  declare hidden void @restorer()\n";
        let (out, labels) = asm_labels(ir, "p1_");
        assert_eq!(labels, ["other", "restorer"]);
        assert!(out.contains("asm sideeffect \"\\0Ap1_restorer:\\0A\\09mov $$15,%rax\\0A\\09syscall\\0A1:\\09jmp 1b\\0Ap1_other:\\0A\", \"~{dirflag}\"()"));
        assert!(out.contains("store ptr @restorer, ptr %p"));
        assert_eq!(asm_labels("define void @f() {\n  ret void\n}\n", "p1_").1, Vec::<String>::new());
    }

    #[test]
    fn a_section_of_a_packages_own_name_is_the_images() {
        let ir = "define weak ptr @_Znwm(i64 %0) #3 section \"__lcxx_override\" comdat {\n@c = global i32 0, section \"OTHER\"\n";
        assert_eq!(sections_of_the_image(ir), "define weak ptr @_Znwm(i64 %0) #3 comdat {\n@c = global i32 0\n");
        let note = "@w = internal constant [3 x i8] c\"no\\00\", section \".gnu.warning.MD5Init\", align 1\n";
        assert_eq!(sections_of_the_image(note), "@w = internal constant [3 x i8] c\"no\\00\", align 1\n");
        let used = "@llvm.used = appending global [1 x ptr] [ptr @c], section \"llvm.metadata\"\n";
        assert_eq!(sections_of_the_image(used), used);
        let probe = "  call void asm sideeffect \"990: nop\\0A.pushsection .note.stapsdt,\\22?\\22,\\22note\\22\\0A.popsection\\0A.pushsection .stapsdt.base,\\22aG\\22,\\22progbits\\22,.stapsdt.base,comdat\\0A_.stapsdt.base: .space 1\\0A.popsection\", \"~{dirflag}\"()\n";
        let out = sections_of_the_image(probe);
        assert!(out.contains(".pushsection .note.stapsdt,\\22?\\22"), "{out}");
        assert!(out.contains(".pushsection .nxm_rodata,\\22aG\\22,\\22progbits\\22,.stapsdt.base,comdat"), "{out}");
        let qt = "module asm \"\\09.section .qtversion, \\22aG\\22, @progbits, qt_version_tag, comdat\"\nmodule asm \"\\09.section\\09.text.hot,\\22ax\\22\"\n";
        let out = sections_of_the_image(qt);
        assert!(out.contains("\\09.section .nxm_rodata, \\22aG\\22, @progbits, qt_version_tag, comdat"), "{out}");
        assert!(out.contains("\\09.section\\09.text.hot,\\22ax\\22"), "{out}");
        let stubs = "module asm \".section wtext,\\22awx\\22,@progbits\"\n";
        assert_eq!(sections_of_the_image(stubs), stubs);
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
        assert!(out.ends_with("@llvm.compiler.used = appending global [2 x ptr] [ptr @p1___start_X, ptr @p1___stop_X], section \"llvm.metadata\"\n"));
        let listed = format!("{ir}@llvm.compiler.used = appending global [1 x ptr] [ptr @other], section \"llvm.metadata\"\n");
        assert!(asm_own(&listed, "p1_").0.ends_with(
            "@llvm.compiler.used = appending global [3 x ptr] [ptr @other, ptr @p1___start_X, ptr @p1___stop_X], section \"llvm.metadata\"\n"
        ));
        assert!(out.contains("@other = internal global i8 0\n"));
        assert_eq!(asm_own("@x = internal global i8 0\n", "p1_").1, Vec::<String>::new());
        // An operand's modifier is not a mention of the module's `k`.
        let ir = "@k = internal global i8 0\ndefine void @f() {\n  call void asm \"rep;bsfl ${1:k}, ${0:k}\", \"\"()\n}\n";
        assert_eq!(asm_own(ir, "p1_").1, Vec::<String>::new());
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
    fn functions_are_compiled_as_the_kernel_link_needs() {
        let ir = "attributes #0 = { nounwind sspstrong uwtable \"x\"=\"ssp \" }\ndefine void @f() ssp {\n  ; sspstrong stays here\n";
        let out = compiled_for_the_kernel(ir, false);
        assert!(out.contains("attributes #0 = { \"no-builtin-wcslen\" nounwind uwtable \"x\"=\"ssp \" }\n"));
        assert!(out.contains("define void @f() {\n"));
        assert!(out.contains("; sspstrong stays here"));

        let ir = "attributes #0 = { \"target-features\"=\"+cx8,+retpoline-indirect-branches,+retpoline-indirect-calls,+sse2\" }\nattributes #1 = { \"no-builtin-wcslen\" \"target-features\"=\"+retpoline-indirect-calls\" }\n";
        let out = compiled_for_the_kernel(ir, false);
        assert!(out.contains("attributes #0 = { \"no-builtin-wcslen\" \"target-features\"=\"+cx8,+sse2\" }\n"));
        assert!(out.contains("attributes #1 = { \"no-builtin-wcslen\" \"target-features\"=\"\" }\n"));

        let ir = "define void @f() #0 {\n}\nattributes #0 = { nounwind }\nattributes #1 = { alignstack=32 cold }\n";
        let out = compiled_for_the_kernel(ir, true);
        assert!(out.contains("attributes #0 = { alignstack=16 \"no-builtin-wcslen\" nounwind }"));
        assert!(out.contains("attributes #1 = { \"no-builtin-wcslen\" alignstack=32 cold }"));
        assert_eq!(compiled_for_the_kernel(&out, true), out);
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
        let out = String::from_utf8(ir::rename(ir, &to).unwrap()).unwrap();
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

