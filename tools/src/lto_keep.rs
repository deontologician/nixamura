// SPDX-License-Identifier: GPL-2.0
//! Names the kernel's LTO link must keep visible.
//!
//!   nixamura lto-keep <nm> <seed-file>... > .nixamura-keep     (run in the build tree)
//!
//! The LTO unit is every C file of the kernel. What can refer to it from
//! outside is the assembly linked next to it and the linker script; this lists
//! every name those mention. Seed files add names found the hard way (a link
//! that failed with an undefined symbol), one per line.

use std::collections::BTreeSet;
use std::fs;
use std::io::{Read, Write};
use std::path::Path;
use std::process::Command;

use crate::gen::py;

/// LLVM bitcode starts with these bytes; anything else is machine code.
const BITCODE_MAGIC: &[u8] = b"BC\xc0\xde";

/// Run a program and return what it wrote to standard output.
fn output(program: &str, args: &[&str]) -> Result<(String, bool), String> {
    let output = Command::new(program).args(args).output().map_err(|error| format!("{program}: {error}"))?;
    Ok((String::from_utf8_lossy(&output.stdout).into_owned(), output.status.success()))
}

/// Every `[A-Za-z_.$][\w.$]*` in `text`: the names a linker script mentions.
fn names(text: &str) -> impl Iterator<Item = &str> {
    let starts = |c: char| c.is_ascii_alphabetic() || matches!(c, '_' | '.' | '$');
    let continues = |c: char| py::is_word(c) || matches!(c, '.' | '$');
    let mut rest = text;
    std::iter::from_fn(move || {
        let start = rest.find(starts)?;
        let name = &rest[start..];
        let len = name.find(|c| !continues(c)).unwrap_or(name.len());
        rest = &name[len..];
        Some(&name[..len])
    })
}

pub fn main(args: &[String]) -> Result<(), String> {
    let Some((nm, seeds)) = args.split_first() else {
        return Err("usage: nixamura lto-keep <nm> <seed-file>...".into());
    };
    let mut members = Vec::new();
    for archive in ["vmlinux.a", "lib/lib.a", "arch/x86/lib/lib.a"] {
        if Path::new(archive).exists() {
            let (listing, ok) = output("llvm-ar", &["t", archive])?;
            if !ok {
                return Err(format!("llvm-ar t {archive} failed"));
            }
            members.extend(py::split(&listing).map(String::from));
        }
    }
    let mut native = Vec::new();
    for member in &members {
        let mut magic = Vec::new();
        let file = fs::File::open(member).map_err(|error| format!("{member}: {error}"))?;
        file.take(4).read_to_end(&mut magic).map_err(|error| format!("{member}: {error}"))?;
        if magic != BITCODE_MAGIC {
            native.push(member.as_str());
        }
    }
    let mut keep = BTreeSet::new();
    // In batches, to stay under the limit on a command line's length.
    for batch in native.chunks(200) {
        let mut nm_args = vec!["-u", "--no-sort"];
        nm_args.extend(batch);
        // nm's exit status is not checked: it complains about objects without
        // symbols and still lists the rest.
        let (listing, _) = output(nm, &nm_args)?;
        for line in py::splitlines(&listing) {
            let fields: Vec<&str> = py::split(line).collect();
            // Undefined, or weak: "U", "w" or "v".
            if fields.len() == 2 && "Uwv".contains(fields[0]) {
                keep.insert(fields[1].to_string());
            }
        }
    }
    let script = "arch/x86/kernel/vmlinux.lds";
    let text = fs::read_to_string(script).map_err(|error| format!("{script}: {error}"))?;
    keep.extend(names(&text).map(String::from));
    for seed in seeds {
        let text = fs::read_to_string(seed).map_err(|error| format!("{seed}: {error}"))?;
        for line in text.split_inclusive('\n') {
            if !py::strip(line).is_empty() && !line.starts_with('#') {
                keep.insert(py::strip(line).to_string());
            }
        }
    }
    eprintln!(
        "lto_keep: {} objects, {} of them machine code, {} names kept",
        members.len(),
        native.len(),
        keep.len()
    );
    let mut out = keep.into_iter().collect::<Vec<_>>().join("\n");
    out.push('\n');
    std::io::stdout().write_all(out.as_bytes()).map_err(|error| format!("stdout: {error}"))
}

#[cfg(test)]
mod tests {
    use super::names;

    #[test]
    fn linker_script_names() {
        let text = "SECTIONS { . = ALIGN(4096); .text : { *(.text .text.*) _etext = .; } 9abc $x.y }";
        let found: Vec<&str> = names(text).collect();
        assert_eq!(
            found,
            ["SECTIONS", ".", "ALIGN", ".text", ".text", ".text.", "_etext", ".", "abc", "$x.y"]
        );
    }
}
