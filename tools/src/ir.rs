// SPDX-License-Identifier: GPL-2.0
//! LLVM IR as text, read the one way everything here reads it.
//!
//! The tools work on `llvm-dis` output line by line: a definition is one
//! line (or opens with one), a name is `@name` or `@"name"`. This module is
//! that reading and nothing else:
//!
//!   names()    every `@name` and `$name` of a text, outside strings
//!   defined()  the name a line defines or declares, and as what
//!   Module     the functions of a module with the calls they make
//!   reach()    which arguments can arrive at one parameter of one function
//!
//! `reach` is the question every specialization of an image starts from. A
//! lookup done at run time is a call that takes the name to look up: the
//! kernel's entry takes a system call number, `dlopen` a file name. What a
//! closure can ask for is whatever can arrive at that argument, and it is
//! either a set of constants or open.

use std::collections::{BTreeSet, HashMap, HashSet};

pub fn ident_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'-' | b'$' | b'.' | b'_')
}

/// A name in a text: `text[start..end]` is the name without sigil or quotes.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Name {
    /// `@` for a symbol, `$` for a comdat.
    pub sigil: u8,
    pub start: usize,
    pub end: usize,
    pub quoted: bool,
}

impl Name {
    /// Where the whole token starts and ends, sigil and quotes included.
    pub fn span(&self) -> (usize, usize) {
        let q = self.quoted as usize;
        (self.start - 1 - q, self.end + q)
    }
}

/// Every `@name`, `@"name"`, `$name` and `$"name"` of `ir`, in order.
/// Quoted strings and comments are passed over: LLVM escapes a quote
/// inside a string as \22, so the next quote always closes it.
pub fn names(ir: &[u8]) -> Result<Vec<Name>, String> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < ir.len() {
        match ir[i] {
            b';' => i = ir[i..].iter().position(|&c| c == b'\n').map_or(ir.len(), |n| i + n),
            b'"' => {
                let close = ir[i + 1..].iter().position(|&c| c == b'"').ok_or("unterminated string in the module")?;
                i += close + 2;
            }
            sigil @ (b'@' | b'$') => {
                i += 1;
                if ir.get(i) == Some(&b'"') {
                    let close =
                        ir[i + 1..].iter().position(|&c| c == b'"').ok_or("unterminated quoted name in the module")?;
                    out.push(Name { sigil, start: i + 1, end: i + 1 + close, quoted: true });
                    i += close + 2;
                } else {
                    let len = ir[i..].iter().take_while(|&&c| ident_byte(c)).count();
                    out.push(Name { sigil, start: i, end: i + len, quoted: false });
                    i += len;
                }
            }
            _ => i += 1,
        }
    }
    Ok(out)
}

/// `ir` with each name replaced by what `to` gives for it (None: kept).
/// The replacement stands for the name alone: sigil and quotes stay.
pub fn rename(ir: &[u8], to: &dyn Fn(u8, &[u8]) -> Option<Vec<u8>>) -> Result<Vec<u8>, String> {
    splice(ir, &|name| to(name.sigil, &ir[name.start..name.end]).map(|new| ((name.start, name.end), new)))
}

/// `ir` with each symbol `to` gives a text for replaced by that text,
/// sigil and quotes included: a name that becomes a value (`null`).
pub fn replace(ir: &[u8], to: &dyn Fn(&[u8]) -> Option<Vec<u8>>) -> Result<Vec<u8>, String> {
    splice(ir, &|name| if name.sigil == b'@' { to(&ir[name.start..name.end]).map(|new| (name.span(), new)) } else { None })
}

fn splice(ir: &[u8], to: &dyn Fn(&Name) -> Option<((usize, usize), Vec<u8>)>) -> Result<Vec<u8>, String> {
    let mut out = Vec::with_capacity(ir.len() + ir.len() / 8);
    let mut done = 0;
    for name in names(ir)? {
        if let Some(((start, end), new)) = to(&name) {
            out.extend_from_slice(&ir[done..start]);
            out.extend_from_slice(&new);
            done = end;
        }
    }
    out.extend_from_slice(&ir[done..]);
    Ok(out)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    /// `define`
    Function,
    /// `@x = ... global|constant ...` with a value
    Variable,
    /// `@x = ... alias|ifunc ...`
    Alias,
    /// `declare`, or a variable that is `external` or `extern_weak`
    Declared,
}

