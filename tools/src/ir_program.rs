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

use std::collections::HashSet;
use std::io::{Read, Write};

fn ident_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'-' | b'$' | b'.' | b'_')
}

/// Rewrite `@name`, `@"name"`, `$name` and `$"name"` for every name in
/// `rename`. Quoted strings and comments are copied through untouched.
pub fn prefix(ir: &[u8], rename: &HashSet<Vec<u8>>, with: &[u8]) -> Result<Vec<u8>, String> {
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
                if rename.contains(name) {
                    out.extend_from_slice(with);
                }
                out.extend_from_slice(name);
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

/// Replace `@llvm.global_ctors` and `@llvm.global_dtors` by `@nxm_ctors`
/// and `@nxm_dtors` with their lengths, which start.c declares.
pub fn constructors(ir: &str) -> Result<String, String> {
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
            out.push_str(&format!("@{name} = internal constant ["));
            out.push_str(rest);
            continue 'lines;
        }
        out.push_str(line);
    }
    for (which, (_, name)) in LISTS.iter().enumerate() {
        if counts[which].is_none() {
            out.push_str(&format!("@{name} = internal constant [0 x {{ i32, ptr, ptr }}] zeroinitializer\n"));
        }
        out.push_str(&format!("@{name}_count = internal constant i64 {}\n", counts[which].unwrap_or(0)));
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
                if !defined.contains(function.as_bytes()) {
                    return Err(format!(
                        "the program uses {} but its C library has no {function}",
                        &intrinsic[1..intrinsic.len() - 1]
                    ));
                }
                line = line.replace(&intrinsic, &format!("@{function}("));
            }
        }
        out.push_str(&line);
    }
    Ok(out)
}

pub fn main(args: &[String]) -> Result<(), String> {
    let [with, names] = args else {
        return Err("usage: nixamura ir-program <prefix> <file of names to rename> < in.ll > out.ll".into());
    };
    if with.is_empty() || !with.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') {
        return Err(format!("'{with}' is not a usable prefix"));
    }
    let mut rename: HashSet<Vec<u8>> = std::fs::read_to_string(names)
        .map_err(|e| format!("{names}: {e}"))?
        .lines()
        .filter(|l| !l.is_empty())
        .map(|l| l.as_bytes().to_vec())
        .collect();
    for name in ["nxm_ctors", "nxm_ctors_count", "nxm_dtors", "nxm_dtors_count"] {
        rename.insert(name.as_bytes().to_vec());
    }
    let mut ir = String::new();
    std::io::stdin().read_to_string(&mut ir).map_err(|e| e.to_string())?;
    let ir = constructors(&ir)?.replace("!\"wchar_size\", i32 4}", "!\"wchar_size\", i32 2}");
    let ir = libcalls(&ir, &rename)?;
    let out = prefix(ir.as_bytes(), &rename, with.as_bytes())?;
    std::io::stdout().write_all(&out).map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn math_intrinsics_call_the_programs_own_functions() {
        let defined: HashSet<Vec<u8>> = [&b"ceil"[..], b"floorf"].iter().map(|n| n.to_vec()).collect();
        let ir = "declare double @llvm.ceil.f64(double)\n  %a = tail call double @llvm.ceil.f64(double %x)\n  %b = call float @llvm.floor.f32(float %y)\n  %c = call double @llvm.sqrt.f64(double %x)\n";
        let out = libcalls(ir, &defined).unwrap();
        assert!(out.contains("declare double @llvm.ceil.f64(double)\n"));
        assert!(out.contains("%a = tail call double @ceil(double %x)\n"));
        assert!(out.contains("%b = call float @floorf(float %y)\n"));
        assert!(out.contains("@llvm.sqrt.f64"));
        assert!(libcalls("  %a = call double @llvm.log10.f64(double %x)\n", &defined).is_err());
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
        let out = String::from_utf8(prefix(ir, &names, b"p1_").unwrap()).unwrap();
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
