//! `nixamura snapshot`: read what a snapshot boot wrote on its console.
//!
//! The level-1 image, booted with nixamura.snapshot=<seconds>, prints one
//! line per (caller, kind of descriptor) it saw (kernel/nixamura/trace.c).
//! Kernel objects are printed as offsets from _stext; the image's System.map
//! turns them back into names. A kind is written "file operations/socket
//! operations/protocol", e.g. socket_file_ops/inet_stream_ops/tcp_prot, with
//! the parts that do not apply left off.
//!
//!   nixamura snapshot --console <log> --system-map <System.map> --out <json>
//!
//! Output (nixamura.snapshot/v1):
//!   entries  per specialized entry: its number and the kinds seen, with counts
//!   sites    per ordinary call site: the mapped file, the offset in it of
//!            the syscall instruction, the call's number and the kinds seen
//!   calls    how many system calls the snapshot covers

use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap};

const MARK: &str = "nixamura-snapshot: ";

pub fn main(args: &[String]) -> Result<(), String> {
    let mut opt: HashMap<&str, &str> = HashMap::new();
    let mut it = args.iter();
    while let Some(a) = it.next() {
        opt.insert(a.as_str(), it.next().ok_or_else(|| format!("{a} needs a value"))?.as_str());
    }
    let need = |k: &str| opt.get(k).copied().ok_or_else(|| format!("missing {k}"));
    let read = |p: &str| {
        std::fs::read(p).map(|b| String::from_utf8_lossy(&b).into_owned()).map_err(|e| format!("{p}: {e}"))
    };

    // Address -> name. Where two names share an address the first in the
    // map is used; kinds only need to be stable and readable.
    let mut names: HashMap<u64, String> = HashMap::new();
    let mut stext = None;
    for line in read(need("--system-map")?)?.lines() {
        let mut f = line.split_whitespace();
        let (Some(addr), Some(_), Some(name)) = (f.next(), f.next(), f.next()) else { continue };
        let Ok(addr) = u64::from_str_radix(addr, 16) else { continue };
        if name == "_stext" {
            stext = Some(addr);
        }
        names.entry(addr).or_insert_with(|| name.to_string());
    }
    let stext = stext.ok_or("System.map has no _stext")?;
    let name_of = |rel: &str| -> Result<Option<String>, String> {
        let rel = u64::from_str_radix(rel, 16).map_err(|_| format!("bad offset {rel}"))?;
        if rel == 0 {
            return Ok(None);
        }
        let addr = stext.wrapping_add(rel);
        Ok(Some(names.get(&addr).cloned().unwrap_or_else(|| format!("{addr:#x}"))))
    };

    // The last complete block.
    let console = read(need("--console")?)?;
    let mut block: Option<Vec<&str>> = None;
    let mut open: Option<Vec<&str>> = None;
    let mut lost = 0u64;
    for line in console.lines() {
        let Some(at) = line.find(MARK) else { continue };
        let rest = line[at + MARK.len()..].trim();
        if rest.starts_with("begin ") {
            open = Some(Vec::new());
        } else if rest.starts_with("end ") {
            if let Some(lines) = open.take() {
                block = Some(lines);
                lost = rest
                    .split(|c: char| !c.is_ascii_digit())
                    .filter(|s| !s.is_empty())
                    .nth(2)
                    .and_then(|s| s.parse().ok())
                    .unwrap_or(0);
            }
        } else if let Some(lines) = open.as_mut() {
            lines.push(rest);
        }
    }
    let block = block.ok_or("the console holds no complete snapshot")?;

    let mut entries: BTreeMap<u64, BTreeMap<String, u64>> = BTreeMap::new();
    let mut sites: BTreeMap<(String, u64, i64), BTreeMap<String, u64>> = BTreeMap::new();
    let mut calls = 0u64;
    for line in block {
        let f: Vec<&str> = line.split_whitespace().collect();
        if f.len() != 8 {
            return Err(format!("snapshot line not understood: {line}"));
        }
        let special: i64 = f[0].parse().map_err(|_| format!("bad entry in: {line}"))?;
        let nr: i64 = f[1].parse().map_err(|_| format!("bad number in: {line}"))?;
        let offset = u64::from_str_radix(f[3], 16).map_err(|_| format!("bad offset in: {line}"))?;
        let count: u64 = f[7].parse().map_err(|_| format!("bad count in: {line}"))?;
        let mut kind = Vec::new();
        for part in &f[4..7] {
            match name_of(part)? {
                Some(name) => kind.push(name),
                None => break,
            }
        }
        let kind = if kind.is_empty() { "-".to_string() } else { kind.join("/") };
        calls += count;
        if special >= 0 {
            *entries.entry(special as u64).or_default().entry(kind).or_default() += count;
        } else if f[2] != "-" && f[2] != "?" {
            *sites.entry((f[2].to_string(), offset, nr)).or_default().entry(kind).or_default() += count;
        }
    }
    let out = json!({
        "schema": "nixamura.snapshot/v1",
        "calls": calls,
        "records_lost": lost,
        "entries": entries.iter().map(|(k, kinds)| json!({"entry": k, "kinds": kinds})).collect::<Vec<Value>>(),
        "sites": sites
            .iter()
            .map(|((object, offset, nr), kinds)| json!({"object": object, "offset": offset, "nr": nr, "kinds": kinds}))
            .collect::<Vec<Value>>(),
    });
    std::fs::write(need("--out")?, serde_json::to_string_pretty(&out).unwrap() + "\n").map_err(|e| e.to_string())?;
    eprintln!("snapshot: {calls} calls, {} specialized entries and {} ordinary sites seen, {lost} records lost", entries.len(), sites.len());
    Ok(())
}