/// What one line defines or declares.
#[derive(Debug, PartialEq)]
pub struct Defined<'a> {
    pub name: &'a str,
    pub kind: Kind,
    /// Where the name starts in the line (after sigil and quote).
    pub at: usize,
    /// The words before the name (`define`) or after ` = ` up to the kind
    /// word (a variable): linkage, visibility, thread_local and the like.
    pub words: &'a str,
}

impl Defined<'_> {
    pub fn has(&self, word: &str) -> bool {
        self.words.split(' ').any(|w| w == word)
    }
    pub fn weak_reference(&self) -> bool {
        self.kind == Kind::Declared && self.has("extern_weak")
    }
    /// The name as the line writes it, with its quotes if it has them.
    pub fn token<'a>(&self, line: &'a str) -> &'a str {
        let q = (line.as_bytes()[self.at - 1] == b'"') as usize;
        &line[self.at - q..self.at + self.name.len() + q]
    }
}

fn name_at(line: &str, at: usize) -> Option<(usize, usize)> {
    let rest = &line[at..];
    match rest.strip_prefix('"') {
        Some(quoted) => quoted.find('"').map(|end| (at + 1, at + 1 + end)),
        None => {
            let len = rest.bytes().take_while(|&b| ident_byte(b)).count();
            (len > 0).then_some((at, at + len))
        }
    }
}

/// The name a line defines or declares: a `define`, a `declare`, or a line
/// that opens with `@name = `.
pub fn defined(line: &str) -> Option<Defined<'_>> {
    if line.starts_with("define ") || line.starts_with("declare ") {
        let sigil = line.find(" @")? + 1;
        let (start, end) = name_at(line, sigil + 1)?;
        let kind = if line.starts_with("define ") { Kind::Function } else { Kind::Declared };
        let words = &line[line.find(' ')? + 1..sigil];
        return Some(Defined { name: &line[start..end], kind, at: start, words });
    }
    if !line.starts_with('@') {
        return None;
    }
    let (start, end) = name_at(line, 1)?;
    let after = end + (line.as_bytes()[1] == b'"') as usize;
    let value = line[after..].strip_prefix(" = ")?;
    let mut kind = None;
    let mut len = 0;
    for word in value.split(' ') {
        kind = match word {
            "global" | "constant" => Some(Kind::Variable),
            "alias" | "ifunc" => Some(Kind::Alias),
            _ => None,
        };
        if kind.is_some() {
            break;
        }
        len += word.len() + 1;
    }
    let words = value.get(..len.saturating_sub(1)).unwrap_or("");
    let mut d = Defined { name: &line[start..end], kind: kind?, at: start, words };
    if d.kind == Kind::Variable && (d.has("external") || d.has("extern_weak")) {
        d.kind = Kind::Declared;
    }
    Some(d)
}

/// The text of a bitcode file.
pub fn disassemble(file: &str) -> Result<String, String> {
    let out = std::process::Command::new("llvm-dis").args(["-o", "-", file]).output().map_err(|e| format!("llvm-dis: {e}"))?;
    if !out.status.success() {
        return Err(format!("llvm-dis {file}: {}", String::from_utf8_lossy(&out.stderr)));
    }
    String::from_utf8(out.stdout).map_err(|e| format!("{file}: {e}"))
}

/// Split at commas that are outside every bracket and string.
pub fn split_top(s: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut depth = 0i32;
    let mut start = 0;
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'"' => i += 1 + s[i + 1..].find('"').unwrap_or(0),
            b'(' | b'[' | b'{' | b'<' => depth += 1,
            b')' | b']' | b'}' | b'>' => depth -= 1,
            b',' if depth == 0 => {
                out.push(s[start..i].trim());
                start = i + 1;
            }
            _ => {}
        }
        i += 1;
    }
    if !s[start..].trim().is_empty() {
        out.push(s[start..].trim());
    }
    out
}

