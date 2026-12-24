//! programs: the closure's projected programs, prepared for the kernel link.
//!
//!   nixamura programs --projected <dir> --out <dir>
//!
//! `<dir>` is what the image build made of the closure's programs
//! (source/project.sh): an index of paths with the name of each program's
//! entry point, and one module and one native object for all of them. In
//! an image those are linked into the kernel and a stub is left at each
//! program's path. This writes what that takes:
//!
//!   programs.c     the table the kernel's loader looks programs up in
//!   programs.mk    the objects to add to the link
//!   userland.o_shipped, userland_native.o_shipped
//!                  the module and the native object
//!   stubs/<n>      what goes into the root filesystem at the program's path
//!   replace.tsv    original path -> stub, for `nixamura mkcpio`

use std::collections::{BTreeMap, BTreeSet};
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
}

pub struct Projected {
    pub programs: Vec<Program>,
    pub module: Vec<u8>,
    pub native: Vec<u8>,
    /// The call-site entries the module names.
    pub sites: Vec<String>,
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

/// Whether a file is a program, and if so whether the projection can take
/// it: Some(true) for a dynamically linked executable that carries the
/// bitcode of its link (source/ld.sh), Some(false) for any other
/// executable (one without bitcode, or a statically linked one, which is
/// what compilers that do not go through this set's linker produce), None
/// for a file that is not a program at all, shared libraries included,
/// also one that has an interpreter and can be run.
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
    if elf.has_interp() {
        // A shared library that can also be run (libcap prints its version
        // that way) is a library: it has a name others link against, and
        // its entry point is not a `main`. It stays a file in the image.
        const DT_SONAME: i64 = 14;
        if elf.dynamic().iter().any(|(tag, _)| *tag == DT_SONAME) {
            return None;
        }
        return Some(has(".nxm_bitcode"));
    }
    // No interpreter: a static executable, a static position-independent
    // one (marked as such in its dynamic section), or a shared library.
    const ET_EXEC: u16 = 2;
    const DF_1_PIE: u64 = 0x0800_0000;
    let pie = elf.dynamic().iter().any(|(tag, value)| *tag == crate::elf::DT_FLAGS_1 && value & DF_1_PIE != 0);
    if elf.kind == ET_EXEC || pie {
        return Some(false);
    }
    None
}

/// `nixamura source-programs --store-paths <file> [--carried <file>]`: the
/// closure's dynamically linked executables that carry bitcode, one path
/// per line. Any other executable stops the build, unless `--carried`
/// names a file to list them in: those stay ordinary files in the image
/// and run as machine code (nixamura.machineCodePrograms).
pub fn list_main(args: &[String]) -> Result<(), String> {
    let usage = "usage: nixamura source-programs --store-paths <file> [--carried <file>] [--libc <file>]";
    let (mut file, mut carried, mut libc) = (None, None, None);
    let mut it = args.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--store-paths" => file = it.next(),
            "--carried" => carried = it.next(),
            "--libc" => libc = it.next(),
            _ => return Err(usage.into()),
        }
    }
    let Some(file) = file else { return Err(usage.into()) };
    let libc = libc_paths(libc)?;
    let text = std::fs::read_to_string(file).map_err(|e| format!("{file}: {e}"))?;
    let mut without = Vec::new();
    for sp in text.lines().map(str::trim).filter(|l| !l.is_empty()) {
        // The C library's own programs (glibc's getconf, its loader) are
        // not the closure's: the image has the library linked in.
        if libc.iter().any(|l| l == sp) {
            continue;
        }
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
    if let Some(carried) = carried {
        let text: String = without.iter().map(|p| format!("{p}\n")).collect();
        return std::fs::write(carried, text).map_err(|e| format!("{carried}: {e}"));
    }
    if !without.is_empty() {
        return Err(format!(
            "these programs in the closure cannot be linked into the image: they carry no bitcode, or are statically linked, so they were not linked by the source-form package set's linker (nixamura.machineCodePrograms carries such programs as ordinary executables):\n  {}",
            without.join("\n  ")
        ));
    }
    Ok(())
}

