//! `nixamura native-ifunc <object>`: in a relocatable object, make every
//! defined indirect function (STT_GNU_IFUNC) an ordinary function, in place.
//!
//! glibc picks its string functions when a program starts: the symbol
//! `memcpy` is the address of a resolver, and a static link gives it a slot
//! the start code fills by calling the resolver. The kernel's link has no
//! such slots. source/unit.sh gives each of these functions one itself (a
//! jump through a pointer, and a line in the table glibc's start code
//! walks); what is left for this tool is the resolver, which is then just
//! a function the table names.
use std::fs;

const SHT_SYMTAB: u32 = 2;
const STT_FUNC: u8 = 2;
const STT_GNU_IFUNC: u8 = 10;

fn u16_at(d: &[u8], o: usize) -> usize {
    u16::from_le_bytes([d[o], d[o + 1]]) as usize
}
fn u32_at(d: &[u8], o: usize) -> u32 {
    u32::from_le_bytes(d[o..o + 4].try_into().unwrap())
}
fn u64_at(d: &[u8], o: usize) -> usize {
    u64::from_le_bytes(d[o..o + 8].try_into().unwrap()) as usize
}

/// Flips the type of each defined STT_GNU_IFUNC symbol; returns how many.
pub fn flip(data: &mut [u8]) -> Result<usize, String> {
    if data.len() < 64 || &data[..4] != b"\x7fELF" || data[4] != 2 || data[5] != 1 {
        return Err("not a 64-bit little-endian ELF file".into());
    }
    let shoff = u64_at(data, 0x28);
    let shentsize = u16_at(data, 0x3a);
    let shnum = u16_at(data, 0x3c);
    let mut flipped = 0;
    for i in 0..shnum {
        let sh = shoff + i * shentsize;
        if sh + 64 > data.len() {
            return Err("section headers run past the end of the file".into());
        }
        if u32_at(data, sh + 4) != SHT_SYMTAB {
            continue;
        }
        let (offset, size, entsize) = (u64_at(data, sh + 0x18), u64_at(data, sh + 0x20), u64_at(data, sh + 0x38));
        if entsize != 24 || offset + size > data.len() {
            return Err("unexpected symbol table".into());
        }
        for sym in (offset..offset + size).step_by(24) {
            let info = data[sym + 4];
            let shndx = u16_at(data, sym + 6);
            if info & 0xf == STT_GNU_IFUNC && shndx != 0 {
                data[sym + 4] = (info & 0xf0) | STT_FUNC;
                flipped += 1;
            }
        }
    }
    Ok(flipped)
}

/// Makes the named symbols undefined: every reference to one then binds to
/// whatever the link finds under that name. The bytes of the definition
/// stay in their section, unnamed and unused. Returns how many were found.
pub fn undefine(data: &mut [u8], names: &std::collections::HashSet<String>) -> Result<usize, String> {
    if data.len() < 64 || &data[..4] != b"\x7fELF" || data[4] != 2 || data[5] != 1 {
        return Err("not a 64-bit little-endian ELF file".into());
    }
    let shoff = u64_at(data, 0x28);
    let shentsize = u16_at(data, 0x3a);
    let shnum = u16_at(data, 0x3c);
    let mut found = 0;
    for i in 0..shnum {
        let sh = shoff + i * shentsize;
        if sh + 64 > data.len() {
            return Err("section headers run past the end of the file".into());
        }
        if u32_at(data, sh + 4) != SHT_SYMTAB {
            continue;
        }
        let (offset, size, entsize) = (u64_at(data, sh + 0x18), u64_at(data, sh + 0x20), u64_at(data, sh + 0x38));
        let strtab = shoff + u32_at(data, sh + 0x28) as usize * shentsize;
        if entsize != 24 || offset + size > data.len() || strtab + 64 > data.len() {
            return Err("unexpected symbol table".into());
        }
        let (str_offset, str_size) = (u64_at(data, strtab + 0x18), u64_at(data, strtab + 0x20));
        for sym in (offset..offset + size).step_by(24) {
            let at = str_offset + u32_at(data, sym) as usize;
            if at >= str_offset + str_size || u16_at(data, sym + 6) == 0 {
                continue;
            }
            let end = data[at..str_offset + str_size].iter().position(|b| *b == 0).map_or(str_offset + str_size, |n| at + n);
            let Ok(name) = std::str::from_utf8(&data[at..end]) else { continue };
            // Local symbols are the object's own business.
            if data[sym + 4] >> 4 == 0 || !names.contains(name) {
                continue;
            }
            // Binding global, no type; no section, value or size.
            data[sym + 4] = 1 << 4;
            data[sym + 6..sym + 8].fill(0);
            data[sym + 8..sym + 24].fill(0);
            found += 1;
        }
    }
    Ok(found)
}

/// `nixamura native-undefine <object> <file of names>`: see undefine().
pub fn undefine_main(args: &[String]) -> Result<(), String> {
    let [path, list] = args else {
        return Err("usage: nixamura native-undefine <object> <file of names>".into());
    };
    let names: std::collections::HashSet<String> = fs::read_to_string(list)
        .map_err(|e| format!("{list}: {e}"))?
        .lines()
        .map(|l| l.trim().to_string())
        .filter(|l| !l.is_empty())
        .collect();
    let mut data = fs::read(path).map_err(|e| format!("{path}: {e}"))?;
    let found = undefine(&mut data, &names).map_err(|e| format!("{path}: {e}"))?;
    if found != names.len() {
        return Err(format!("{path}: {found} of {} names are defined in it", names.len()));
    }
    fs::write(path, data).map_err(|e| format!("{path}: {e}"))
}

pub fn main(args: &[String]) -> Result<(), String> {
    let [path] = args else {
        return Err("usage: nixamura native-ifunc <object>".into());
    };
    let mut data = fs::read(path).map_err(|e| format!("{path}: {e}"))?;
    let flipped = flip(&mut data).map_err(|e| format!("{path}: {e}"))?;
    if flipped == 0 {
        return Err(format!("{path}: no indirect function defined in it"));
    }
    fs::write(path, data).map_err(|e| format!("{path}: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_what_is_not_elf() {
        assert!(flip(&mut [0u8; 80]).is_err());
    }
}
