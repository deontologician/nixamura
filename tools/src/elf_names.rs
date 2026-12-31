//! elf-names: give plain names to the symbols of a relocatable object.
//!
//!   nixamura elf-names <object> <out> [<names>]
//!
//! The machine code a projection hands to the kernel's link (source/project.sh)
//! comes from any compiler, and its symbol names are whatever that compiler
//! writes: Go's hold spaces, quotes, braces and whole type signatures of
//! several hundred characters. The kernel's link puts every symbol into its
//! own symbol table through an assembler file, where such a name does not
//! survive. A name is only a label once the object is linked into one file:
//! a reference and its definition are the same symbol table entry, so
//! renaming an entry changes nothing that binds. Names of undefined symbols
//! are what the rest of the link defines, and are left alone. So are the
//! names in the file <names>, one to a line: those the rest of the link
//! refers to (a program's start code, which is bitcode, naming a function
//! of a file compiled apart). Such a name may be long, and the kernel's
//! table then leaves it out, but it has to be one an assembler file can
//! carry.
//!
//! The new string table is appended to the file and the symbols point into
//! it; the old one stays behind as unused bytes.

fn u16le(d: &[u8], o: usize) -> usize {
    u16::from_le_bytes([d[o], d[o + 1]]) as usize
}
fn u32le(d: &[u8], o: usize) -> usize {
    u32::from_le_bytes(d[o..o + 4].try_into().unwrap()) as usize
}
fn u64le(d: &[u8], o: usize) -> usize {
    u64::from_le_bytes(d[o..o + 8].try_into().unwrap()) as usize
}

/// A name an assembler file carries as it is.
fn writable(name: &[u8]) -> bool {
    name.iter().all(|c| c.is_ascii_alphanumeric() || b"_.$@".contains(c))
}

/// A name the kernel's symbol table takes as it is.
fn plain(name: &[u8]) -> bool {
    name.len() <= 200 && writable(name)
}

pub fn rename(mut data: Vec<u8>, keep: &std::collections::HashSet<Vec<u8>>) -> Result<(Vec<u8>, usize), String> {
    const SHT_SYMTAB: usize = 2;
    const SHN_UNDEF: usize = 0;
    if data.len() < 64 || &data[..4] != b"\x7fELF" || data[4] != 2 || data[5] != 1 {
        return Err("not a 64-bit little-endian ELF file".into());
    }
    let (shoff, shentsize, shnum) = (u64le(&data, 0x28), u16le(&data, 0x3a), u16le(&data, 0x3c));
    let shdr = |i: usize| shoff + i * shentsize;
    let Some(symtab) = (0..shnum).find(|i| u32le(&data, shdr(*i) + 4) == SHT_SYMTAB) else {
        return Ok((data, 0));
    };
    let (sym_off, sym_size, strtab) = (u64le(&data, shdr(symtab) + 0x18), u64le(&data, shdr(symtab) + 0x20), u32le(&data, shdr(symtab) + 0x28));
    let (str_off, str_size) = (u64le(&data, shdr(strtab) + 0x18), u64le(&data, shdr(strtab) + 0x20));
    let old = data[str_off..str_off + str_size].to_vec();
    let mut new: Vec<u8> = vec![0];
    let mut renamed = 0;
    for i in 1..sym_size / 24 {
        let entry = sym_off + i * 24;
        let at = u32le(&data, entry);
        let end = old[at..].iter().position(|c| *c == 0).ok_or("a symbol name runs off the string table")? + at;
        let name = &old[at..end];
        let defined = u16le(&data, entry + 6) != SHN_UNDEF;
        let offset = if name.is_empty() {
            0
        } else {
            let offset = new.len();
            if defined && keep.contains(name) && !writable(name) {
                return Err(format!(
                    "the rest of the image refers to {}, a name the kernel's link cannot carry",
                    String::from_utf8_lossy(name)
                ));
            }
            if defined && !plain(name) && !keep.contains(name) {
                new.extend_from_slice(format!("nxm_named_{i}").as_bytes());
                renamed += 1;
            } else {
                new.extend_from_slice(name);
            }
            new.push(0);
            offset
        };
        data[entry..entry + 4].copy_from_slice(&(offset as u32).to_le_bytes());
    }
    let place = data.len();
    data.extend_from_slice(&new);
    let header = shdr(strtab);
    data[header + 0x18..header + 0x20].copy_from_slice(&(place as u64).to_le_bytes());
    data[header + 0x20..header + 0x28].copy_from_slice(&(new.len() as u64).to_le_bytes());
    Ok((data, renamed))
}