/// What the projection made of a closure (source/project.sh):
/// `<dir>/index.tsv` has a line `<path>\t<entry symbol>` for each program,
/// and `<dir>` holds `module.bc`, `native.o` and `sites`.
pub fn projected(dir: &str) -> Result<Projected, String> {
    let read = |p: String| std::fs::read(&p).map_err(|e| format!("{p}: {e}"));
    let index = String::from_utf8(read(format!("{dir}/index.tsv"))?).map_err(|e| e.to_string())?;
    let mut programs = Vec::new();
    for line in index.lines().filter(|l| !l.is_empty()) {
        let (path, entry) = line.split_once('\t').ok_or_else(|| format!("{dir}/index.tsv: bad line {line:?}"))?;
        let name = entry
            .trim()
            .strip_prefix(ENTRY_PREFIX)
            .ok_or_else(|| format!("{dir}/index.tsv: {entry} is not an entry name"))?
            .to_string();
        programs.push(Program { path: path.to_string(), name });
    }
    Ok(Projected {
        programs,
        module: read(format!("{dir}/module.bc"))?,
        native: read(format!("{dir}/native.o"))?,
        sites: String::from_utf8(read(format!("{dir}/sites"))?)
            .map_err(|e| e.to_string())?
            .lines()
            .map(str::to_string)
            .collect(),
    })
}