/// The parenthesized list that opens at `open`, and where it closes.
pub fn list_at(line: &str, open: usize) -> Option<(&str, usize)> {
    let mut depth = 0;
    for (i, b) in line.bytes().enumerate().skip(open) {
        match b {
            b'(' => depth += 1,
            b')' => {
                depth -= 1;
                if depth == 0 {
                    return Some((&line[open + 1..i], i));
                }
            }
            _ => {}
        }
    }
    None
}

/// The parameters of a `define` line, by the names its body uses.
pub fn params(define: &str) -> Option<(Vec<String>, usize)> {
    let d = defined(define)?;
    let open = d.at + define[d.at..].find('(')?;
    let (list, close) = list_at(define, open)?;
    let params = split_top(list)
        .iter()
        .enumerate()
        .map(|(n, piece)| match piece.rsplit(' ').next() {
            Some(named) if named.starts_with('%') => named.to_string(),
            _ => format!("%{n}"),
        })
        .filter(|p| p != "%...")
        .collect();
    Some((params, close))
}

/// A call or invoke on a line: where the callee's name is, and the last
/// word of each argument (`@name`, `%name`, a literal, or "" for an
/// expression).
pub fn call(line: &str) -> Option<((usize, usize), Vec<String>)> {
    let at = ["call ", "invoke "].iter().find_map(|k| line.find(k))?;
    let start = at + line[at..].find(" @")? + 2;
    let len = line[start..].bytes().take_while(|&b| ident_byte(b)).count();
    if len == 0 || line.as_bytes().get(start + len) != Some(&b'(') {
        return None;
    }
    let (list, _) = list_at(line, start + len)?;
    let word = |arg: &&str| if arg.contains('(') { String::new() } else { arg.rsplit(' ').next().unwrap_or("").to_string() };
    Some(((start, start + len), split_top(list).iter().map(word).collect()))
}

pub struct Call {
    pub callee: String,
    pub args: Vec<String>,
}

#[derive(Default)]
pub struct Function {
    pub params: Vec<String>,
    pub calls: Vec<Call>,
}

/// What the analyses keep of one module.
#[derive(Default)]
pub struct Module {
    pub functions: HashMap<String, Function>,
    /// Functions and aliases no other module can name.
    pub internal: HashSet<String>,
    /// The text of each constant C string.
    pub strings: HashMap<String, String>,
    pub aliases: HashMap<String, String>,
    /// Names used as a value: anywhere but as the callee of a call, on a
    /// declaration, or as the name a line defines.
    pub taken: HashSet<String>,
}

