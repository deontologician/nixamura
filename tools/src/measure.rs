// SPDX-License-Identifier: GPL-2.0
//! Read what two measuring boots of one image printed.
//!
//!   nixamura measure --specialized console.log --generic console.log --out FILE
//!
//! Both boots ran with nixamura.measure=1, which accounts the calling
//! task's CPU time inside each specialized entry, and under an emulator
//! whose clock advances one nanosecond per instruction, so the figures are
//! instructions. The second boot also had nixamura.inject=1: every guard
//! missed and each entry ran the ordinary handler. The same entry, the same
//! workload, with and without its specialization.
//!
//! Writes the figures as JSON and prints a table, costliest first.

use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap};

/// entry index -> (name, calls, total ns), from the last report on a console.
fn read(path: &str) -> Result<BTreeMap<usize, (String, u64, u64)>, String> {
    let text = std::fs::read(path).map_err(|e| format!("{path}: {e}"))?;
    let text = String::from_utf8_lossy(&text);
    let mut out = BTreeMap::new();
    for line in text.lines() {
        let Some((_, rest)) = line.split_once("nixamura: cost ") else { continue };
        let Some((index, rest)) = rest.split_once(' ') else { continue };
        let Some((name, figures)) = rest.rsplit_once(": ") else { continue };
        let words: Vec<&str> = figures.split_whitespace().collect();
        let (Ok(index), [calls, "calls", ns, "ns"]) = (index.parse::<usize>(), &words[..]) else { continue };
        let (Ok(calls), Ok(ns)) = (calls.parse::<u64>(), ns.parse::<u64>()) else { continue };
        out.insert(index, (name.to_string(), calls, ns));
    }
    if out.is_empty() {
        return Err(format!("{path}: no cost lines (was the image booted with nixamura.measure=1 and nixamura.report=?)"));
    }
    Ok(out)
}

pub fn main(args: &[String]) -> Result<(), String> {
    let mut opt: HashMap<&str, &str> = HashMap::new();
    let mut it = args.iter();
    while let Some(a) = it.next() {
        opt.insert(a.as_str(), it.next().ok_or_else(|| format!("{a} needs a value"))?.as_str());
    }
    let need = |k: &str| opt.get(k).copied().ok_or_else(|| format!("missing {k}"));
    let special = read(need("--specialized")?)?;
    let generic = read(need("--generic")?)?;

    let mut rows = Vec::new();
    let (mut total_s, mut total_g) = (0f64, 0f64);
    for (index, (name, calls_s, ns_s)) in &special {
        let Some((_, calls_g, ns_g)) = generic.get(index) else { continue };
        if *calls_s == 0 || *calls_g == 0 {
            continue;
        }
        let (per_s, per_g) = (*ns_s as f64 / *calls_s as f64, *ns_g as f64 / *calls_g as f64);
        // Weight both by the specialized boot's call count, so a workload
        // that ran a few more calls in one boot does not skew the total.
        total_s += per_s * *calls_s as f64;
        total_g += per_g * *calls_s as f64;
        rows.push((per_g * *calls_s as f64, name.clone(), *calls_s, per_s, *calls_g, per_g));
    }
    rows.sort_by(|a, b| b.0.total_cmp(&a.0).then(a.1.cmp(&b.1)));
    let entries: Vec<Value> = rows
        .iter()
        .map(|(_, name, calls_s, per_s, calls_g, per_g)| {
            json!({
                "call": name,
                "specialized": {"calls": calls_s, "per_call": per_s.round()},
                "generic": {"calls": calls_g, "per_call": per_g.round()},
                "change": (per_s / per_g - 1.0),
            })
        })
        .collect();
    let report = json!({
        "schema": "nixamura.measurements/v1",
        "unit": "nanoseconds of task CPU time inside the entry; instructions under an emulator run with -icount shift=0",
        "entries_measured": entries.len(),
        "specialized_total": total_s.round(),
        "generic_total": total_g.round(),
        "change": if total_g > 0.0 { total_s / total_g - 1.0 } else { 0.0 },
        "entries": entries,
    });
    let out = need("--out")?;
    std::fs::write(out, serde_json::to_string_pretty(&report).unwrap() + "\n").map_err(|e| format!("{out}: {e}"))?;

    println!("{:>8} {:>12} {:>12} {:>8}  call", "calls", "generic", "specialized", "change");
    for (_, name, calls_s, per_s, _, per_g) in &rows {
        println!("{calls_s:>8} {per_g:>12.0} {per_s:>12.0} {:>+7.1}%  {name}", (per_s / per_g - 1.0) * 100.0);
    }
    if total_g > 0.0 {
        println!(
            "{:>8} {total_g:>12.0} {total_s:>12.0} {:>+7.1}%  all measured entries, weighted by calls",
            "",
            (total_s / total_g - 1.0) * 100.0
        );
    }
    Ok(())
}
