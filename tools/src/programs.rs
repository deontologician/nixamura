//! programs: the closure's programs in source form, prepared for the kernel link.
//!
//!   nixamura programs --store-paths <file> --out <dir>
//!
//! A program built by the source-form toolchain (nix/bitcode.nix) is an
//! ordinary static executable that also carries, in sections of its own,
//! the LLVM bitcode module of the whole program:
//!
//!   .nxm_entry    the name of the module's one visible symbol
//!   .nxm_bitcode  the module
//!   .nxm_native   the object holding the few C library routines that stay
//!                 assembly
//!   .nxm_error    present when the module could not be made, or breaks a
//!                 rule; the text says which
//!
//! The executable runs anywhere, which is what lets a package's build run
//! its own programs. In an image the module is linked into the kernel and a
//! stub is left at the executable's path. This writes what that takes:
//!
//!   programs.c     the table the kernel's loader looks programs up in
//!   programs.mk    the objects to add to the link
//!   <n>.o_shipped  each distinct module and native object
//!   stubs/<n>      what goes into the root filesystem at the program's path
//!   replace.tsv    original path -> stub, for `nixamura mkcpio`
//!
//! A program that carries .nxm_error fails the image build: a package built
//! in source form is either linked in or refused.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

use crate::elf::Elf;

pub const STUB_MAGIC: &[u8] = b"\x7fNXM:";
const ENTRY_PREFIX: &str = "nxm_prog_";

pub struct Program {
    pub path: String,
    /// The entry symbol without its `nxm_prog_` prefix.
    pub name: String,
    pub module: Vec<u8>,
    pub native: Option<Vec<u8>>,
    pub error: Option<String>,
}

pub fn walk(root: &Path, f: &mut dyn FnMut(&Path)) {
    let Ok(rd) = std::fs::read_dir(root) else { return };
    let mut entries: Vec<std::path::PathBuf> = rd.flatten().map(|e| e.path()).collect();
    entries.sort();
    for p in entries {
        match std::fs::symlink_metadata(&p) {
            Ok(m) if m.is_dir() => walk(&p, f),
            Ok(_) => f(&p),
            Err(_) => {}
        }
    }
}

/// What a source-form executable carries, or None for any other file.
pub fn embedded(path: &Path) -> Option<Program> {
    // Such a program is a static executable that is not position
    // independent. Nearly everything else in a NixOS closure is, so the
    // file header rules most files out before they are read whole.
    let mut head = [0u8; 20];
    {
        use std::io::Read;
        let mut f = std::fs::File::open(path).ok()?;
        f.read_exact(&mut head).ok()?;
    }
    if &head[..4] != b"\x7fELF" || crate::elf::u16_at(&head, 16) != Some(2) {
        return None;
    }
    let elf = Elf::parse(std::fs::read(path).ok()?)?;
    let section = |name: &str| -> Option<Vec<u8>> {
        let s = elf.shdrs.iter().find(|s| elf.section_name(s) == name)?;
        elf.data.get(s.offset as usize..(s.offset + s.size) as usize).map(<[u8]>::to_vec)
    };
    let entry = String::from_utf8(section(".nxm_entry")?).ok()?;
    let entry = entry.trim();
    let name = entry.strip_prefix(ENTRY_PREFIX)?;
    if name.is_empty() || !name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') {
        return None;
    }
    let module = section(".nxm_bitcode");
    let mut error = section(".nxm_error").map(|e| String::from_utf8_lossy(&e).trim().to_string());
    if module.is_none() && error.is_none() {
        error = Some("it carries an entry name but no module".into());
    }
    Some(Program {
        path: path.to_string_lossy().into_owned(),
        name: name.to_string(),
        module: module.unwrap_or_default(),
        native: section(".nxm_native"),
        error,
    })
}

/// Whether a file is a dynamically linked executable, and if so whether it
/// carries the bitcode of its link (source/ld.sh): Some(true) for a program
/// the projection can take, Some(false) for one it cannot.
pub fn stock(path: &Path) -> Option<bool> {
    let mut head = [0u8; 20];
    {
        use std::io::Read;
        let mut f = std::fs::File::open(path).ok()?;
        f.read_exact(&mut head).ok()?;
    }
    if &head[..4] != b"\x7fELF" {
        return None;
    }
    let elf = Elf::parse(std::fs::read(path).ok()?)?;
    let has = |name: &str| elf.shdrs.iter().any(|s| elf.section_name(s) == name);
    if !has(".interp") {
        return None;
    }
    Some(has(".nxm_bitcode"))
}