/// `c"..."` with LLVM's \XX escapes, up to the first NUL.
fn c_string(text: &str) -> Option<String> {
    let at = text.find("c\"")? + 2;
    let end = at + text[at..].find('"')?;
    let bytes = text[at..end].as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\\' {
            let value = u8::from_str_radix(text[at..end].get(i + 1..i + 3)?, 16).ok()?;
            if value == 0 {
                break;
            }
            out.push(value);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

impl Module {
    pub fn parse(text: &str) -> Module {
        let mut module = Module::default();
        let mut current: Option<String> = None;
        for line in text.lines() {
            if line == "}" {
                current = None;
                continue;
            }
            match defined(line) {
                Some(d) if d.kind == Kind::Alias => {
                    if let Some(target) = line.rsplit(" @").next() {
                        module.aliases.insert(d.name.to_string(), target.trim().trim_matches('"').to_string());
                        if d.has("internal") || d.has("private") {
                            module.internal.insert(d.name.to_string());
                        }
                    }
                }
                Some(d) if d.kind == Kind::Variable => {
                    if line.contains(" x i8] c\"") {
                        if let Some(s) = c_string(&line[d.at..]) {
                            module.strings.insert(d.name.to_string(), s);
                        }
                    }
                }
                Some(d) if d.kind == Kind::Function => {
                    let Some((params, _)) = params(line) else { continue };
                    if d.has("internal") || d.has("private") {
                        module.internal.insert(d.name.to_string());
                    }
                    module.functions.insert(d.name.to_string(), Function { params, calls: Vec::new() });
                    current = Some(d.name.to_string());
                }
                Some(_) => {}
                None => {
                    let Some(function) = current.as_ref().and_then(|name| module.functions.get_mut(name)) else { continue };
                    if let Some(((start, end), args)) = call(line) {
                        function.calls.push(Call { callee: line[start..end].to_string(), args });
                    }
                }
            }
        }
        for line in text.lines() {
            let d = defined(line);
            if line.starts_with(';') || d.as_ref().is_some_and(|d| d.kind == Kind::Declared && line.starts_with("declare ")) {
                continue;
            }
            // A `define` line names itself and no value; an alias is
            // another name for what it names (reach() follows it).
            if d.as_ref().is_some_and(|d| matches!(d.kind, Kind::Function | Kind::Alias)) {
                continue;
            }
            let own = d.map(|d| d.at);
            let Ok(found) = names(line.as_bytes()) else { continue };
            for name in found.iter().filter(|n| n.sigil == b'@' && n.end > n.start) {
                let called = line[name.span().1..].starts_with('(');
                if !called && Some(name.start) != own {
                    module.taken.insert(line[name.start..name.end].to_string());
                }
            }
        }
        module
    }

    /// The function a name stands for, through aliases.
    pub fn resolve(&self, name: &str) -> String {
        let mut name = name.to_string();
        for _ in 0..8 {
            match self.aliases.get(&name) {
                Some(target) => name = target.clone(),
                None => break,
            }
        }
        name
    }
}

/// A function of a set of modules: one visible to all of them is found by
/// name, as a loader finds it; one a module keeps to itself is that
/// module's.
#[derive(Clone, PartialEq, Eq, Hash, Debug, PartialOrd, Ord)]
pub enum Id {
    Global(String),
    Local(usize, String),
}

/// One place an argument arrives from.
#[derive(Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Arrival {
    /// The module and function the call is in, and what it calls.
    pub module: usize,
    pub caller: String,
    pub callee: String,
    /// The argument's last word, or None where the call has no such
    /// argument.
    pub arg: Option<String>,
}

#[derive(Default)]
pub struct Reach {
    /// The function asked about and every function that hands a parameter
    /// of its own on to it, each with which parameter.
    pub sinks: HashSet<(Id, usize)>,
    /// Every argument that arrives and is not such a parameter.
    pub arrivals: BTreeSet<Arrival>,
    /// Sinks whose address is taken: they can be called from anywhere.
    pub escaped: BTreeSet<String>,
}

