// SPDX-License-Identifier: GPL-2.0
//! `nixamura ir-prefix`: give every symbol a program module defines a name
//! of its own.
//!
//! A program module is linked into the kernel's LTO link with everything but
//! its entry point internal. Internal is not enough: the link produces one
//! object file, and inside one object a reference to `memset` binds to a
//! local symbol called `memset` if there is one. The kernel's own calls
//! would land in the program's C library. So each defined name gets a
//! prefix unique to the program. Names the module only declares are left
//! alone; those are the kernel's.
//!
//! The input is textual LLVM IR on stdin; the output goes to stdout.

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

pub fn main(args: &[String]) -> Result<(), String> {
    let [with, names] = args else {
        return Err("usage: nixamura ir-prefix <prefix> <file of names to rename> < in.ll > out.ll".into());
    };
    if with.is_empty() || !with.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') {
        return Err(format!("'{with}' is not a usable prefix"));
    }
    let rename: HashSet<Vec<u8>> = std::fs::read_to_string(names)
        .map_err(|e| format!("{names}: {e}"))?
        .lines()
        .filter(|l| !l.is_empty())
        .map(|l| l.as_bytes().to_vec())
        .collect();
    let mut ir = Vec::new();
    std::io::stdin().read_to_end(&mut ir).map_err(|e| e.to_string())?;
    let out = prefix(&ir, &rename, with.as_bytes())?;
    std::io::stdout().write_all(&out).map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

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
}
