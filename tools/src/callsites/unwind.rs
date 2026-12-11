// SPDX-License-Identifier: GPL-2.0
//! Unwind information for copied functions.
//!
//! A copy of a function that calls other functions can have an exception
//! pass through it, and the unwinder then needs the copy's frame described
//! just as the original's is. The description (an FDE in `.eh_frame`) is
//! position-relative, so it can be copied too: the same instructions, the
//! same language-specific data, a new start address. The lookup table the
//! unwinder searches (`.eh_frame_hdr`) is rebuilt with the new entries added
//! and the program header that names it is pointed at the rebuilt one.
//!
//! Anything in an unfamiliar encoding makes `copy` refuse, and the function
//! is then not copied at all.

use crate::elf::{self, Elf};

pub const PT_GNU_EH_FRAME: u32 = 0x6474_e550;

const PCREL_SDATA4: u8 = 0x1b;
const OMIT: u8 = 0xff;

pub struct Unwind {
    phdr: usize,
    eh_frame: u64,
    /// (function start, FDE address), sorted, as the original table has them.
    table: Vec<(u64, u64)>,
    /// CIEs already copied: original address -> offset in `blob`.
    cies: Vec<(u64, usize)>,
    /// New CIEs and FDEs, with where each position-relative field must
    /// point: (offset of a 4-byte field in the blob, absolute target).
    blob: Vec<u8>,
    fix: Vec<(usize, u64)>,
    /// (new function start, offset of its FDE in the blob)
    added: Vec<(u64, usize)>,
}

struct Cie {
    /// Offset within the CIE of the personality pointer, when it is position-relative.
    personality: Option<usize>,
    fde_enc: u8,
    lsda_enc: u8,
    has_aug: bool,
}

fn uleb(d: &[u8], o: &mut usize) -> Option<u64> {
    let mut v = 0u64;
    let mut shift = 0;
    loop {
        let b = *d.get(*o)?;
        *o += 1;
        if shift < 64 {
            v |= ((b & 0x7f) as u64) << shift;
        }
        shift += 7;
        if b & 0x80 == 0 {
            return Some(v);
        }
    }
}

impl Unwind {
    pub fn load(elf: &Elf) -> Option<Unwind> {
        let phdr = elf.phdrs.iter().position(|p| p.kind == PT_GNU_EH_FRAME)?;
        let p = &elf.phdrs[phdr];
        let o = elf.offset_of(p.vaddr, 12)?;
        let d = &elf.data;
        // version, eh_frame_ptr encoding, count encoding (udata4), table
        // encoding (relative to the header, sdata4)
        if d[o] != 1 || d[o + 1] != PCREL_SDATA4 || d[o + 2] != 0x03 || d[o + 3] != 0x3b {
            return None;
        }
        let rel = |at: usize| elf::u32_at(d, at).map(|v| v as i32 as i64);
        let eh_frame = (p.vaddr as i64 + 4 + rel(o + 4)?) as u64;
        let count = elf::u32_at(d, o + 8)? as usize;
        let t = elf.offset_of(p.vaddr + 12, count as u64 * 8)?;
        let mut table = Vec::with_capacity(count);
        for k in 0..count {
            let loc = (p.vaddr as i64 + rel(t + k * 8)?) as u64;
            let fde = (p.vaddr as i64 + rel(t + k * 8 + 4)?) as u64;
            table.push((loc, fde));
        }
        if !table.windows(2).all(|w| w[0].0 <= w[1].0) {
            return None;
        }
        Some(Unwind { phdr, eh_frame, table, cies: Vec::new(), blob: Vec::new(), fix: Vec::new(), added: Vec::new() })
    }

    fn cie(elf: &Elf, va: u64) -> Result<(Cie, usize), String> {
        let bad = || "unfamiliar unwind information".to_string();
        let o = elf.offset_of(va, 4).ok_or_else(bad)?;
        let d = &elf.data;
        let len = elf::u32_at(d, o).ok_or_else(bad)? as usize;
        if len == 0xffff_ffff || len < 8 || elf.offset_of(va, len as u64 + 4).is_none() {
            return Err(bad());
        }
        let d = &d[o..o + 4 + len];
        if elf::u32_at(d, 4) != Some(0) {
            return Err(bad());
        }
        let version = d[8];
        if version != 1 && version != 3 {
            return Err(bad());
        }
        let mut p = 9;
        let aug_start = p;
        while *d.get(p).ok_or_else(bad)? != 0 {
            p += 1;
        }
        let aug = d[aug_start..p].to_vec();
        p += 1;
        uleb(d, &mut p).ok_or_else(bad)?; // code alignment
        uleb(d, &mut p).ok_or_else(bad)?; // data alignment (signed, same length)
        if version == 1 {
            p += 1;
        } else {
            uleb(d, &mut p).ok_or_else(bad)?;
        }
        let mut cie = Cie { personality: None, fde_enc: 0, lsda_enc: OMIT, has_aug: false };
        if aug.first() == Some(&b'z') {
            cie.has_aug = true;
            uleb(d, &mut p).ok_or_else(bad)?;
            for c in &aug[1..] {
                match c {
                    b'R' => {
                        cie.fde_enc = *d.get(p).ok_or_else(bad)?;
                        p += 1;
                    }
                    b'L' => {
                        cie.lsda_enc = *d.get(p).ok_or_else(bad)?;
                        p += 1;
                    }
                    b'P' => {
                        let enc = *d.get(p).ok_or_else(bad)?;
                        p += 1;
                        // Position-relative, four bytes, possibly indirect.
                        if enc & 0x7f != PCREL_SDATA4 {
                            return Err(bad());
                        }
                        cie.personality = Some(p);
                        p += 4;
                    }
                    b'S' => {}
                    _ => return Err(bad()),
                }
            }
        } else if !aug.is_empty() {
            return Err(bad());
        }
        if cie.fde_enc != PCREL_SDATA4 {
            return Err(bad());
        }
        Ok((cie, 4 + len))
    }

