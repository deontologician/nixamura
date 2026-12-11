// SPDX-License-Identifier: GPL-2.0
//! Just enough ELF: x86-64, little-endian, executables and shared objects.

pub const PT_LOAD: u32 = 1;
pub const PT_DYNAMIC: u32 = 2;
pub const PT_INTERP: u32 = 3;
pub const PT_NOTE: u32 = 4;
pub const PF_X: u32 = 1;
pub const PF_W: u32 = 2;
pub const PF_R: u32 = 4;

pub const SHT_PROGBITS: u32 = 1;
pub const SHT_SYMTAB: u32 = 2;
pub const SHT_RELA: u32 = 4;
pub const SHT_DYNSYM: u32 = 11;
pub const SHF_EXECINSTR: u64 = 4;

pub const DT_NEEDED: i64 = 1;
pub const DT_STRTAB: i64 = 5;
pub const DT_SONAME: i64 = 14;
pub const DT_RPATH: i64 = 15;
pub const DT_BIND_NOW: i64 = 24;
pub const DT_RUNPATH: i64 = 29;
pub const DT_FLAGS: i64 = 30;
pub const DT_FLAGS_1: i64 = 0x6fff_fffb;
pub const DF_BIND_NOW: u64 = 8;
pub const DF_1_NOW: u64 = 1;

pub const STT_FUNC: u8 = 2;
pub const STT_GNU_IFUNC: u8 = 10;
pub const STB_LOCAL: u8 = 0;

pub const R_X86_64_64: u32 = 1;
pub const R_X86_64_GLOB_DAT: u32 = 6;
pub const R_X86_64_JUMP_SLOT: u32 = 7;
pub const R_X86_64_RELATIVE: u32 = 8;
pub const R_X86_64_IRELATIVE: u32 = 37;

pub const ET_EXEC: u16 = 2;
pub const ET_DYN: u16 = 3;

#[derive(Clone, Copy, Debug)]
pub struct Phdr {
    pub kind: u32,
    pub flags: u32,
    pub offset: u64,
    pub vaddr: u64,
    pub filesz: u64,
    pub memsz: u64,
}

#[derive(Clone, Copy, Debug)]
pub struct Shdr {
    pub name: u32,
    pub kind: u32,
    pub flags: u64,
    pub addr: u64,
    pub offset: u64,
    pub size: u64,
    pub link: u32,
}

#[derive(Clone, Copy, Debug)]
pub struct Sym {
    pub name: u32,
    pub info: u8,
    pub shndx: u16,
    pub value: u64,
    pub size: u64,
}

impl Sym {
    pub fn kind(&self) -> u8 {
        self.info & 0xf
    }
    pub fn bind(&self) -> u8 {
        self.info >> 4
    }
}

#[derive(Clone, Copy, Debug)]
pub struct Rela {
    pub offset: u64,
    pub kind: u32,
    pub sym: u32,
    pub addend: i64,
}

pub struct Elf {
    pub data: Vec<u8>,
    pub kind: u16,
    pub entry: u64,
    pub phoff: u64,
    pub phentsize: u16,
    pub phdrs: Vec<Phdr>,
    pub shdrs: Vec<Shdr>,
    shstrndx: u16,
}

pub fn u16_at(d: &[u8], o: usize) -> Option<u16> {
    Some(u16::from_le_bytes(d.get(o..o + 2)?.try_into().ok()?))
}

pub fn u32_at(d: &[u8], o: usize) -> Option<u32> {
    Some(u32::from_le_bytes(d.get(o..o + 4)?.try_into().ok()?))
}

pub fn u64_at(d: &[u8], o: usize) -> Option<u64> {
    Some(u64::from_le_bytes(d.get(o..o + 8)?.try_into().ok()?))
}

/// Is this the start of an x86-64 ELF executable or shared object?
pub fn is_candidate(head: &[u8]) -> bool {
    head.len() >= 64
        && &head[..4] == b"\x7fELF"
        && head[4] == 2
        && head[5] == 1
        && u16_at(head, 18) == Some(62)
        && matches!(u16_at(head, 16), Some(ET_EXEC) | Some(ET_DYN))
}

