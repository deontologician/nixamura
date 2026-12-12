// SPDX-License-Identifier: GPL-2.0
//! programs: the closure's bitcode programs, prepared for the kernel link.
//!
//!   nixamura programs --store-paths <file> --out <dir>
//!
//! An executable of the closure that is LLVM bitcode is a program in source
//! form: one module holding the program and its C library, with a single
//! entry point left visible. The image build links each into the kernel
//! and leaves a stub at its path. This writes what that takes:
//!
//!   programs.c     the table the kernel's loader looks programs up in
//!   programs.mk    the objects to add to the link
//!   <n>.o_shipped  each program's module, and each distinct native object
//!                  that came with one (<store path>/nixamura/native.o)
//!   stubs/<n>      what goes into the root filesystem at the program's path
//!   replace.tsv    original path -> stub, for `nixamura mkcpio`
//!
//! A program is named by the hash of its store path and its file name; its
//! entry point must be `nxm_prog_<that name>`, which is how the program was
//! built (nix/bitcode.nix).

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

const BITCODE_MAGIC: [u8; 4] = [b'B', b'C', 0xC0, 0xDE];
pub const STUB_MAGIC: &[u8] = b"\x7fNXM:";

pub struct Program {
    pub path: String,
    pub name: String,
    pub native: Option<String>,
}

fn walk(root: &Path, f: &mut dyn FnMut(&Path)) {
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

/// `<hash>_<file name>` with everything but letters, digits and `_` replaced.
fn name_of(store_path: &str, file: &Path) -> Option<String> {
    let base = Path::new(store_path).file_name()?.to_str()?;
    let hash = base.get(..32)?;
    let file = file.file_name()?.to_str()?;
    let clean: String = file.chars().map(|c| if c.is_ascii_alphanumeric() { c } else { '_' }).collect();
    Some(format!("{hash}_{clean}"))
}

/// The closure's bitcode executables, in a fixed order.
pub fn find(store_paths: &[String]) -> Vec<Program> {
    let mut out = Vec::new();
    for sp in store_paths {
        walk(Path::new(sp), &mut |p| {
            let Ok(m) = std::fs::symlink_metadata(p) else { return };
            if !m.is_file() || m.permissions().mode() & 0o111 == 0 {
                return;
            }
            let mut head = [0u8; 4];
            {
                use std::io::Read;
                let Ok(mut f) = std::fs::File::open(p) else { return };
                if f.read_exact(&mut head).is_err() || head != BITCODE_MAGIC {
                    return;
                }
            }
            let Some(name) = name_of(sp, p) else { return };
            let native = format!("{sp}/nixamura/native.o");
            out.push(Program {
                path: p.to_string_lossy().into_owned(),
                name,
                native: Path::new(&native).is_file().then_some(native),
            });
        });
    }
    out
}

pub fn main(args: &[String]) -> Result<(), String> {
    let mut opt: BTreeMap<&str, &str> = BTreeMap::new();
    for pair in args.chunks(2) {
        match pair {
            [k, v] => opt.insert(k.as_str(), v.as_str()),
            _ => return Err("usage: nixamura programs --store-paths <file> --out <dir>".into()),
        };
    }
    let need = |k: &str| opt.get(k).copied().ok_or_else(|| format!("missing {k}"));
    let read = |p: &str| std::fs::read_to_string(p).map_err(|e| format!("{p}: {e}"));
    let write = |p: String, data: &[u8]| std::fs::write(&p, data).map_err(|e| format!("{p}: {e}"));
    let store_paths: Vec<String> =
        read(need("--store-paths")?)?.lines().map(str::trim).filter(|l| !l.is_empty()).map(str::to_string).collect();
    let out = need("--out")?;
    std::fs::create_dir_all(format!("{out}/stubs")).map_err(|e| format!("{out}: {e}"))?;

    let programs = find(&store_paths);
    let mut objects: Vec<String> = Vec::new();
    let mut natives: BTreeMap<Vec<u8>, ()> = BTreeMap::new();
    let mut table = String::new();
    let mut decls = String::new();
    let mut tsv = String::new();
    for (i, p) in programs.iter().enumerate() {
        let module = std::fs::read(&p.path).map_err(|e| format!("{}: {e}", p.path))?;
        write(format!("{out}/program_{i}.o_shipped"), &module)?;
        objects.push(format!("program_{i}.o"));
        if let Some(native) = &p.native {
            let data = std::fs::read(native).map_err(|e| format!("{native}: {e}"))?;
            if natives.insert(data.clone(), ()).is_none() {
                let n = natives.len() - 1;
                write(format!("{out}/native_{n}.o_shipped"), &data)?;
                objects.push(format!("native_{n}.o"));
            }
        }
        let mut stub = STUB_MAGIC.to_vec();
        stub.extend_from_slice(p.name.as_bytes());
        stub.push(b'\n');
        write(format!("{out}/stubs/{i}"), &stub)?;
        writeln!(tsv, "{}\tstubs/{i}", p.path).unwrap();
        writeln!(decls, "void nxm_prog_{}(void);", p.name).unwrap();
        writeln!(table, "\t{{ \"{}\", nxm_prog_{} }},\t/* {} */", p.name, p.name, p.path).unwrap();
    }
    let source = format!(
        "// SPDX-License-Identifier: GPL-2.0\n\
         /* The programs linked into this image. Generated by `nixamura programs`. */\n\
         #include \"internal.h\"\n\n\
         {decls}\n\
         const struct nxm_program nxm_programs[] = {{\n{table}\t{{ }}\n}};\n\
         const unsigned int nxm_program_count = {};\n",
        programs.len()
    );
    write(format!("{out}/programs.c"), source.as_bytes())?;
    let mk = if objects.is_empty() {
        String::new()
    } else {
        format!("obj-$(CONFIG_NIXAMURA_BUILTIN) += {}\n", objects.join(" "))
    };
    write(format!("{out}/programs.mk"), mk.as_bytes())?;
    write(format!("{out}/replace.tsv"), tsv.as_bytes())?;
    eprintln!("programs: {} linked into the image, {} native objects", programs.len(), natives.len());
    Ok(())
}