    /// Where the function that starts at `from` ends, by its description.
    /// Code after a function's last return (an exception landing pad) is
    /// still part of it.
    pub fn end_of(&self, elf: &Elf, from: u64) -> Option<u64> {
        let k = self.table.binary_search_by_key(&from, |(loc, _)| *loc).ok()?;
        let o = elf.offset_of(self.table[k].1, 16)?;
        Some(from + elf::u32_at(&elf.data, o + 12)? as u64)
    }

    /// Describe the copy at `to` of the `size` bytes of code at `from`.
    /// `copy_len` is how long the copy is (it can have gained a few bytes at
    /// its end). Nothing is recorded unless all of it can be.
    pub fn copy(&mut self, elf: &Elf, from: u64, size: u64, to: u64, copy_len: u64) -> Result<(), String> {
        let bad = || "unfamiliar unwind information".to_string();
        let first = self.table.partition_point(|(loc, _)| *loc < from);
        // A description that starts before the copied code and reaches into
        // it cannot be re-based.
        if let Some((_, fde)) = first.checked_sub(1).map(|k| self.table[k]) {
            let o = elf.offset_of(fde, 16).ok_or_else(bad)?;
            let begin = (fde as i64 + 8 + elf::u32_at(&elf.data, o + 8).ok_or_else(bad)? as i32 as i64) as u64;
            let range = elf::u32_at(&elf.data, o + 12).ok_or_else(bad)? as u64;
            if begin + range > from {
                return Err("it starts inside a function's unwind range".into());
            }
        }
        let (mut blob, mut fix, mut cies, mut added) = (Vec::new(), Vec::new(), Vec::new(), Vec::new());
        let base = self.blob.len();
        for (loc, fde) in self.table[first..].iter().take_while(|(loc, _)| *loc < from + size) {
            let o = elf.offset_of(*fde, 8).ok_or_else(bad)?;
            let len = elf::u32_at(&elf.data, o).ok_or_else(bad)? as usize;
            if len == 0xffff_ffff || len < 12 || elf.offset_of(*fde, len as u64 + 4).is_none() {
                return Err(bad());
            }
            let d = &elf.data[o..o + 4 + len];
            let cie_va = fde + 4 - elf::u32_at(d, 4).ok_or_else(bad)? as u64;
            let (cie, cie_len) = Self::cie(elf, cie_va)?;
            let begin = (*fde as i64 + 8 + elf::u32_at(d, 8).ok_or_else(bad)? as i32 as i64) as u64;
            let range = elf::u32_at(d, 12).ok_or_else(bad)? as u64;
            if begin != *loc {
                return Err(bad());
            }
            let known = self.cies.iter().chain(cies.iter()).find(|(va, _)| *va == cie_va).map(|(_, at)| *at);
            let cie_at = match known {
                Some(at) => at,
                None => {
                    let at = base + blob.len();
                    let co = elf.offset_of(cie_va, cie_len as u64).ok_or_else(bad)?;
                    blob.extend_from_slice(&elf.data[co..co + cie_len]);
                    if let Some(p) = cie.personality {
                        let old = (cie_va as i64 + p as i64 + elf::u32_at(&elf.data, co + p).ok_or_else(bad)? as i32 as i64) as u64;
                        fix.push((at + p, old));
                    }
                    cies.push((cie_va, at));
                    at
                }
            };
            let at = base + blob.len();
            blob.extend_from_slice(d);
            let b = blob.len() - d.len();
            blob[b + 4..b + 8].copy_from_slice(&((at + 4 - cie_at) as u32).to_le_bytes());
            let new_begin = to + (begin - from);
            fix.push((at + 8, new_begin));
            let new_range = range.min(to + copy_len - new_begin);
            blob[b + 12..b + 16].copy_from_slice(&(new_range as u32).to_le_bytes());
            let mut p = 16;
            if cie.has_aug {
                let aug_len = uleb(d, &mut p).ok_or_else(bad)?;
                if cie.lsda_enc != OMIT && aug_len > 0 {
                    if cie.lsda_enc != PCREL_SDATA4 || aug_len < 4 {
                        return Err(bad());
                    }
                    let rel = elf::u32_at(d, p).ok_or_else(bad)? as i32 as i64;
                    if rel != 0 {
                        let lsda = (*fde as i64 + p as i64 + rel) as u64;
                        Self::check_lsda(elf, lsda, range.min(from + size - begin))?;
                        fix.push((at + p, lsda));
                    }
                }
            }
            added.push((new_begin, at));
        }
        self.blob.extend_from_slice(&blob);
        self.fix.extend(fix);
        self.cies.extend(cies);
        self.added.extend(added);
        Ok(())
    }

