// SPDX-License-Identifier: GPL-2.0
//! Level 1: one kernel entry per kind of call site, and programs that use it.
//!
//!   nixamura specialize --syscalls syscalls.json --table syscalls.tsv --out DIR
//!
//! Reads the call-site analysis and gives every distinct (system call,
//! constant arguments) combination a specialized system call number. Writes:
//!
//!   special.c     the kernel entries: each checks that the constants are
//!                 what the analysis said, then runs the ordinary handler
//!                 with them folded in (the compiler specializes the
//!                 handler's code for those values at link time). A mismatch
//!                 takes the ordinary path and is counted, so a wrong
//!                 analysis of the arguments costs speed, not correctness.
//!   elf/          rewritten copies of the closure's objects, whose call
//!                 sites load the specialized numbers
//!   replace.tsv   original path -> rewritten copy, for the image builder
//!   special.json  what was done and what was left generic, with reasons
//!
//! Two ways a call site is pointed at its entry:
//!
//!   in place   the instruction that loads the call number sits in the same
//!              function as the constants. Its immediate is overwritten.
//!   unwrapped  the constants are supplied by a caller of a library wrapper.
//!              The wrapper is copied once per kind of call, the copy's
//!              number is overwritten, and that one call site is sent to
//!              the copy.
//!
//! Sites whose number or arguments come from run-time input keep the
//! ordinary call.

use crate::callsites::{self, Done, Step};
use crate::elf::Elf;
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::os::unix::fs::PermissionsExt;

pub const BASE: usize = 1024;
pub const LIMIT: usize = 4096;
const REGS: [&str; 6] = ["di", "si", "dx", "r10", "r8", "r9"];

type Key = (i64, [Option<i64>; 6]);

#[derive(Default)]
struct Plan {
    imm: BTreeMap<u64, u32>,
    /// identity -> (function, immediates to set in the copy)
    clone: BTreeMap<String, (String, BTreeMap<u64, u32>)>,
    redirect: Vec<Redirect>,
}

struct Redirect {
    at: u64,
    len: u8,
    kind: u8,
    callee: String,
    ident: String,
    provider: String,
}

fn parse_hex(v: &Value) -> u64 {
    v.as_str().and_then(|s| u64::from_str_radix(s.trim_start_matches("0x"), 16).ok()).unwrap_or(0)
}

fn args_of(v: &Value) -> [Option<i64>; 6] {
    let mut out = [None; 6];
    for (i, a) in v.as_array().into_iter().flatten().take(6).enumerate() {
        out[i] = a.as_i64();
    }
    out
}

struct Keys<'a> {
    table: &'a HashMap<i64, (usize, String, String)>,
    numbers: HashMap<Key, usize>,
    order: Vec<Key>,
}

impl Keys<'_> {
    /// The specialization a call belongs to: its number and the arguments
    /// that are constant. None when nothing is constant.
    fn key_of(&self, nr: i64, args: [Option<i64>; 6]) -> Option<Key> {
        let (arity, _, entry) = self.table.get(&nr)?;
        if entry == "-" || entry.is_empty() {
            return None;
        }
        let mut consts = [None; 6];
        consts[..*arity].copy_from_slice(&args[..*arity]);
        consts.iter().any(|c| c.is_some()).then_some((nr, consts))
    }

    fn number(&mut self, key: Key) -> Option<u32> {
        if let Some(k) = self.numbers.get(&key) {
            return Some((BASE + k) as u32);
        }
        if self.order.len() >= LIMIT {
            return None;
        }
        self.numbers.insert(key, self.order.len());
        self.order.push(key);
        Some((BASE + self.order.len() - 1) as u32)
    }
}