/// What can arrive at parameter `index` of the function `sink`: followed
/// back from each call through every function that passes a parameter of
/// its own along, to arguments that are something else.
pub fn reach(modules: &[&Module], sink: &str, index: usize) -> Reach {
    let id = |m: usize, name: &str| -> Id {
        let name = modules[m].resolve(name);
        if modules[m].internal.contains(&name) {
            Id::Local(m, name)
        } else {
            Id::Global(name)
        }
    };
    let mut out = Reach::default();
    out.sinks.insert((Id::Global(sink.to_string()), index));
    loop {
        let mut grew = false;
        for (m, module) in modules.iter().enumerate() {
            for (name, function) in &module.functions {
                for call in &function.calls {
                    let callee = id(m, &call.callee);
                    let wanted: Vec<usize> = out.sinks.iter().filter(|(s, _)| *s == callee).map(|(_, k)| *k).collect();
                    for k in wanted {
                        let arg = call.args.get(k);
                        match arg.and_then(|arg| function.params.iter().position(|p| p == arg)) {
                            Some(j) => grew |= out.sinks.insert((id(m, name), j)),
                            None => {
                                out.arrivals.insert(Arrival {
                                    module: m,
                                    caller: name.clone(),
                                    callee: call.callee.clone(),
                                    arg: arg.cloned(),
                                });
                            }
                        }
                    }
                }
            }
        }
        // Another module calls a function by any name it is exported under.
        for (m, module) in modules.iter().enumerate() {
            for alias in module.aliases.keys().filter(|a| !module.internal.contains(*a)) {
                let target = id(m, alias);
                let wanted: Vec<usize> = out.sinks.iter().filter(|(s, _)| *s == target).map(|(_, k)| *k).collect();
                for k in wanted {
                    grew |= out.sinks.insert((Id::Global(alias.clone()), k));
                }
            }
        }
        if !grew {
            break;
        }
    }
    for (m, module) in modules.iter().enumerate() {
        for name in &module.taken {
            let taken = id(m, name);
            if out.sinks.iter().any(|(s, _)| *s == taken) {
                out.escaped.insert(name.clone());
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_are_found_outside_strings_and_comments() {
        let ir = b"@a = global ptr @\"b c\", comdat($d) ; @no\n@e = constant [3 x i8] c\"@f\\00\"\n";
        let found: Vec<&[u8]> = names(ir).unwrap().iter().map(|n| &ir[n.start..n.end]).collect();
        assert_eq!(found, [&b"a"[..], b"b c", b"d", b"e"]);
        let out = rename(ir, &|sigil, name| (sigil == b'@' && name == b"b c").then(|| b"x".to_vec())).unwrap();
        assert!(out.starts_with(b"@a = global ptr @\"x\", comdat($d)"));
    }

    #[test]
    fn a_line_says_what_it_defines() {
        let d = defined("define internal fastcc i32 @f(ptr %0) #1 {").unwrap();
        assert_eq!((d.name, d.kind), ("f", Kind::Function));
        assert!(d.has("internal"));
        let d = defined("@\"a b\" = weak_odr hidden thread_local(initialexec) global i32 0, align 4").unwrap();
        assert_eq!((d.name, d.kind), ("a b", Kind::Variable));
        assert!(d.has("hidden") && !d.has("global"));
        let d = defined("@x = extern_weak global i8").unwrap();
        assert!(d.kind == Kind::Declared && d.weak_reference());
        assert_eq!(defined("@y = internal alias i8, ptr @x").unwrap().kind, Kind::Alias);
        assert_eq!(defined("@z = constant i32 1").unwrap().words, "");
        assert_eq!(defined("declare extern_weak void @w()").unwrap().name, "w");
        assert!(defined("  %1 = call i32 @f()").is_none());
        assert!(defined("@llvm.used = appending global [1 x ptr] [ptr @f]").is_some());
    }

    #[test]
    fn an_argument_is_followed_through_any_parameter() {
        let text = "define i64 @helper(i32 %fd, i64 %nr) {\n\
            \x20 %r = call i64 @sink(i64 %nr, i32 %fd)\n\
            \x20 ret i64 %r\n\
            }\n\
            define void @user(i64 %x) {\n\
            \x20 %a = call i64 @helper(i32 3, i64 60)\n\
            \x20 %b = invoke i64 @helper(i32 3, i64 %x)\n\
            \x20 %c = call i64 @helper(i32 3, i64 %a)\n\
            \x20 ret void\n\
            }\n\
            @table = constant ptr @helper\n\
            @other = alias i64 (i32, i64), ptr @helper\n";
        let module = Module::parse(text);
        let elsewhere = Module::parse("define void @far() {\n  %a = call i64 @other(i32 1, i64 39)\n  ret void\n}\n");
        let r = reach(&[&module, &elsewhere], "sink", 0);
        assert!(r.sinks.contains(&(Id::Global("helper".into()), 1)));
        assert!(r.sinks.contains(&(Id::Global("user".into()), 0)));
        let args: Vec<&str> = r.arrivals.iter().filter_map(|a| a.arg.as_deref()).collect();
        assert_eq!(args, ["%a", "60", "39"]);
        assert_eq!(r.escaped.iter().collect::<Vec<_>>(), ["helper"]);
    }
}
