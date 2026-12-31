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
/// whatever the link finds under that name. The definition stays where it
/// is, under the name `<own><name>` (what `ir-program bind --undefine`
/// leaves of a definition in bitcode), for whoever still means this one.
/// Returns how many were found.
pub fn undefine(data: &mut Vec<u8>, names: &std::collections::HashSet<String>, own: &str) -> Result<usize, String> {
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
        if str_offset + str_size > data.len() {
            return Err("unexpected string table".into());
        }
        // The table and its strings, each with room for the kept names
        // after what it has: global symbols come last in a table, so more
        // of them go at its end, and no index a relocation uses moves.
        let mut symbols = data[offset..offset + size].to_vec();
        let mut strings = data[str_offset..str_offset + str_size].to_vec();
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
            let mut kept = data[sym..sym + 24].to_vec();
            kept[..4].copy_from_slice(&(strings.len() as u32).to_le_bytes());
            kept[4] = (1 << 4) | (kept[4] & 0xf);
            strings.extend(own.bytes().chain(name.bytes()).chain([0]));
            symbols.extend(kept);
            // Binding global, no type; no section, value or size.
            let entry = sym - offset;
            symbols[entry + 4] = 1 << 4;
            symbols[entry + 6..entry + 8].fill(0);
            symbols[entry + 8..entry + 24].fill(0);
            found += 1;
        }
        for (header, table) in [(strtab, strings), (sh, symbols)] {
            data.resize(data.len().next_multiple_of(8), 0);
            let at = data.len() as u64;
            data[header + 0x18..header + 0x20].copy_from_slice(&at.to_le_bytes());
            data[header + 0x20..header + 0x28].copy_from_slice(&(table.len() as u64).to_le_bytes());
            data.extend(table);
        }
    }
    Ok(found)
}

/// `nixamura native-undefine <object> <file of names> <own>`: see undefine().
pub fn undefine_main(args: &[String]) -> Result<(), String> {
    let [path, list, own] = args else {
        return Err("usage: nixamura native-undefine <object> <file of names> <prefix of the names the definitions keep>".into());
    };
    let names: std::collections::HashSet<String> = fs::read_to_string(list)
        .map_err(|e| format!("{list}: {e}"))?
        .lines()
        .map(|l| l.trim().to_string())
        .filter(|l| !l.is_empty())
        .collect();
    let mut data = fs::read(path).map_err(|e| format!("{path}: {e}"))?;
    let found = undefine(&mut data, &names, own).map_err(|e| format!("{path}: {e}"))?;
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
