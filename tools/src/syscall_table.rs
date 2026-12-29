// SPDX-License-Identifier: GPL-2.0
//! List the x86-64 system calls of a kernel tree with their argument counts.
//!
//!   nixamura syscall-table <kernel-source> > syscalls.tsv
//!   nixamura syscall-table --prune <keep-file> <syscall_64.tbl>
//!
//! Each line of syscalls.tsv: number, argument count, name, entry point.
//!
//! --prune rewrites a kernel tree's table in place for one closure: every
//! 64-bit call whose number is not in the keep file gets the entry point
//! sys_nixamura_removed (kernel/nixamura/strict.c). A keep file holding the
//! word "all" leaves the table alone.
//!
//! The argument count comes from the SYSCALL_DEFINEn that defines the entry
//! point; where several definitions exist (per-architecture variants), the
//! largest is used, so the extractor never ignores an argument that the
//! kernel reads.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::Write;
use std::path::Path;


const DIRS: [&str; 12] =
    ["arch/x86", "block", "fs", "init", "io_uring", "ipc", "kernel", "mm", "net", "security", "drivers", "lib"];

const DEFINE: &str = "SYSCALL_DEFINE";

/// A character of a C identifier.
fn is_word(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

/// Every `SYSCALL_DEFINEn(name` or `COMPAT_SYSCALL_DEFINEn(name` in `text`,
/// as (n, name). The macro name has to start a word.
fn definitions(text: &str) -> Vec<(u32, &str)> {
    let mut found = Vec::new();
    let mut from = 0;
    while let Some(offset) = text[from..].find(DEFINE) {
        let at = from + offset;
        from = at + DEFINE.len();
        let before = text[..at].strip_suffix("COMPAT_").unwrap_or(&text[..at]);
        if before.chars().next_back().is_some_and(is_word) {
            continue;
        }
        let mut rest = text[from..].chars();
        let Some(count) = rest.next().and_then(|c| c.to_digit(10)) else {
            continue;
        };
        if rest.next() != Some('(') {
            continue;
        }
        let name = rest.as_str().trim_start();
        let len = name.find(|c| !is_word(c)).unwrap_or(name.len());
        if len == 0 {
            continue;
        }
        found.push((count, &name[..len]));
        // The next match starts after this one, as with re.findall.
        from = text.len() - name.len() + len;
    }
    found
}

/// The .c files below `dir`, without following symlinks to directories.
fn c_files(dir: &Path, files: &mut Vec<std::path::PathBuf>) {
    // A directory that is missing or unreadable has no files: the list of
    // directories above is not the same in every kernel version.
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            if !path.is_symlink() {
                c_files(&path, files);
            }
        } else if entry.file_name().as_encoded_bytes().ends_with(b".c") {
            files.push(path);
        }
    }
}

/// Entry point name -> the most arguments any definition of it takes.
fn arities(src: &Path) -> Result<HashMap<String, u32>, String> {
    let mut out = HashMap::new();
    for dir in DIRS {
        let mut files = Vec::new();
        c_files(&src.join(dir), &mut files);
        for file in files {
            let bytes = fs::read(&file).map_err(|error| format!("{}: {error}", file.display()))?;
            let text = String::from_utf8_lossy(&bytes);
            for (count, name) in definitions(&text) {
                let most = out.entry(name.to_string()).or_insert(0);
                *most = count.max(*most);
            }
        }
    }
    Ok(out)
}

/// The fields of a table line, without its comment.
fn fields(line: &str) -> Vec<&str> {
    line.split('#').next().unwrap_or_default().split_whitespace().collect()
}

fn is_64bit(abi: &str) -> bool {
    abi == "common" || abi == "64"
}

fn number(text: &str) -> Result<i64, String> {
    text.parse().map_err(|_| format!("'{text}' is not a system call number"))
}

/// (number, argument count, name, entry point) of every 64-bit call.
fn table(src: &Path) -> Result<Vec<(i64, u32, String, String)>, String> {
    let arities = arities(src)?;
    let path = src.join("arch/x86/entry/syscalls/syscall_64.tbl");
    let text = fs::read_to_string(&path).map_err(|error| format!("{}: {error}", path.display()))?;
    let mut rows = Vec::new();
    for line in text.lines() {
        let f = fields(line);
        if f.len() < 3 || !is_64bit(f[1]) {
            continue;
        }
        let (nr, name) = (number(f[0])?, f[2]);
        let entry = f.get(3).copied().unwrap_or("");
        let stem = entry.strip_prefix("sys_").unwrap_or(name);
        // A call with an entry point no SYSCALL_DEFINE explains may read all
        // six argument registers.
        let unknown = if entry.is_empty() { 0 } else { 6 };
        let count = arities.get(stem).or_else(|| arities.get(name)).copied().unwrap_or(unknown);
        rows.push((nr, count, name.to_string(), if entry.is_empty() { "-" } else { entry }.to_string()));
    }
    Ok(rows)
}

fn prune(keep_file: &str, tbl: &str) -> Result<(), String> {
    let words = fs::read_to_string(keep_file).map_err(|error| format!("{keep_file}: {error}"))?;
    if words.split_whitespace().any(|word| word == "all") {
        return Ok(());
    }
    let keep = words.split_whitespace().map(number).collect::<Result<HashSet<i64>, String>>()?;
    let text = fs::read_to_string(tbl).map_err(|error| format!("{tbl}: {error}"))?;
    let mut out = String::new();
    let mut removed = 0;
    for line in text.split_inclusive('\n') {
        let f = fields(line);
        if f.len() >= 4 && is_64bit(f[1]) && !keep.contains(&number(f[0])?) {
            out.push_str(&format!("{}\t{}\t{}\t\tsys_nixamura_removed\n", f[0], f[1], f[2]));
            removed += 1;
        } else {
            out.push_str(line);
        }
    }
    fs::write(tbl, out).map_err(|error| format!("{tbl}: {error}"))?;
    eprintln!("syscall_table: {removed} system calls removed, {} kept", keep.len());
    Ok(())
}

pub fn main(args: &[String]) -> Result<(), String> {
    const USAGE: &str = "usage: nixamura syscall-table <kernel-source> | --prune <keep-file> <syscall_64.tbl>";
    match args {
        [flag, keep_file, tbl] if flag == "--prune" => prune(keep_file, tbl),
        [src] if src != "--prune" => {
            let mut out = String::new();
            for (nr, count, name, entry) in table(Path::new(src))? {
                out.push_str(&format!("{nr}\t{count}\t{name}\t{entry}\n"));
            }
            std::io::stdout().write_all(out.as_bytes()).map_err(|error| format!("stdout: {error}"))
        }
        _ => Err(USAGE.into()),
    }
}

#[cfg(test)]
mod tests {
    use super::definitions;

    #[test]
    fn finds_definitions() {
        let text = "SYSCALL_DEFINE3(read, unsigned int, fd)\nCOMPAT_SYSCALL_DEFINE2( \n lseek, x)\n\
                    XSYSCALL_DEFINE1(no) MY_COMPAT_SYSCALL_DEFINE1(no) SYSCALL_DEFINEx(no) SYSCALL_DEFINE0(fork)\n\
                    #define SYSCALL_DEFINE1(name, ...) SYSCALL_DEFINEx(1, _##name, __VA_ARGS__)";
        assert_eq!(definitions(text), [(3, "read"), (2, "lseek"), (0, "fork"), (1, "name")]);
    }
}
