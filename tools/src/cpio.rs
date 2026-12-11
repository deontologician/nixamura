// SPDX-License-Identifier: GPL-2.0
//! Pack nixamura's initramfs.list into a cpio archive (newc format).
//!
//!   nixamura mkcpio <initramfs.list> <out.cpio>
//!
//! The kernel's own gen_init_cpio cannot represent file names with spaces, and
//! real closures contain them. The list is tab-separated:
//!
//!   dir    <path> <mode> <uid> <gid>
//!   file   <path> <source> <mode> <uid> <gid>
//!   slink  <path> <target> <mode> <uid> <gid>
//!   nod    <path> <mode> <uid> <gid> <c|b> <major> <minor>
//!
//! Output is deterministic: inode numbers count up and every mtime is zero.

use std::fs::{self, File};
use std::io::{BufWriter, Write};

const S_IFDIR: u64 = 0o040000;
const S_IFREG: u64 = 0o100000;
const S_IFLNK: u64 = 0o120000;
const S_IFCHR: u64 = 0o020000;
const S_IFBLK: u64 = 0o060000;

/// The archive being written, and how long it is so far.
struct Archive<W: Write> {
    out: W,
    written: u64,
}

struct Record<'a> {
    ino: u64,
    name: &'a str,
    mode: u64,
    uid: u64,
    gid: u64,
    nlink: u64,
    rdev: (u64, u64),
    /// File content, or a symlink's target.
    data: &'a [u8],
}

impl<W: Write> Archive<W> {
    fn write(&mut self, bytes: &[u8]) -> Result<(), String> {
        self.written += bytes.len() as u64;
        self.out.write_all(bytes).map_err(|error| format!("write: {error}"))
    }

    /// Pad with zeros to a multiple of `block`.
    fn pad(&mut self, block: u64) -> Result<(), String> {
        let fill = (block - self.written % block) % block;
        self.write(&vec![0; fill as usize])
    }

    fn record(&mut self, record: Record) -> Result<(), String> {
        let Record { ino, name, mode, uid, gid, nlink, rdev, data } = record;
        let name_len = name.len() as u64 + 1;
        // ino, mode, uid, gid, nlink, mtime, size, dev major and minor, rdev
        // major and minor, name length, checksum.
        let fields = [ino, mode, uid, gid, nlink, 0, data.len() as u64, 0, 0, rdev.0, rdev.1, name_len, 0];
        let mut header = String::from("070701");
        for field in fields {
            header.push_str(&format!("{field:08X}"));
        }
        self.write(header.as_bytes())?;
        self.write(name.as_bytes())?;
        self.write(&[0])?;
        // Header and name end on a 4-byte boundary, and so does the data.
        // Every record starts on one, so padding the total pads each part.
        self.pad(4)?;
        self.write(data)?;
        self.pad(4)
    }
}

fn number(text: &str, radix: u32, line: &str) -> Result<u64, String> {
    u64::from_str_radix(text, radix).map_err(|_| format!("bad number '{text}' in entry: {line}"))
}

pub fn main(args: &[String]) -> Result<(), String> {
    let (listing, target, replace) = match args {
        [listing, target] => (listing, target, None),
        [listing, target, replace] => (listing, target, Some(replace)),
        _ => return Err("usage: nixamura mkcpio <initramfs.list> <out.cpio> [<replace.tsv>]".into()),
    };
    // Original file -> the rewritten copy that goes into the image under
    // the original's name (`nixamura specialize` writes this).
    let mut replaced: std::collections::HashMap<String, String> = std::collections::HashMap::new();
    if let Some(replace) = replace {
        let text = fs::read_to_string(replace).map_err(|error| format!("{replace}: {error}"))?;
        let base = std::path::Path::new(replace).parent().unwrap_or(std::path::Path::new("."));
        for line in text.split('\n').filter(|line| !line.is_empty()) {
            let (from, to) = line.split_once('\t').ok_or_else(|| format!("{replace}: malformed line: {line}"))?;
            replaced.insert(from.to_string(), base.join(to).to_string_lossy().into_owned());
        }
    }
    let mut used = 0;
    let lines = fs::read_to_string(listing).map_err(|error| format!("{listing}: {error}"))?;
    let out = File::create(target).map_err(|error| format!("{target}: {error}"))?;
    let mut archive = Archive { out: BufWriter::new(out), written: 0 };
    let mut ino = 0;
    for line in lines.split('\n') {
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let fields: Vec<&str> = line.split('\t').collect();
        let malformed = || format!("malformed entry: {line}");
        let (&kind, &path, rest) = match fields.as_slice() {
            [kind, path, rest @ ..] => (kind, path, rest),
            _ => return Err(malformed()),
        };
        ino += 1;
        let name = path.trim_start_matches('/');
        let octal = |text| number(text, 8, line);
        let decimal = |text| number(text, 10, line);
        let mut record = Record { ino, name, mode: 0, uid: 0, gid: 0, nlink: 1, rdev: (0, 0), data: &[] };
        match (kind, rest) {
            ("dir", &[mode, uid, gid]) => {
                record.mode = S_IFDIR | octal(mode)?;
                (record.uid, record.gid, record.nlink) = (decimal(uid)?, decimal(gid)?, 2);
                archive.record(record)?;
            }
            ("slink", &[link, mode, uid, gid]) => {
                record.mode = S_IFLNK | octal(mode)?;
                (record.uid, record.gid, record.data) = (decimal(uid)?, decimal(gid)?, link.as_bytes());
                archive.record(record)?;
            }
            ("file", &[source, mode, uid, gid]) => {
                let source = match replaced.get(source) {
                    Some(copy) => {
                        used += 1;
                        copy.as_str()
                    }
                    None => source,
                };
                let data = fs::read(source).map_err(|error| format!("{source}: {error}"))?;
                record.mode = S_IFREG | octal(mode)?;
                (record.uid, record.gid, record.data) = (decimal(uid)?, decimal(gid)?, &data);
                archive.record(record)?;
            }
            ("nod", &[mode, uid, gid, dev, major, minor]) => {
                record.mode = if dev == "c" { S_IFCHR } else { S_IFBLK } | octal(mode)?;
                (record.uid, record.gid, record.rdev) = (decimal(uid)?, decimal(gid)?, (decimal(major)?, decimal(minor)?));
                archive.record(record)?;
            }
            ("dir" | "slink" | "file" | "nod", _) => return Err(malformed()),
            _ => return Err(format!("unknown entry kind '{kind}'")),
        }
    }
    if used != replaced.len() {
        return Err(format!("{} rewritten files, but only {used} of them are in the image", replaced.len()));
    }
    let trailer = Record { ino: 0, name: "TRAILER!!!", mode: 0, uid: 0, gid: 0, nlink: 1, rdev: (0, 0), data: &[] };
    archive.record(trailer)?;
    archive.pad(512)?;
    archive.out.flush().map_err(|error| format!("{target}: {error}"))
}
