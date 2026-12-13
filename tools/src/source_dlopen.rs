//! Which shared objects a projected program can ask `dlopen` for.
//!
//!   nixamura source-dlopen <module.ll>...
//!
//! The modules are those of one program: its own, its libraries', and the
//! objects already taken for dlopen. Out comes a line `name <text>` for
//! every file name the code passes to `dlopen` as a constant, and a line
//! `open <why>` for every call that passes a name computed at run time; if
//! there is one, any shared object the program can find may be loaded.
//!
//! A name is known when the call's argument is a string constant, or a
//! parameter of the calling function whose own callers are then looked at
//! in turn (systemd reaches dlopen through a helper that takes the name).
//! Across modules a function is found by name, as the loader finds it.
//! Anything else, and any use of dlopen or of such a helper other than
//! calling it, is "open".

use std::collections::{BTreeSet, HashMap, HashSet};

#[derive(Clone, PartialEq, Eq, Hash, Debug)]
enum Id {
    /// Visible to other modules: found by name.
    Global(String),
    /// A function of one module only.
    Local(usize, String),
}

struct Call {
    callee: String,
    /// The last word of each argument: `@name`, `%name`, `null`, or "" for
    /// an expression.
    args: Vec<String>,
}

#[derive(Default)]
struct Function {
    params: Vec<String>,
    calls: Vec<Call>,
}

/// What the analysis keeps of one module.
#[derive(Default)]
pub struct Module {
    functions: HashMap<String, Function>,
    internal: HashSet<String>,
    strings: HashMap<String, String>,
    aliases: HashMap<String, String>,
    /// Names used as a value: anywhere but as the callee of a call, on a
    /// declaration, or as the name a line defines.
    taken: HashSet<String>,
}

fn ident_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'-' | b'$' | b'.' | b'_')
}