/// `nixamura source-programs --store-paths <file>`: the closure's
/// dynamically linked executables, one path per line. Every one of them has
/// to carry bitcode: a closure in source form has no other kind.
pub fn list_main(args: &[String]) -> Result<(), String> {
    let [flag, file] = args else {
        return Err("usage: nixamura source-programs --store-paths <file>".into());
    };
    if flag != "--store-paths" {
        return Err(format!("unknown option {flag}"));
    }
    let text = std::fs::read_to_string(file).map_err(|e| format!("{file}: {e}"))?;
    let mut without = Vec::new();
    for sp in text.lines().map(str::trim).filter(|l| !l.is_empty()) {
        walk(Path::new(sp), &mut |p| {
            let Ok(m) = std::fs::symlink_metadata(p) else { return };
            if !m.is_file() || m.permissions().mode() & 0o111 == 0 {
                return;
            }
            match stock(p) {
                Some(true) => println!("{}", p.display()),
                Some(false) => without.push(p.display().to_string()),
                None => {}
            }
        });
    }
    if !without.is_empty() {
        return Err(format!(
            "these programs in the closure carry no bitcode, so they were not built by the source-form package set:\n  {}",
            without.join("\n  ")
        ));
    }
    Ok(())
}

/// Programs the projection prepared (source/project.sh): `<dir>/index.tsv`
/// has a line `<path>\t<subdirectory>` for each, and the subdirectory holds
/// `entry`, `module.bc` and `native.o`.
pub fn projected(dir: &str) -> Result<Vec<Program>, String> {
    let read = |p: String| std::fs::read(&p).map_err(|e| format!("{p}: {e}"));
    let index = String::from_utf8(read(format!("{dir}/index.tsv"))?).map_err(|e| e.to_string())?;
    let mut out = Vec::new();
    for line in index.lines().filter(|l| !l.is_empty()) {
        let (path, sub) = line.split_once('\t').ok_or_else(|| format!("{dir}/index.tsv: bad line {line:?}"))?;
        let entry = String::from_utf8(read(format!("{dir}/{sub}/entry"))?).map_err(|e| e.to_string())?;
        let name = entry
            .trim()
            .strip_prefix(ENTRY_PREFIX)
            .ok_or_else(|| format!("{dir}/{sub}/entry: not an entry name"))?
            .to_string();
        out.push(Program {
            path: path.to_string(),
            name,
            module: read(format!("{dir}/{sub}/module.bc"))?,
            native: Some(read(format!("{dir}/{sub}/native.o"))?),
            error: None,
        });
    }
    Ok(out)
}

/// The closure's source-form executables, in a fixed order.
pub fn find(store_paths: &[String]) -> Vec<Program> {
    let mut out = Vec::new();
    for sp in store_paths {
        walk(Path::new(sp), &mut |p| {
            let Ok(m) = std::fs::symlink_metadata(p) else { return };
            if !m.is_file() || m.permissions().mode() & 0o111 == 0 {
                return;
            }
            if let Some(program) = embedded(p) {
                out.push(program);
            }
        });
    }
    out
}

pub fn main(args: &[String]) -> Result<(), String> {
    let mut opt: BTreeMap<&str, &str> = BTreeMap::new();
    for pair in args.chunks(2) {
        match pair {
            [k, v] => opt.insert(k.as_str(), v.as_str()),
            _ => return Err("usage: nixamura programs --store-paths <file> [--projected <dir>] --out <dir>".into()),
        };
    }
    let need = |k: &str| opt.get(k).copied().ok_or_else(|| format!("missing {k}"));
    let read = |p: &str| std::fs::read_to_string(p).map_err(|e| format!("{p}: {e}"));
    let write = |p: String, data: &[u8]| std::fs::write(&p, data).map_err(|e| format!("{p}: {e}"));
    let store_paths: Vec<String> =
        read(need("--store-paths")?)?.lines().map(str::trim).filter(|l| !l.is_empty()).map(str::to_string).collect();
    let out = need("--out")?;
    std::fs::create_dir_all(format!("{out}/stubs")).map_err(|e| format!("{out}: {e}"))?;

    let mut programs = find(&store_paths);
    if let Some(dir) = opt.get("--projected") {
        programs.extend(projected(dir)?);
    }
    let refused: Vec<String> = programs
        .iter()
        .filter_map(|p| p.error.as_ref().map(|e| format!("  {}: {}", p.path, e.replace('\n', "\n    "))))
        .collect();
    if !refused.is_empty() {
        return Err(format!(
            "these programs were built in source form but cannot be linked into the image:\n{}",
            refused.join("\n")
        ));
    }
    let mut objects: Vec<String> = Vec::new();
    let mut natives: BTreeMap<Vec<u8>, ()> = BTreeMap::new();
    // The same executable at two paths is one program with two stubs.
    let mut linked: BTreeMap<&str, ()> = BTreeMap::new();
    let mut table = String::new();
    let mut decls = String::new();
    let mut tsv = String::new();
    for (i, p) in programs.iter().enumerate() {
        if linked.insert(p.name.as_str(), ()).is_none() {
            write(format!("{out}/program_{i}.o_shipped"), &p.module)?;
            objects.push(format!("program_{i}.o"));
            writeln!(decls, "void {ENTRY_PREFIX}{}(void);", p.name).unwrap();
            writeln!(table, "\t{{ \"{}\", {ENTRY_PREFIX}{} }},\t/* {} */", p.name, p.name, p.path).unwrap();
        }
        if let Some(native) = &p.native {
            if natives.insert(native.clone(), ()).is_none() {
                let n = natives.len() - 1;
                write(format!("{out}/native_{n}.o_shipped"), native)?;
                objects.push(format!("native_{n}.o"));
            }
        }
        let mut stub = STUB_MAGIC.to_vec();
        stub.extend_from_slice(p.name.as_bytes());
        stub.push(b'\n');
        write(format!("{out}/stubs/{i}"), &stub)?;
        writeln!(tsv, "{}\tstubs/{i}", p.path).unwrap();
    }
    let source = format!(
        "// SPDX-License-Identifier: GPL-2.0\n\
         /* The programs linked into this image. Generated by `nixamura programs`. */\n\
         #include \"internal.h\"\n\n\
         {decls}\n\
         const struct nxm_program nxm_programs[] = {{\n{table}\t{{ }}\n}};\n\
         const unsigned int nxm_program_count = {};\n",
        linked.len()
    );
    write(format!("{out}/programs.c"), source.as_bytes())?;
    let mk = if objects.is_empty() {
        String::new()
    } else {
        format!("obj-$(CONFIG_NIXAMURA_BUILTIN) += {}\n", objects.join(" "))
    };
    write(format!("{out}/programs.mk"), mk.as_bytes())?;
    write(format!("{out}/replace.tsv"), tsv.as_bytes())?;
    eprintln!(
        "programs: {} linked into the image at {} paths, {} native objects",
        linked.len(),
        programs.len(),
        natives.len()
    );
    Ok(())
}