impl Elf {
    pub fn parse(data: Vec<u8>) -> Option<Elf> {
        if !is_candidate(&data) {
            return None;
        }
        let kind = u16_at(&data, 16)?;
        let entry = u64_at(&data, 24)?;
        let phoff = u64_at(&data, 32)?;
        let shoff = u64_at(&data, 40)? as usize;
        let phentsize = u16_at(&data, 54)?;
        let phnum = u16_at(&data, 56)? as usize;
        let shentsize = u16_at(&data, 58)? as usize;
        let shnum = u16_at(&data, 60)? as usize;
        let shstrndx = u16_at(&data, 62)?;
        let mut phdrs = Vec::with_capacity(phnum);
        for i in 0..phnum {
            let o = phoff as usize + i * phentsize as usize;
            phdrs.push(Phdr {
                kind: u32_at(&data, o)?,
                flags: u32_at(&data, o + 4)?,
                offset: u64_at(&data, o + 8)?,
                vaddr: u64_at(&data, o + 16)?,
                filesz: u64_at(&data, o + 32)?,
                memsz: u64_at(&data, o + 40)?,
            });
        }
        let mut shdrs = Vec::with_capacity(shnum);
        for i in 0..shnum {
            let o = shoff + i * shentsize;
            let Some(name) = u32_at(&data, o) else { break };
            let (Some(kind), Some(flags), Some(addr), Some(offset), Some(size), Some(link)) = (
                u32_at(&data, o + 4),
                u64_at(&data, o + 8),
                u64_at(&data, o + 16),
                u64_at(&data, o + 24),
                u64_at(&data, o + 32),
                u32_at(&data, o + 40),
            ) else {
                break;
            };
            shdrs.push(Shdr { name, kind, flags, addr, offset, size, link });
        }
        Some(Elf { data, kind, entry, phoff, phentsize, phdrs, shdrs, shstrndx })
    }

    pub fn is_pie(&self) -> bool {
        self.kind == ET_DYN
    }

    pub fn has_interp(&self) -> bool {
        self.phdrs.iter().any(|p| p.kind == PT_INTERP)
    }

    /// File offset of `n` bytes at a virtual address, if they are in the file.
    pub fn offset_of(&self, va: u64, n: u64) -> Option<usize> {
        self.phdrs
            .iter()
            .find(|p| p.kind == PT_LOAD && va >= p.vaddr && va + n <= p.vaddr + p.filesz)
            .map(|p| (p.offset + (va - p.vaddr)) as usize)
    }

    pub fn cstr(&self, offset: usize) -> &str {
        let Some(tail) = self.data.get(offset..) else { return "" };
        let end = tail.iter().position(|&b| b == 0).unwrap_or(tail.len());
        std::str::from_utf8(&tail[..end]).unwrap_or("")
    }

    pub fn section_name(&self, s: &Shdr) -> &str {
        match self.shdrs.get(self.shstrndx as usize) {
            Some(strtab) => self.cstr(strtab.offset as usize + s.name as usize),
            None => "",
        }
    }

    /// Symbols of a SHT_SYMTAB or SHT_DYNSYM section, with the offset of its string table.
    pub fn symbols(&self, s: &Shdr) -> (Vec<Sym>, usize) {
        let strtab = self.shdrs.get(s.link as usize).map(|t| t.offset as usize).unwrap_or(0);
        let mut out = Vec::new();
        let mut o = s.offset as usize;
        let end = (s.offset + s.size) as usize;
        while o + 24 <= end && o + 24 <= self.data.len() {
            out.push(Sym {
                name: u32_at(&self.data, o).unwrap(),
                info: self.data[o + 4],
                shndx: u16_at(&self.data, o + 6).unwrap(),
                value: u64_at(&self.data, o + 8).unwrap(),
                size: u64_at(&self.data, o + 16).unwrap(),
            });
            o += 24;
        }
        (out, strtab)
    }

    pub fn relas(&self, s: &Shdr) -> Vec<Rela> {
        let mut out = Vec::new();
        let mut o = s.offset as usize;
        let end = (s.offset + s.size) as usize;
        while o + 24 <= end && o + 24 <= self.data.len() {
            let info = u64_at(&self.data, o + 8).unwrap();
            out.push(Rela {
                offset: u64_at(&self.data, o).unwrap(),
                kind: info as u32,
                sym: (info >> 32) as u32,
                addend: u64_at(&self.data, o + 16).unwrap() as i64,
            });
            o += 24;
        }
        out
    }

    /// The dynamic section as (tag, value) pairs.
    pub fn dynamic(&self) -> Vec<(i64, u64)> {
        let mut out = Vec::new();
        for p in self.phdrs.iter().filter(|p| p.kind == PT_DYNAMIC) {
            let mut o = p.offset as usize;
            let end = (p.offset + p.filesz) as usize;
            while o + 16 <= end && o + 16 <= self.data.len() {
                out.push((u64_at(&self.data, o).unwrap() as i64, u64_at(&self.data, o + 8).unwrap()));
                o += 16;
            }
        }
        out
    }

    /// A string from the dynamic string table.
    pub fn dynstr(&self, dynamic: &[(i64, u64)], index: u64) -> Option<&str> {
        let strtab = dynamic.iter().find(|(t, _)| *t == DT_STRTAB)?.1;
        let offset = self.offset_of(strtab, 1)?;
        Some(self.cstr(offset + index as usize))
    }

    pub fn binds_now(&self) -> bool {
        self.dynamic().iter().any(|&(tag, value)| {
            tag == DT_BIND_NOW
                || (tag == DT_FLAGS && value & DF_BIND_NOW != 0)
                || (tag == DT_FLAGS_1 && value & DF_1_NOW != 0)
        })
    }
}