/// Split at commas that are outside every bracket.
fn split_top(s: &str) -> Vec<&str> {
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
fn list_at(line: &str, open: usize) -> Option<(&str, usize)> {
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

fn last_word(arg: &str) -> String {
    if arg.contains('(') {
        return String::new();
    }
    arg.rsplit(' ').next().unwrap_or("").to_string()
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

pub fn parse(text: &str) -> Module {
    let mut module = Module::default();
    let mut current: Option<String> = None;
    for line in text.lines() {
        if let Some(rest) = line.strip_prefix('@') {
            let Some((name, value)) = rest.split_once(" = ") else { continue };
            let name = name.trim_matches('"');
            if value.contains(" alias ") || value.starts_with("alias ") {
                if let Some(target) = value.rsplit(" @").next() {
                    module.aliases.insert(name.to_string(), target.trim().trim_matches('"').to_string());
                }
            } else if value.contains(" constant [") && value.contains(" x i8] c\"") {
                if let Some(s) = c_string(value) {
                    module.strings.insert(name.to_string(), s);
                }
            }
        } else if line.starts_with("define ") {
            let Some(at) = line.find(" @") else { continue };
            let Some(open) = line[at..].find('(').map(|i| at + i) else { continue };
            let name = line[at + 2..open].trim_matches('"').to_string();
            let Some((list, _)) = list_at(line, open) else { continue };
            let params = split_top(list)
                .iter()
                .enumerate()
                .map(|(n, piece)| match piece.rsplit(' ').next() {
                    Some(named) if named.starts_with('%') => named.to_string(),
                    _ => format!("%{n}"),
                })
                .filter(|p| p != "%...")
                .collect();
            if line[..at].split(' ').any(|w| w == "internal" || w == "private") {
                module.internal.insert(name.clone());
            }
            module.functions.insert(name.clone(), Function { params, calls: Vec::new() });
            current = Some(name);
        } else if line == "}" {
            current = None;
        } else if let Some(function) = current.as_ref().and_then(|name| module.functions.get_mut(name)) {
            let Some(call) = ["call ", "invoke "].iter().find_map(|k| line.find(k)) else { continue };
            let Some(at) = line[call..].find(" @").map(|i| call + i + 2) else { continue };
            let len = line[at..].bytes().take_while(|&b| ident_byte(b)).count();
            if len == 0 || line.as_bytes().get(at + len) != Some(&b'(') {
                continue;
            }
            let Some((list, _)) = list_at(line, at + len) else { continue };
            function
                .calls
                .push(Call { callee: line[at..at + len].to_string(), args: split_top(list).iter().map(|a| last_word(a)).collect() });
        }
    }
    for line in text.lines() {
        if line.starts_with("declare ") || line.starts_with(';') {
            continue;
        }
        let body = if line.starts_with("define ") { "" } else { line };
        let mut rest = body;
        while let Some(at) = rest.find('@') {
            let end = rest[at + 1..].bytes().position(|b| !ident_byte(b)).map_or(rest.len(), |i| at + 1 + i);
            let name = &rest[at + 1..end];
            let called = rest[end..].starts_with('(');
            let defines = line.starts_with('@') && std::ptr::eq(rest, body) && at == 0;
            if !called && !defines && !name.is_empty() {
                module.taken.insert(name.to_string());
            }
            rest = &rest[end..];
        }
    }
    // Only functions that call something matter from here on.
    module.functions.retain(|_, f| !f.calls.is_empty());
    module
}

#[derive(Default, Debug, PartialEq)]
pub struct Targets {
    pub names: BTreeSet<String>,
    pub open: BTreeSet<String>,
}

pub fn analyze(texts: Vec<String>) -> Targets {
    let modules: Vec<Module> = texts.iter().map(|t| parse(t)).collect();
    analyze_parsed(&modules.iter().collect::<Vec<_>>())
}

/// The same over modules already read (`parse`).
pub fn analyze_parsed(modules: &[&Module]) -> Targets {
    let resolve = |m: usize, name: &str| -> Id {
        let module = &modules[m];
        let mut name = name.to_string();
        for _ in 0..8 {
            match module.aliases.get(&name) {
                Some(target) => name = target.clone(),
                None => break,
            }
        }
        if module.internal.contains(&name) {
            Id::Local(m, name)
        } else {
            Id::Global(name)
        }
    };
    let mut out = Targets::default();
    // (function, which argument is the file name)
    let mut sinks: HashSet<(Id, usize)> = HashSet::new();
    sinks.insert((Id::Global("dlopen".to_string()), 0));
    loop {
        let mut grew = false;
        for (m, module) in modules.iter().enumerate() {
            for (name, function) in &module.functions {
                let me = resolve(m, name);
                for call in &function.calls {
                    let callee = resolve(m, &call.callee);
                    let wanted: Vec<usize> = sinks.iter().filter(|(id, _)| *id == callee).map(|(_, k)| *k).collect();
                    for k in wanted {
                        let Some(arg) = call.args.get(k) else {
                            out.open.insert(format!("{name} calls {} without its file name argument", call.callee));
                            continue;
                        };
                        if arg == "null" {
                            // The program itself.
                        } else if let Some(text) = arg.strip_prefix('@').and_then(|g| module.strings.get(g.trim_matches('"'))) {
                            out.names.insert(text.clone());
                        } else if let Some(j) = function.params.iter().position(|p| p == arg) {
                            grew |= sinks.insert((me.clone(), j));
                        } else {
                            out.open.insert(format!("{name} passes {} a file name computed at run time", call.callee));
                        }
                    }
                }
            }
        }
        if !grew {
            break;
        }
    }
    // dlopen, or a function that hands its argument to it, used as a value.
    for (m, module) in modules.iter().enumerate() {
        for name in &module.taken {
            let id = resolve(m, name);
            if sinks.iter().any(|(sink, _)| *sink == id) {
                out.open.insert(format!("the address of {name}, which loads a shared object, is taken"));
            }
        }
    }
    out
}

pub fn main(args: &[String]) -> Result<(), String> {
    if args.is_empty() {
        return Err("usage: nixamura source-dlopen <module.ll>...".into());
    }
    let mut texts = Vec::new();
    for path in args {
        texts.push(std::fs::read_to_string(path).map_err(|e| format!("{path}: {e}"))?);
    }
    let targets = analyze(texts);
    for name in &targets.names {
        println!("name {name}");
    }
    for why in &targets.open {
        println!("open {why}");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const LIBRARY: &str = "@.str = private unnamed_addr constant [13 x i8] c\"libkmod.so.2\\00\", align 1\n\
        @.str.1 = private unnamed_addr constant [9 x i8] c\"libz.so\\00\", align 1\n\
        define i32 @helper(ptr %0, ptr noundef %1, i32 %2, ...) {\n\
        \x20 %8 = tail call ptr @dlopen(ptr noundef %1, i32 noundef 4098) #84\n\
        \x20 ret i32 0\n\
        }\n\
        define internal void @kmod() {\n\
        \x20 %1 = tail call i32 (ptr, ptr, i32, ...) @helper(ptr noundef nonnull @dl, ptr noundef nonnull @.str, i32 noundef 7, ptr @sym)\n\
        \x20 %2 = call ptr @dlopen(ptr null, i32 2)\n\
        \x20 ret void\n\
        }\n\
        declare ptr @dlopen(ptr, i32)\n";

    #[test]
    fn constant_names_are_followed_through_helpers_and_modules() {
        let program = "@.name = private constant [9 x i8] c\"libz.so\\00\"\n\
            define i32 @main() {\n\
            \x20 %1 = call i32 (ptr, ptr, i32, ...) @helper(ptr null, ptr @.name, i32 1)\n\
            \x20 ret i32 0\n\
            }\n";
        let targets = analyze(vec![LIBRARY.to_string(), program.to_string()]);
        assert!(targets.open.is_empty(), "{targets:?}");
        assert_eq!(targets.names.iter().collect::<Vec<_>>(), ["libkmod.so.2", "libz.so"]);
    }

    #[test]
    fn a_computed_name_or_an_escaping_loader_is_open() {
        let computed = "define void @load(ptr %p) {\n  %n = load ptr, ptr %p\n  %h = call ptr @dlopen(ptr %n, i32 1)\n  ret void\n}\n";
        assert_eq!(analyze(vec![computed.to_string()]).open.len(), 1);
        let escaping = format!("{LIBRARY}@table = global ptr @helper\n");
        assert_eq!(
            analyze(vec![escaping]).open.iter().collect::<Vec<_>>(),
            ["the address of helper, which loads a shared object, is taken"]
        );
        let none = "define void @f() {\n  ret void\n}\n";
        assert_eq!(analyze(vec![none.to_string()]), Targets::default());
    }
}