/// Why a file ties its store path to a C library other than the source-form
/// set's (musl): its program interpreter, a library it needs, or its own
/// name as a library. None for anything else, a file that is not ELF included.
pub fn other_libc(path: &Path) -> Option<String> {
    let mut head = [0u8; 20];
    {
        use std::io::Read;
        let mut f = std::fs::File::open(path).ok()?;
        f.read_exact(&mut head).ok()?;
    }
    if &head[..4] != b"\x7fELF" {
        return None;
    }
    let elf = Elf::parse(std::fs::read(path).ok()?)?;
    let glibc = |name: &str| {
        let base = name.rsplit('/').next().unwrap_or(name);
        base == "libc.so.6" || base.starts_with("ld-linux")
    };
    for p in elf.phdrs.iter().filter(|p| p.kind == crate::elf::PT_INTERP) {
        let interp = elf.cstr(p.offset as usize);
        if !interp.rsplit('/').next().unwrap_or(interp).starts_with("ld-musl-") {
            return Some(format!("program interpreter {interp}"));
        }
    }
    let dynamic = elf.dynamic();
    for (tag, value) in &dynamic {
        if *tag != crate::elf::DT_NEEDED && *tag != crate::elf::DT_SONAME {
            continue;
        }
        if let Some(name) = elf.dynstr(&dynamic, *value) {
            if glibc(name) {
                let what = if *tag == crate::elf::DT_NEEDED { "needs" } else { "is" };
                return Some(format!("{what} {name}"));
            }
        }
    }
    None
}

/// `nixamura source-closure --store-paths <file> --out <dir>`: split a
/// source-form closure into the store paths an image carries
/// (`<dir>/store-paths`) and the ones it leaves out (`<dir>/foreign`, each
/// with the file that decided it). A store path is left out when a file in
/// it is built against another C library: such a path belongs to the
/// machine that compiled the packages (the compiler, its libraries, the
/// build's shell), and is in the closure only because a package kept the
/// name of a tool it was built with. Leaving them out is the acknowledged
/// assumption `build-platform-paths`; nothing else is left out, so a musl
/// program without bitcode still stops the build (source-programs).
pub fn closure_main(args: &[String]) -> Result<(), String> {
    let mut store_paths = None;
    let mut out = None;
    let mut it = args.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--store-paths" => store_paths = it.next(),
            "--out" => out = it.next(),
            other => return Err(format!("unknown option {other}")),
        }
    }
    let (Some(file), Some(out)) = (store_paths, out) else {
        return Err("usage: nixamura source-closure --store-paths <file> --out <dir>".into());
    };
    let text = std::fs::read_to_string(file).map_err(|e| format!("{file}: {e}"))?;
    let mut kept = String::new();
    let mut foreign = String::new();
    for sp in text.lines().map(str::trim).filter(|l| !l.is_empty()) {
        let mut why: Option<String> = None;
        walk(Path::new(sp), &mut |p| {
            if why.is_some() {
                return;
            }
            let Ok(m) = std::fs::symlink_metadata(p) else { return };
            if !m.is_file() {
                return;
            }
            if let Some(reason) = other_libc(p) {
                why = Some(format!("{}: {reason}", p.display()));
            }
        });
        match why {
            Some(w) => foreign.push_str(&format!("{sp}\t{w}\n")),
            None => kept.push_str(&format!("{sp}\n")),
        }
    }
    let out = Path::new(out);
    std::fs::create_dir_all(out).map_err(|e| format!("{}: {e}", out.display()))?;
    std::fs::write(out.join("store-paths"), kept).map_err(|e| e.to_string())?;
    std::fs::write(out.join("foreign"), foreign).map_err(|e| e.to_string())?;
    Ok(())
}