pub fn main(args: &[String]) -> Result<(), String> {
    let (object, out, names) = match args {
        [object, out] => (object, out, None),
        [object, out, names] => (object, out, Some(names)),
        _ => return Err("usage: nixamura elf-names <object> <out> [<names>]".into()),
    };
    let keep = match names {
        Some(names) => std::fs::read(names).map_err(|e| format!("{names}: {e}"))?.split(|c| *c == b'\n').map(<[u8]>::to_vec).collect(),
        None => Default::default(),
    };
    let data = std::fs::read(object).map_err(|e| format!("{object}: {e}"))?;
    let (data, renamed) = rename(data, &keep).map_err(|e| format!("{object}: {e}"))?;
    if renamed > 0 {
        eprintln!("elf-names: {renamed} symbols of the machine code renamed for the kernel's symbol table");
    }
    std::fs::write(out, data).map_err(|e| format!("{out}: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_defined_symbols_with_awkward_names_are_renamed() {
        assert!(plain(b"runtime.main"));
        assert!(!plain(b"go:itab.*a.T,interface { F() }"));
        assert!(!plain(b"type:.eq.[2]\"quoted\""));
        assert!(!plain(&[b'a'; 300]));
        // An object with a symbol table of three entries: the null symbol,
        // a defined one with a Go name, an undefined one with the same.
        let long = [b'a'; 300];
        let mut names = b"\0go:x y\0".to_vec();
        names.extend_from_slice(&long);
        names.push(0);
        let names = &names[..];
        let mut d = vec![0u8; 64];
        d[..6].copy_from_slice(b"\x7fELF\x02\x01");
        let sym_off = d.len();
        for (name, shndx) in [(0u32, 0u16), (1, 1), (1, 0), (8, 1)] {
            let mut e = [0u8; 24];
            e[..4].copy_from_slice(&name.to_le_bytes());
            e[6..8].copy_from_slice(&shndx.to_le_bytes());
            d.extend_from_slice(&e);
        }
        let str_off = d.len();
        d.extend_from_slice(names);
        let shoff = d.len();
        let sh = |kind: u32, off: usize, size: usize, link: u32| {
            let mut h = [0u8; 64];
            h[4..8].copy_from_slice(&kind.to_le_bytes());
            h[0x18..0x20].copy_from_slice(&(off as u64).to_le_bytes());
            h[0x20..0x28].copy_from_slice(&(size as u64).to_le_bytes());
            h[0x28..0x2c].copy_from_slice(&link.to_le_bytes());
            h
        };
        let headers = [sh(0, 0, 0, 0), sh(2, sym_off, 96, 2), sh(3, str_off, names.len(), 0)];
        for h in headers {
            d.extend_from_slice(&h);
        }
        d[0x28..0x30].copy_from_slice(&(shoff as u64).to_le_bytes());
        d[0x3a..0x3c].copy_from_slice(&64u16.to_le_bytes());
        d[0x3c..0x3e].copy_from_slice(&3u16.to_le_bytes());
        // A long name the rest of the link refers to stays; one it could
        // not carry is refused.
        let keep = |name: &[u8]| std::collections::HashSet::from([name.to_vec()]);
        assert_eq!(rename(d.clone(), &Default::default()).unwrap().1, 2);
        assert!(rename(d.clone(), &keep(b"go:x y")).is_err());
        let (out, renamed) = rename(d, &keep(&long)).unwrap();
        assert_eq!(renamed, 1);
        let table = u64le(&out, shoff + 2 * 64 + 0x18);
        let name = |i: usize| {
            let at = table + u32le(&out, sym_off + i * 24);
            let end = out[at..].iter().position(|c| *c == 0).unwrap() + at;
            String::from_utf8_lossy(&out[at..end]).into_owned()
        };
        assert_eq!(name(1), "nxm_named_1");
        assert_eq!(name(2), "go:x y");
        assert_eq!(name(3).len(), 300);
    }
}