pub fn main(args: &[String]) -> Result<(), String> {
    let mut opt: HashMap<&str, &str> = HashMap::new();
    let mut it = args.iter();
    while let Some(a) = it.next() {
        opt.insert(a.as_str(), it.next().ok_or_else(|| format!("{a} needs a value"))?.as_str());
    }
    let need = |k: &str| opt.get(k).copied().ok_or_else(|| format!("missing {k}"));
    let read = |p: &str| std::fs::read_to_string(p).map_err(|e| format!("{p}: {e}"));
    let sc: Value = serde_json::from_str(&read(need("--syscalls")?)?).map_err(|e| format!("syscalls: {e}"))?;
    let (_, rows) = callsites::read_arity(need("--table")?)?;
    let table: HashMap<i64, (usize, String, String)> =
        rows.into_iter().map(|(nr, n, name, entry)| (nr, (n, name, entry))).collect();
    let out_dir = need("--out")?;
    std::fs::create_dir_all(format!("{out_dir}/elf")).map_err(|e| format!("{out_dir}: {e}"))?;

    let mut keys = Keys { table: &table, numbers: HashMap::new(), order: Vec::new() };
    let mut plans: BTreeMap<String, Plan> = BTreeMap::new();
    let mut skipped: BTreeMap<String, usize> = BTreeMap::new();
    let mut skip = |why: &str| *skipped.entry(why.to_string()).or_default() += 1;
    let mut in_place = 0usize;

    let empty = Vec::new();
    let sites = sc["sites"].as_array().unwrap_or(&empty);
    let local = &sc["local"];
    let view_of = |object: &str, site: &str| -> Option<(i64, [Option<i64>; 6], u64)> {
        let v = local.get(object)?.get(site)?;
        Some((v["nr"].as_i64()?, args_of(&v["args"]), parse_hex(&v["nr_imm"])))
    };

    // In place: the site's own function supplies the constants.
    let mut by_imm: BTreeMap<(String, u64), BTreeSet<Option<Key>>> = BTreeMap::new();
    for s in sites {
        let (object, site) = (s["object"].as_str().unwrap_or(""), s["site"].as_str().unwrap_or(""));
        if let Some((nr, view_args, imm)) = view_of(object, site) {
            by_imm.entry((object.to_string(), imm)).or_default().insert(keys.key_of(nr, view_args));
        }
    }
    for ((object, imm), ks) in by_imm {
        if let (1, Some(Some(key))) = (ks.len(), ks.iter().next()) {
            if let Some(n) = keys.number(*key) {
                plans.entry(object).or_default().imm.insert(imm, n);
                in_place += 1;
            }
        }
    }

    // Unwrapped: a caller of a wrapper supplies the constants.
    let nonempty = |v: &Value| v.as_array().is_some_and(|a| !a.is_empty());
    let blocked = if nonempty(&sc["loader_overrides"]) {
        Some("a reached file names a dynamic loader override")
    } else if nonempty(&sc["pthread_cancel_users"]) {
        Some("a program uses pthread_cancel, which unwinds through wrappers")
    } else {
        None
    };
    struct Via<'a> {
        len: u8,
        kind: u8,
        callee: &'a str,
        provider: &'a str,
        /// site -> the specializations this call instruction reaches it with
        per_site: BTreeMap<&'a str, BTreeSet<Option<Key>>>,
    }
    let mut calls: BTreeMap<(&str, u64), Via> = BTreeMap::new();
    let mut deeper = 0usize;
    for s in sites {
        let (object, site) = (s["object"].as_str().unwrap_or(""), s["site"].as_str().unwrap_or(""));
        let view = view_of(object, site);
        for c in s["calls"].as_array().into_iter().flatten() {
            let nr = c["nr"].as_i64().unwrap_or(-1);
            let key = keys.key_of(nr, args_of(&c["args"]));
            for v in c["via"].as_array().into_iter().flatten() {
                let (callee, importer) = (v["callee"].as_str().unwrap_or("-"), v["object"].as_str().unwrap_or(""));
                let kind = v["kind"].as_u64().unwrap_or(0) as u8;
                if callee == "-" || importer == object || !(callsites::K_CALL..=callsites::K_JMP_MEM).contains(&kind)
                {
                    continue;
                }
                if v["depth"].as_u64() != Some(1) {
                    deeper += usize::from(key.is_some());
                    continue;
                }
                let via = calls.entry((importer, parse_hex(&v["at"]))).or_insert_with(|| Via {
                    len: v["len"].as_u64().unwrap_or(0) as u8,
                    kind,
                    callee,
                    provider: object,
                    per_site: BTreeMap::new(),
                });
                // Without a number the copy could be patched with, the site stays generic.
                let usable = view.is_some_and(|(view_nr, _, _)| view_nr == nr);
                via.per_site.entry(site).or_default().insert(if usable { key } else { None });
            }
        }
    }
    for ((importer, at), via) in &calls {
        if let Some(why) = blocked {
            skip(why);
            continue;
        }
        if sc["wrappers"][via.callee].as_str() != Some(via.provider) {
            skip("the wrapper's name has more than one provider");
            continue;
        }
        let mut imms: BTreeMap<u64, u32> = BTreeMap::new();
        let mut ok = true;
        for (site, ks) in &via.per_site {
            if ks.len() != 1 {
                ok = false;
                break;
            }
            let Some(key) = ks.iter().next().unwrap() else { continue };
            let Some((_, _, imm)) = view_of(via.provider, site) else { continue };
            match keys.number(*key) {
                Some(n) if *imms.entry(imm).or_insert(n) == n => {}
                _ => {
                    ok = false;
                    break;
                }
            }
        }
        if !ok {
            skip("one call instruction reaches a site in more than one way");
            continue;
        }
        if imms.is_empty() {
            continue;
        }
        let ident = format!(
            "{}:{}",
            via.callee,
            imms.iter().map(|(a, n)| format!("{a:#x}={n}")).collect::<Vec<_>>().join(",")
        );
        plans
            .entry(via.provider.to_string())
            .or_default()
            .clone
            .insert(ident.clone(), (via.callee.to_string(), imms));
        plans.entry(importer.to_string()).or_default().redirect.push(Redirect {
            at: *at,
            len: via.len,
            kind: via.kind,
            callee: via.callee.to_string(),
            ident,
            provider: via.provider.to_string(),
        });
    }
    if deeper > 0 {
        *skipped.entry("constants supplied more than one call above the wrapper".into()).or_default() += deeper;
    }

    // Rewrite. Pass 1 learns where each copy lands; pass 2 writes the result.
    let load = |path: &str| -> Result<Elf, String> {
        Elf::parse(std::fs::read(path).map_err(|e| format!("{path}: {e}"))?).ok_or_else(|| format!("{path}: not ELF"))
    };
    let steps_for = |plan: &Plan, distances: Option<&HashMap<(String, String), i64>>| -> (Vec<Step>, usize) {
        let mut steps: Vec<Step> = plan.imm.iter().map(|(a, n)| Step::Imm { vaddr: *a, value: *n }).collect();
        for (id, (_, (callee, imms))) in plan.clone.iter().enumerate() {
            steps.push(Step::Clone {
                id,
                symbol: callee.clone(),
                imms: imms.iter().map(|(a, n)| (*a, *n)).collect(),
            });
        }
        let mut uncopied = 0;
        if let Some(distances) = distances {
            for (id, r) in plan.redirect.iter().enumerate() {
                match distances.get(&(r.provider.clone(), r.ident.clone())) {
                    Some(d) => steps.push(Step::Redirect {
                        id,
                        vaddr: r.at,
                        len: r.len,
                        kind: r.kind,
                        symbol: r.callee.clone(),
                        distance: *d,
                    }),
                    None => uncopied += 1,
                }
            }
        }
        (steps, uncopied)
    };
    let mut distances: HashMap<(String, String), i64> = HashMap::new();
    let mut uncopyable: BTreeMap<String, usize> = BTreeMap::new();
    for (object, plan) in plans.iter().filter(|(_, p)| !p.clone.is_empty()) {
        let elf = load(object)?;
        let (steps, _) = steps_for(plan, None);
        let (_, done) = callsites::rewrite(object, &elf, &steps);
        let idents: Vec<&String> = plan.clone.keys().collect();
        let mut clone_index = 0;
        for (step, d) in steps.iter().zip(&done) {
            if let Step::Clone { .. } = step {
                match d {
                    Done::Cloned(id, delta) => {
                        distances.insert((object.clone(), idents[*id].clone()), *delta);
                    }
                    Done::Skipped(why) => {
                        let why = why.split_once(": ").map(|(_, w)| w).unwrap_or(why);
                        *uncopyable.entry(why.to_string()).or_default() += 1;
                    }
                    _ => {}
                }
                clone_index += 1;
            }
        }
        let _ = clone_index;
    }
    let mut unwrapped = 0usize;
    let mut replace: Vec<(String, String)> = Vec::new();
    for (i, (object, plan)) in plans.iter().enumerate() {
        let elf = load(object)?;
        let (steps, uncopied) = steps_for(plan, Some(&distances));
        if uncopied > 0 {
            *skipped.entry("the wrapper could not be copied".into()).or_default() += uncopied;
        }
        let (bytes, done) = callsites::rewrite(object, &elf, &steps);
        let idents: Vec<&String> = plan.clone.keys().collect();
        for d in &done {
            match d {
                Done::Redirected(_) => unwrapped += 1,
                Done::Cloned(id, delta) => {
                    if distances.get(&(object.clone(), idents[*id].clone())) != Some(delta) {
                        return Err(format!("{object}: a copied function moved between passes"));
                    }
                }
                Done::Skipped(why) => *skipped.entry(why.clone()).or_default() += 1,
                Done::Patched => {}
            }
        }
        let name = object.rsplit('/').next().unwrap_or("object");
        let out = format!("{out_dir}/elf/{i}-{name}");
        std::fs::write(&out, bytes).map_err(|e| format!("{out}: {e}"))?;
        let mode = std::fs::metadata(object).map(|m| m.permissions().mode()).unwrap_or(0o555);
        std::fs::set_permissions(&out, std::fs::Permissions::from_mode(mode | 0o200)).map_err(|e| e.to_string())?;
        replace.push((object.clone(), out));
    }
    let tsv: String = replace.iter().map(|(a, b)| format!("{a}\t{b}\n")).collect();
    std::fs::write(format!("{out_dir}/replace.tsv"), tsv).map_err(|e| e.to_string())?;

    // The kernel entries.
    let ordered = &keys.order;
    let mut c: Vec<String> = [
        "// SPDX-License-Identifier: GPL-2.0",
        "/* GENERATED by `nixamura specialize` from the closure's call sites. Do not edit. */",
        "#include <linux/kernel.h>",
        "#include <linux/nixamura.h>",
        "#include <linux/ptrace.h>",
        "",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect();
    let entries: BTreeSet<&str> = ordered.iter().map(|(nr, _)| table[nr].2.as_str()).collect();
    for entry in &entries {
        c.push(format!("long __x64_{entry}(const struct pt_regs *regs);"));
    }
    let generic: String = ordered.iter().map(|(nr, _)| format!("{nr}, ")).collect();
    c.push(String::new());
    c.push(format!("const unsigned int nxm_sc_count = {};", ordered.len()));
    c.push(format!("const unsigned short nxm_sc_generic[] = {{{generic}0}};"));
    c.push(format!("unsigned long nxm_sc_hits[{}];", ordered.len() + 1));
    c.push(format!("unsigned long nxm_sc_misses[{}];", ordered.len() + 1));
    c.push("const char *const nxm_sc_names[] = {".into());
    let mut report_entries = Vec::new();
    for (k, (nr, consts)) in ordered.iter().enumerate() {
        let (arity, name, _) = &table[nr];
        let shown: Vec<String> =
            consts[..*arity].iter().map(|v| v.map(|v| format!("{:#x}", v as u64)).unwrap_or_else(|| "_".into())).collect();
        let what = format!("{name}({})", shown.join(", "));
        c.push(format!("\t\"{what}\","));
        report_entries.push(json!({"number": BASE + k, "call": what}));
    }
    c.extend(["\t\"\"".to_string(), "};".into(), String::new()]);
    for (k, (nr, consts)) in ordered.iter().enumerate() {
        let entry = &table[nr].2;
        let fixed: Vec<(usize, u64)> = consts.iter().enumerate().filter_map(|(i, v)| v.map(|v| (i, v as u64))).collect();
        let checks: Vec<String> = fixed.iter().map(|(i, v)| format!("regs->{} != {v:#x}UL", REGS[*i])).collect();
        c.push(format!("static long nxm_sc_{k}(const struct pt_regs *regs)"));
        c.push("{".into());
        c.push("\tstruct pt_regs r;".into());
        c.push(String::new());
        c.push(format!("\tif (unlikely({})) {{", checks.join(" || ")));
        c.push(format!("\t\tnxm_sc_misses[{k}]++;"));
        c.push(format!("\t\treturn __x64_{entry}(regs);"));
        c.push("\t}".into());
        c.push(format!("\tnxm_sc_hits[{k}]++;"));
        c.push("\tr = *regs;".into());
        for (i, v) in &fixed {
            c.push(format!("\tr.{} = {v:#x}UL;", REGS[*i]));
        }
        c.push(format!("\t__attribute__((always_inline)) return __x64_{entry}(&r);"));
        c.push("}".into());
        c.push(String::new());
    }
    c.push("long nxm_sc_call(const struct pt_regs *regs, unsigned int which)".into());
    c.push("{".into());
    c.push("\tswitch (which) {".into());
    for k in 0..ordered.len() {
        c.push(format!("\tcase {k}: return nxm_sc_{k}(regs);"));
    }
    c.extend(["\t}".to_string(), "\treturn -ENOSYS;".into(), "}".into(), String::new()]);
    std::fs::write(format!("{out_dir}/special.c"), c.join("\n")).map_err(|e| e.to_string())?;

    let generic_sites = sites
        .iter()
        .filter(|s| {
            s["calls"]
                .as_array()
                .into_iter()
                .flatten()
                .all(|c| keys.key_of(c["nr"].as_i64().unwrap_or(-1), args_of(&c["args"])).is_none())
        })
        .count();
    let report = json!({
        "schema": "nixamura.special/v1",
        "entries": report_entries,
        "in_place": in_place,
        "unwrapped": unwrapped,
        "wrapper_copies": distances.len(),
        "call_sites_through_wrappers": calls.len(),
        "sites": sites.len(),
        "generic_sites": generic_sites,
        "skipped": skipped,
        "uncopyable_wrappers": uncopyable,
        "objects_rewritten": replace.len(),
    });
    std::fs::write(format!("{out_dir}/special.json"), serde_json::to_string_pretty(&report).unwrap() + "\n")
        .map_err(|e| e.to_string())?;
    eprintln!(
        "specialize: {} entries; {} sites patched in place, {} of {} call sites unwrapped through {} wrapper copies, {} objects rewritten",
        ordered.len(),
        in_place,
        unwrapped,
        calls.len(),
        distances.len(),
        replace.len()
    );
    for (why, n) in skipped.iter().chain(uncopyable.iter()) {
        eprintln!("specialize:   left generic ({n}): {why}");
    }
    Ok(())
}