pub fn main(args: &[String]) -> Result<(), String> {
    let mut opt: BTreeMap<&str, &str> = BTreeMap::new();
    for pair in args.chunks(2) {
        match pair {
            [k, v] => opt.insert(k.as_str(), v.as_str()),
            _ => return Err("usage: nixamura programs [--projected <dir>] --out <dir>".into()),
        };
    }
    let need = |k: &str| opt.get(k).copied().ok_or_else(|| format!("missing {k}"));
    let write = |p: String, data: &[u8]| std::fs::write(&p, data).map_err(|e| format!("{p}: {e}"));
    let out = need("--out")?;
    std::fs::create_dir_all(format!("{out}/stubs")).map_err(|e| format!("{out}: {e}"))?;

    // Without --projected the image has no linked-in programs, and the
    // table is empty.
    let projected = match opt.get("--projected") {
        Some(dir) => Some(projected(dir)?),
        None => None,
    };
    let mut objects: Vec<String> = Vec::new();
    // The same executable at two paths is one program with two stubs.
    let mut linked: BTreeMap<&str, ()> = BTreeMap::new();
    let mut table = String::new();
    let mut decls = String::new();
    let mut tsv = String::new();
    let none = Vec::new();
    let programs = projected.as_ref().map_or(&none, |p| &p.programs);
    if let Some(p) = &projected {
        write(format!("{out}/userland.o_shipped"), &p.module)?;
        write(format!("{out}/userland_native.o_shipped"), &p.native)?;
        objects.extend(["userland.o".to_string(), "userland_native.o".to_string()]);
    }
    for (i, p) in programs.iter().enumerate() {
        if linked.insert(p.name.as_str(), ()).is_none() {
            writeln!(decls, "void {ENTRY_PREFIX}{}(void);", p.name).unwrap();
            writeln!(table, "\t{{ \"{}\", {ENTRY_PREFIX}{} }},\t/* {} */", p.name, p.name, p.path).unwrap();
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
    let sites: BTreeSet<&str> = projected.iter().flat_map(|p| p.sites.iter().map(String::as_str)).collect();
    write(format!("{out}/sites.h"), sites_header(&sites)?.as_bytes())?;
    write(format!("{out}/replace.tsv"), tsv.as_bytes())?;
    eprintln!("programs: {} linked into the image at {} paths", linked.len(), programs.len());
    Ok(())
}

/// The kernel's side of the call-site entries the programs name
/// (ir_program::sites): for each, a function that runs on the kernel stack
/// and hands the handler its arguments with the site's constants in place,
/// and the entry itself, inlined into the program, that gets there. Included
/// at the end of kernel/nixamura/direct.c, which defines nxm_h_<number>()
/// (the handler, inlined) and nxm_site().
pub fn sites_header(sites: &BTreeSet<&str>) -> Result<String, String> {
    const REGISTERS: [&str; 6] = ["di", "si", "dx", "r10", "r8", "r9"];
    const PARAMS: &str = "long a1, long a2, long a3, long a4, long a5, long a6";
    let mut out = String::from(
        "/* SPDX-License-Identifier: GPL-2.0 */\n\
         /* Call-site entries of the programs linked into this image. Generated by `nixamura programs`. */\n",
    );
    for name in sites {
        let (number, args) =
            crate::ir_program::parse_site(name).ok_or_else(|| format!("'{name}' is not a call-site entry"))?;
        let fields: String = REGISTERS
            .iter()
            .zip(args)
            .enumerate()
            .map(|(i, (register, constant))| match constant {
                Some(value) => format!(".{register} = {value:#x}UL, "),
                None => format!(".{register} = a{}, ", i + 1),
            })
            .collect();
        let kernel = name.replacen("nxm_s", "nxm_k", 1);
        writeln!(
            out,
            "\nstatic noinline long {kernel}({PARAMS})\n{{\n\
             \tstruct pt_regs r = {{ {fields}.orig_ax = {number}, .ax = -ENOSYS }};\n\n\
             \treturn nxm_h_{number}(&r);\n}}\n\n\
             __visible __attribute__((always_inline))\nlong {name}({PARAMS})\n{{\n\
             \treturn nxm_site({number}, {kernel}, a1, a2, a3, a4, a5, a6);\n}}"
        )
        .unwrap();
    }
    Ok(out)
}

/// The store paths of a glibc source-form set's C library, one per line in
/// the file `--libc` names: glibc and what it refers to. None given means
/// the set is the musl one.
fn libc_paths(file: Option<&String>) -> Result<Vec<String>, String> {
    let Some(file) = file else { return Ok(Vec::new()) };
    let text = std::fs::read_to_string(file).map_err(|e| format!("{file}: {e}"))?;
    Ok(text.lines().map(str::trim).filter(|l| !l.is_empty()).map(String::from).collect())
}

/// The same question as `other_libc` for a set whose C library is glibc,
/// where the machine that compiled the packages has glibc too, a different
/// copy: the file's interpreter is not this set's loader, or it looks for
/// libc.so.6 in a directory that has one and is not this set's.
pub fn other_glibc(path: &Path, libc: &[String]) -> Option<String> {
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
    let ours = |p: &str| libc.iter().any(|l| p.starts_with(&format!("{l}/")));
    for p in elf.phdrs.iter().filter(|p| p.kind == crate::elf::PT_INTERP) {
        let interp = elf.cstr(p.offset as usize);
        if !ours(interp) {
            return Some(format!("program interpreter {interp}"));
        }
    }
    let dynamic = elf.dynamic();
    for (tag, value) in &dynamic {
        if *tag != crate::elf::DT_RUNPATH && *tag != crate::elf::DT_RPATH {
            continue;
        }
        let Some(list) = elf.dynstr(&dynamic, *value) else { continue };
        for dir in list.split(':').filter(|d| d.starts_with('/')) {
            if !ours(&format!("{dir}/")) && Path::new(dir).join("libc.so.6").exists() {
                return Some(format!("looks for libc.so.6 in {dir}"));
            }
        }
    }
    None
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
    let mut libc = None;
    let mut it = args.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--store-paths" => store_paths = it.next(),
            "--out" => out = it.next(),
            "--libc" => libc = it.next(),
            other => return Err(format!("unknown option {other}")),
        }
    }
    let (Some(file), Some(out)) = (store_paths, out) else {
        return Err("usage: nixamura source-closure --store-paths <file> --out <dir>".into());
    };
    let libc = libc_paths(libc)?;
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
            let reason = if libc.is_empty() { other_libc(p) } else { other_glibc(p, &libc) };
            if let Some(reason) = reason {
                why = Some(format!("{}: {reason}", p.display()));
            }
        });
        // The C library itself is never another's.
        if libc.iter().any(|l| l == sp) {
            why = None;
        }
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

#[cfg(test)]
mod site_tests {
    use super::sites_header;

    #[test]
    fn a_site_entry_has_its_constants_in_the_frame() {
        let sites = ["nxm_s72_d_c4_cffffffffffffffff_d_d_d"].into_iter().collect();
        let out = sites_header(&sites).unwrap();
        assert!(out.contains("static noinline long nxm_k72_d_c4_cffffffffffffffff_d_d_d(long a1, long a2,"));
        assert!(out.contains(
            "struct pt_regs r = { .di = a1, .si = 0x4UL, .dx = 0xffffffffffffffffUL, .r10 = a4, .r8 = a5, .r9 = a6, .orig_ax = 72, .ax = -ENOSYS };"
        ));
        assert!(out.contains("\treturn nxm_h_72(&r);"));
        assert!(out.contains("\treturn nxm_site(72, nxm_k72_d_c4_cffffffffffffffff_d_d_d, a1, a2, a3, a4, a5, a6);"));
        assert!(sites_header(&["nxm_sys"].into_iter().collect()).is_err());
    }
}