    /// The language-specific data gives landing pads as offsets from the
    /// function's start. They mean the same in the copy only if every one
    /// lies inside the copied code.
    fn check_lsda(elf: &Elf, va: u64, size: u64) -> Result<(), String> {
        let bad = || "unfamiliar exception table".to_string();
        let o = elf.offset_of(va, 4).ok_or_else(bad)?;
        let d = &elf.data[o..];
        let mut p = 0;
        if *d.get(p).ok_or_else(bad)? != OMIT {
            return Err(bad()); // landing pads relative to something else
        }
        p += 1;
        let ttype = *d.get(p).ok_or_else(bad)?;
        p += 1;
        if ttype != OMIT {
            uleb(d, &mut p).ok_or_else(bad)?;
        }
        let enc = *d.get(p).ok_or_else(bad)?;
        p += 1;
        let len = uleb(d, &mut p).ok_or_else(bad)? as usize;
        let end = p + len;
        if end > d.len() {
            return Err(bad());
        }
        let field = |p: &mut usize| -> Option<u64> {
            match enc {
                0x01 => uleb(d, p),
                0x03 => {
                    let v = elf::u32_at(d, *p)? as u64;
                    *p += 4;
                    Some(v)
                }
                _ => None,
            }
        };
        while p < end {
            let start = field(&mut p).ok_or_else(bad)?;
            let len = field(&mut p).ok_or_else(bad)?;
            let pad = field(&mut p).ok_or_else(bad)?;
            uleb(d, &mut p).ok_or_else(bad)?;
            if start + len > size || pad >= size {
                return Err("an exception handler lies outside the copied code".into());
            }
        }
        Ok(())
    }

    pub fn is_empty(&self) -> bool {
        self.added.is_empty()
    }

    /// How many bytes `emit` will produce.
    pub fn len(&self) -> usize {
        ((self.blob.len() + 3) & !3) + 12 + (self.table.len() + self.added.len()) * 8
    }

    /// The new records and the new lookup table, to be loaded at `va`.
    /// Returns the bytes and where in them the table header starts.
    pub fn emit(&self, va: u64) -> Result<(Vec<u8>, usize), String> {
        let far = || "unwind information out of reach".to_string();
        let mut out = self.blob.clone();
        for (at, target) in &self.fix {
            let rel = i32::try_from(*target as i64 - (va as i64 + *at as i64)).map_err(|_| far())?;
            out[*at..*at + 4].copy_from_slice(&rel.to_le_bytes());
        }
        out.resize((out.len() + 3) & !3, 0);
        let hdr = out.len();
        let hdr_va = va + hdr as u64;
        let mut table = self.table.clone();
        table.extend(self.added.iter().map(|(loc, at)| (*loc, va + *at as u64)));
        table.sort();
        out.extend_from_slice(&[1, PCREL_SDATA4, 0x03, 0x3b]);
        let rel = i32::try_from(self.eh_frame as i64 - (hdr_va as i64 + 4)).map_err(|_| far())?;
        out.extend_from_slice(&rel.to_le_bytes());
        out.extend_from_slice(&(table.len() as u32).to_le_bytes());
        for (loc, fde) in table {
            for v in [loc, fde] {
                let rel = i32::try_from(v as i64 - hdr_va as i64).map_err(|_| far())?;
                out.extend_from_slice(&rel.to_le_bytes());
            }
        }
        debug_assert_eq!(out.len(), self.len());
        Ok((out, hdr))
    }

    /// Point the program header at the table `emit` produced.
    pub fn repoint(&self, elf: &Elf, buf: &mut [u8], file_off: u64, va: u64, len: u64) {
        let ph = elf.phoff as usize + self.phdr * elf.phentsize as usize;
        buf[ph + 8..ph + 16].copy_from_slice(&file_off.to_le_bytes());
        buf[ph + 16..ph + 24].copy_from_slice(&va.to_le_bytes());
        buf[ph + 24..ph + 32].copy_from_slice(&va.to_le_bytes());
        buf[ph + 32..ph + 40].copy_from_slice(&len.to_le_bytes());
        buf[ph + 40..ph + 48].copy_from_slice(&len.to_le_bytes());
    }
}
