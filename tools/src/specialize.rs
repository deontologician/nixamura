// SPDX-License-Identifier: GPL-2.0
//! Level 1: one kernel entry per kind of call site, and programs that use it.
//!
//!   nixamura specialize --syscalls syscalls.json --table syscalls.tsv \
//!       --store-paths paths.txt --out DIR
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

use crate::callsites::{self, Callee, Done, Inner, Step, To};
use crate::elf::Elf;
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::os::unix::fs::PermissionsExt;

pub const BASE: usize = 1024;
pub const LIMIT: usize = 4096;
const REGS: [&str; 6] = ["di", "si", "dx", "r10", "r8", "r9"];

/// A kind of call: the number, the arguments that are constant numbers, and
/// for an open of a path fixed at build time, which argument and what path.
///
/// Level 2 adds the recipes to try first: the kinds of descriptor a
/// snapshot boot saw at this kind of call, for which the kernel has a
/// recipe (kernel/nixamura/recipes.c).
type Key = (i64, [Option<i64>; 6], Option<(usize, String)>, Vec<&'static str>);
type Level1Key = (i64, [Option<i64>; 6], Option<(usize, String)>);
type Kinds = BTreeMap<String, u64>;

/// (system call, kind of descriptor as the snapshot names it, recipe).
/// The recipe's function is nxm_r_<call>_<recipe>; keep in step with
/// kernel/nixamura/recipes.h.
const TCP4: &str = "socket_file_ops/inet_stream_ops/tcp_prot";
const RECIPES: [(&str, &str, &str); 6] = [
    ("sendto", TCP4, "tcp4"),
    ("recvfrom", TCP4, "tcp4"),
    ("read", TCP4, "tcp4"),
    ("write", TCP4, "tcp4"),
    ("readv", TCP4, "tcp4"),
    ("writev", TCP4, "tcp4"),
];

// open(2) flags (x86-64) under which a fixed path may be answered here:
// read-only, and nothing that changes what the open means.
const O_ACCMODE: i64 = 3;
const O_PLAIN: i64 = 0o2000000 /* O_CLOEXEC */ | 0o100000 /* O_LARGEFILE */ | 0o400 /* O_NOCTTY */ | 0o4000 /* O_NONBLOCK */;
const ENOENT: i32 = 2;
const ENOTDIR: i32 = 20;
/// Files up to this size have their bytes carried in the kernel, up to
/// CARRY_TOTAL for the image.
const CARRY_FILE: u64 = 256 * 1024;
const CARRY_TOTAL: u64 = 4 * 1024 * 1024;
/// Files up to this size can be carried in a program that reads them
/// through a path fixed at build time (callsites/fold.rs).
const FOLD_FILE: u64 = 64 * 1024;
/// System calls whose first argument is a descriptor: the ones for which
/// "seen on this kind of object, no recipe" is worth reporting.
const FD_FIRST: [&str; 36] = [
    "read", "write", "close", "fstat", "lseek", "ioctl", "pread64", "pwrite64", "readv", "writev", "connect",
    "accept", "accept4", "sendto", "recvfrom", "sendmsg", "recvmsg", "shutdown", "bind", "listen", "getsockname",
    "getpeername", "setsockopt", "getsockopt", "fcntl", "fsync", "fdatasync", "ftruncate", "getdents64",
    "epoll_wait", "epoll_pwait", "epoll_ctl", "sendfile", "fadvise64", "preadv", "pwritev",
];

/// With any of these the same path can name different files in different
/// processes, and a program cannot tell which it is in.
const CHANGES_PATHS: [&str; 11] = [
    "chroot", "pivot_root", "mount", "umount2", "move_mount", "fsmount", "fsopen", "fsconfig", "open_tree",
    "mount_setattr", "open_tree_attr",
];

/// What a path in the sealed store resolves to.
#[derive(Clone, PartialEq, Debug)]
enum Fixed {
    File(String),
    Absent(i32),
}

/// Resolve `given` the way the image's kernel will, using only facts the
/// seal makes permanent. None: not decidable at build time.
fn resolve_fixed(given: &str, closure: &BTreeSet<String>) -> Option<Fixed> {
    const STORE: &str = "/nix/store";
    if !given.starts_with("/nix/store/") || given.ends_with('/') || given.len() >= 256 {
        return None;
    }
    let mut todo: Vec<String> = given.split('/').rev().map(str::to_string).collect();
    let mut cur = String::new();
    let mut hops = 0;
    while let Some(part) = todo.pop() {
        match part.as_str() {
            "" | "." => continue,
            ".." => return None,
            _ => {}
        }
        let next = format!("{cur}/{part}");
        if cur.is_empty() || cur == "/nix" {
            // Above the store: only the way down to it is fixed.
            if next != "/nix" && next != STORE {
                return None;
            }
            cur = next;
            continue;
        }
        if cur == STORE && !closure.contains(&next) {
            return Some(Fixed::Absent(ENOENT));
        }
        let meta = match std::fs::symlink_metadata(&next) {
            Ok(meta) => meta,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Some(Fixed::Absent(ENOENT)),
            Err(_) => return None,
        };
        let kind = meta.file_type();
        if kind.is_symlink() {
            hops += 1;
            if hops > 16 {
                return None;
            }
            let target = std::fs::read_link(&next).ok()?.into_os_string().into_string().ok()?;
            if target.starts_with('/') {
                cur.clear();
            }
            todo.extend(target.split('/').rev().map(str::to_string));
        } else if kind.is_dir() {
            if meta.permissions().mode() & 0o001 == 0 {
                return None;
            }
            cur = next;
        } else if kind.is_file() {
            if todo.iter().any(|p| !p.is_empty() && p != ".") {
                return Some(Fixed::Absent(ENOTDIR));
            }
            return (meta.permissions().mode() & 0o004 != 0).then_some(Fixed::File(next));
        } else {
            return None;
        }
    }
    None // a directory
}

#[derive(Default)]
struct Plan {
    imm: BTreeMap<u64, u32>,
    /// identity -> the copy to make
    clone: BTreeMap<String, CloneSpec>,
    redirect: Vec<Redirect>,
    /// direct calls to a function of the same object: (at, len, kind, identity)
    retarget: Vec<(u64, u8, u8, String)>,
    /// open/read/close of a fixed file done in the program: with the bytes
    fold: Vec<(callsites::fold::Candidate, Vec<u8>)>,
}

#[derive(Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
enum Wrapper {
    Symbol(String),
    Local(u64),
}

/// A copy of a function, specialized for the calls that reach it one way:
/// its own system calls load specialized numbers, and the calls it makes go
/// to copies specialized the same way.
struct CloneSpec {
    wrapper: Wrapper,
    imms: BTreeMap<u64, u32>,
    inner: Vec<InnerCall>,
}

struct InnerCall {
    at: u64,
    len: u8,
    kind: u8,
    /// The imported name the call goes through, when the copy is in another object.
    symbol: Option<String>,
    provider: String,
    ident: String,
}

/// A call instruction on the way to a system call.
struct LinkInfo {
    object: String,
    at: u64,
    len: u8,
    kind: u8,
    callee: String,
    target: u64,
    /// The function it calls: the object that holds it, and which one.
    func: Option<(String, Wrapper)>,
}

/// What is known of one system call: number, constant arguments, constant
/// paths. None: nothing a copy could use.
type Raw = Option<(i64, [Option<i64>; 6], [Option<String>; 6])>;

/// One way of reaching a site: the calls, outermost first, and what the
/// outermost supplies.
struct Rec {
    links: Vec<u32>,
    site: String,
    raw: Raw,
}

/// What two ways of reaching a site have in common.
fn meet(a: &mut Option<Raw>, b: &Raw) {
    let Some(have) = a else {
        *a = Some(b.clone());
        return;
    };
    let (Some(x), Some(y)) = (have.as_mut(), b) else {
        *have = None;
        return;
    };
    if x.0 != y.0 {
        *have = None;
        return;
    }
    for k in 0..6 {
        if x.1[k] != y.1[k] {
            x.1[k] = None;
        }
        if x.2[k] != y.2[k] {
            x.2[k] = None;
        }
    }
}

/// Plans the copies. A context is a run of calls, each made by the function
/// the one before it calls; the function the last one calls is specialized
/// for what every way of arriving through that run has in common. Longer
/// runs know more constants; a copy is made only where that changes
/// something.
struct Deep<'a, 'k> {
    recs: &'a [Rec],
    links: &'a [LinkInfo],
    by_link: &'a HashMap<u32, Vec<(u32, u16)>>,
    /// The calls each function makes on the way to a system call, however
    /// it was reached.
    calls_in: &'a HashMap<(String, Wrapper), BTreeSet<u32>>,
    local: &'a Value,
    inplace: &'a BTreeMap<String, BTreeMap<u64, u32>>,
    keys: &'a mut Keys<'k>,
    clones: BTreeMap<String, BTreeMap<String, CloneSpec>>,
    top: HashMap<u32, Option<String>>,
    deepest: usize,
}

impl Deep<'_, '_> {
    /// What the call instruction itself, in the original code, should call.
    fn top(&mut self, link: u32) -> Option<String> {
        if let Some(t) = self.top.get(&link) {
            return t.clone();
        }
        let by_link = self.by_link;
        // A function that calls itself: while its own answer is being worked
        // out, the answer is "the original".
        self.top.insert(link, None);
        let t = self.build(&by_link[&link], 1);
        self.top.insert(link, t.clone());
        t
    }

    /// `matches`: the ways (and the position in each) that pass through the
    /// context; the link at that position is the context's last call.
    fn build(&mut self, matches: &[(u32, u16)], depth: usize) -> Option<String> {
        let (recs, links) = (self.recs, self.links);
        let (r0, p0) = matches[0];
        let (object, wrapper) = links[recs[r0 as usize].links[p0 as usize] as usize].func.clone()?;
        let mut at_sites: BTreeMap<&str, Option<Raw>> = BTreeMap::new();
        let mut kids: BTreeMap<u32, Vec<(u32, u16)>> = BTreeMap::new();
        for (r, p) in matches {
            let rec = &recs[*r as usize];
            match rec.links.get(*p as usize + 1) {
                None => meet(at_sites.entry(rec.site.as_str()).or_default(), &rec.raw),
                Some(next) => kids.entry(*next).or_default().push((*r, *p + 1)),
            }
        }
        let mut differs = false;
        let mut imms: BTreeMap<u64, u32> = BTreeMap::new();
        let mut clash: BTreeSet<u64> = BTreeSet::new();
        for (site, raw) in at_sites {
            let Some(Some((nr, args, paths))) = raw else { continue };
            let Some(view) = self.local.get(&object).and_then(|o| o.get(site)) else { continue };
            let imm = parse_hex(&view["nr_imm"]);
            let Some(key) = self.keys.key_of(nr, args, &paths, None) else { continue };
            let Some(n) = self.keys.number(key) else { continue };
            if *imms.entry(imm).or_insert(n) != n {
                clash.insert(imm);
            }
        }
        // One instruction loading the number for two sites that disagree.
        imms.retain(|imm, _| !clash.contains(imm));
        let here = self.inplace.get(&object);
        differs |= imms.iter().any(|(imm, n)| here.and_then(|h| h.get(imm)) != Some(n));
        let mut inner: Vec<InnerCall> = Vec::new();
        let mut seen: BTreeSet<u32> = BTreeSet::new();
        let unseen: Vec<u32> = self
            .calls_in
            .get(&(object.clone(), wrapper.clone()))
            .into_iter()
            .flatten()
            .filter(|x| !kids.contains_key(x))
            .copied()
            .collect();
        for (x, sub) in kids {
            let under = self.build(&sub, depth + 1);
            let alone = self.top(x);
            differs |= under != alone;
            let Some(ident) = under.or(alone) else { continue };
            let info = &links[x as usize];
            let (provider, callee) = info.func.clone().unwrap();
            seen.insert(x);
            inner.push(InnerCall {
                at: info.at,
                len: info.len,
                kind: info.kind,
                symbol: match callee {
                    Wrapper::Symbol(name) => Some(name),
                    Wrapper::Local(_) => None,
                },
                provider,
                ident,
            });
        }
        if !differs || (imms.is_empty() && inner.is_empty()) {
            return None;
        }
        // A call the function makes that no way through this context was
        // seen to take still goes, in the copy, where the original's goes.
        for x in unseen {
            let Some(ident) = self.top(x) else { continue };
            if !seen.insert(x) {
                continue;
            }
            let info = &links[x as usize];
            let (provider, callee) = info.func.clone().unwrap();
            inner.push(InnerCall {
                at: info.at,
                len: info.len,
                kind: info.kind,
                symbol: match callee {
                    Wrapper::Symbol(name) => Some(name),
                    Wrapper::Local(_) => None,
                },
                provider,
                ident,
            });
        }
        inner.sort_by_key(|c| c.at);
        self.deepest = self.deepest.max(depth);
        let mut text = match &wrapper {
            Wrapper::Symbol(name) => name.clone(),
            Wrapper::Local(addr) => format!("@{addr:#x}"),
        };
        for (imm, n) in &imms {
            text.push_str(&format!(" {imm:#x}={n}"));
        }
        for c in &inner {
            text.push_str(&format!(" {:#x}>{}", c.at, c.ident));
        }
        // Idents nest; keep them short.
        let ident = if text.len() > 96 {
            use std::hash::{Hash, Hasher};
            let mut h = std::collections::hash_map::DefaultHasher::new();
            text.hash(&mut h);
            format!("{}#{:016x}", text.split(' ').next().unwrap_or(""), h.finish())
        } else {
            text
        };
        self.clones.entry(object).or_default().entry(ident.clone()).or_insert(CloneSpec { wrapper, imms, inner });
        Some(ident)
    }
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

fn paths_of(v: &Value) -> [Option<String>; 6] {
    let mut out: [Option<String>; 6] = Default::default();
    for (i, a) in v.as_array().into_iter().flatten().take(6).enumerate() {
        out[i] = a.as_str().map(str::to_string);
    }
    out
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
    closure: &'a BTreeSet<String>,
    numbers: HashMap<Key, usize>,
    order: Vec<Key>,
    /// given path -> what it resolves to (None: not fixed)
    fixed: HashMap<String, Option<Fixed>>,
    unfixed_paths: BTreeSet<String>,
    /// Level 2: what the snapshot saw through each level-1 entry, and at
    /// each ordinary call site (object, site).
    entry_kinds: HashMap<Level1Key, Kinds>,
    site_kinds: HashMap<(String, String), Kinds>,
    /// (call, kind) seen with a descriptor but without a recipe -> calls
    no_recipe: BTreeMap<(String, String), u64>,
}

impl Keys<'_> {
    /// The specialization a call belongs to: its number and the arguments
    /// that are constant. None when nothing is constant.
    fn key_of(
        &mut self,
        nr: i64,
        args: [Option<i64>; 6],
        paths: &[Option<String>; 6],
        site: Option<(&str, &str)>,
    ) -> Option<Key> {
        let (arity, name, entry) = self.table.get(&nr)?;
        if entry == "-" || entry.is_empty() {
            return None;
        }
        let mut consts = [None; 6];
        consts[..*arity].copy_from_slice(&args[..*arity]);
        // An open of a constant path with constant read-only flags.
        let open = match name.as_str() {
            "open" => Some((0, 1)),
            "openat" => Some((1, 2)),
            _ => None,
        };
        let mut path = None;
        if let Some((path_arg, flags_arg)) = open {
            if let (Some(given), Some(flags)) = (&paths[path_arg], consts[flags_arg]) {
                if flags & O_ACCMODE == 0 && flags & !O_PLAIN == 0 {
                    let closure = self.closure;
                    let fixed = self.fixed.entry(given.clone()).or_insert_with(|| resolve_fixed(given, closure));
                    if fixed.is_some() {
                        path = Some((path_arg, given.clone()));
                    } else {
                        self.unfixed_paths.insert(given.clone());
                    }
                } else {
                    self.unfixed_paths.insert(given.clone());
                }
            }
        }
        let mut recipes: Vec<&'static str> = Vec::new();
        if path.is_none() {
            let level1 = (nr, consts, None);
            let seen = [
                self.entry_kinds.get(&level1),
                site.and_then(|(object, site)| self.site_kinds.get(&(object.to_string(), site.to_string()))),
            ];
            let mut ranked: Vec<(u64, &'static str)> = Vec::new();
            for (kind, count) in seen.into_iter().flatten().flatten() {
                match RECIPES.iter().find(|(call, k, _)| call == name && k == kind) {
                    Some((_, _, recipe)) if !ranked.iter().any(|(_, r)| r == recipe) => ranked.push((*count, recipe)),
                    Some(_) => {}
                    None if kind != "-" && FD_FIRST.contains(&name.as_str()) => {
                        self.no_recipe.insert((name.clone(), kind.clone()), *count);
                    }
                    None => {}
                }
            }
            ranked.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(b.1)));
            recipes = ranked.into_iter().map(|(_, r)| r).collect();
        }
        (path.is_some() || !recipes.is_empty() || consts.iter().any(|c| c.is_some())).then_some((nr, consts, path, recipes))
    }

    fn number(&mut self, key: Key) -> Option<u32> {
        if let Some(k) = self.numbers.get(&key) {
            return Some((BASE + k) as u32);
        }
        if self.order.len() >= LIMIT {
            return None;
        }
        self.numbers.insert(key.clone(), self.order.len());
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

    let closure: BTreeSet<String> =
        read(need("--store-paths")?)?.lines().map(str::trim).filter(|l| !l.is_empty()).map(str::to_string).collect();
    let mut keys = Keys {
        table: &table,
        closure: &closure,
        numbers: HashMap::new(),
        order: Vec::new(),
        fixed: HashMap::new(),
        unfixed_paths: BTreeSet::new(),
        entry_kinds: HashMap::new(),
        site_kinds: HashMap::new(),
        no_recipe: BTreeMap::new(),
    };
    // Level 2: join the snapshot with the level-1 plan it was taken from.
    let level2 = opt.contains_key("--snapshot");
    if level2 {
        let snap: Value = serde_json::from_str(&read(need("--snapshot")?)?).map_err(|e| format!("snapshot: {e}"))?;
        let l1: Value = serde_json::from_str(&read(need("--level1")?)?).map_err(|e| format!("level1: {e}"))?;
        let kinds_of = |v: &Value| -> Kinds {
            v.as_object().into_iter().flatten().map(|(k, n)| (k.clone(), n.as_u64().unwrap_or(0))).collect()
        };
        for e in snap["entries"].as_array().into_iter().flatten() {
            let Some(l1e) = e["entry"].as_u64().and_then(|k| l1["entries"].get(k as usize)) else {
                return Err("the snapshot names an entry the level-1 plan does not have".into());
            };
            let nr = l1e["nr"].as_i64().ok_or("level-1 plan: entry without a number")?;
            let path = l1e["path"].as_array().map(|p| (p[0].as_u64().unwrap_or(0) as usize, p[1].as_str().unwrap_or("").to_string()));
            keys.entry_kinds.insert((nr, args_of(&l1e["args"]), path), kinds_of(&e["kinds"]));
        }
        // An ordinary site is known by file and offset; the plan knows it by address.
        let mut objects: HashMap<String, Option<Elf>> = HashMap::new();
        for s in snap["sites"].as_array().into_iter().flatten() {
            let (Some(object), Some(offset)) = (s["object"].as_str(), s["offset"].as_u64()) else { continue };
            let elf = objects
                .entry(object.to_string())
                .or_insert_with(|| std::fs::read(object).ok().and_then(|d| Elf::parse(d)));
            let Some(elf) = elf else { continue };
            let Some(vaddr) = elf
                .phdrs
                .iter()
                .find(|p| p.kind == crate::elf::PT_LOAD && offset >= p.offset && offset < p.offset + p.filesz)
                .map(|p| p.vaddr + (offset - p.offset))
            else {
                continue;
            };
            keys.site_kinds.entry((object.to_string(), format!("{vaddr:#x}"))).or_default().extend(kinds_of(&s["kinds"]));
        }
    }
    let mut plans: BTreeMap<String, Plan> = BTreeMap::new();
    let mut skipped: BTreeMap<String, usize> = BTreeMap::new();
    let mut in_place = 0usize;

    let empty = Vec::new();
    let sites = sc["sites"].as_array().unwrap_or(&empty);
    let local = &sc["local"];
    let view_of = |object: &str, site: &str| -> Option<(i64, [Option<i64>; 6], [Option<String>; 6], u64)> {
        let v = local.get(object)?.get(site)?;
        Some((v["nr"].as_i64()?, args_of(&v["args"]), paths_of(&v["paths"]), parse_hex(&v["nr_imm"])))
    };

    // Folded: an open, read and close of a fixed file that never reach the
    // kernel. Decided first; the call instructions they take are then left
    // alone by everything below.
    let nonempty = |v: &Value| v.as_array().is_some_and(|a| !a.is_empty());
    let names: BTreeSet<&str> = sc["names"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
    let fold_blocked: Option<String> = if sc["open"].as_bool() != Some(false) {
        Some("the closure's system calls could not be bounded".into())
    } else if let Some(call) = CHANGES_PATHS.iter().find(|c| names.contains(*c)) {
        Some(format!("a program in the closure can call {call}, so a path need not name the same file everywhere"))
    } else if nonempty(&sc["loader_overrides"]) {
        Some("a reached file names a dynamic loader override".into())
    } else {
        None
    };
    let mut folded: BTreeSet<(String, u64)> = BTreeSet::new();
    let mut fold_report: Vec<Value> = Vec::new();
    let mut fold_dropped: BTreeMap<String, usize> = BTreeMap::new();
    if fold_blocked.is_none() {
        let mut files: Vec<String> = Vec::new();
        let mut dirs: Vec<std::path::PathBuf> = closure.iter().map(std::path::PathBuf::from).collect();
        while let Some(dir) = dirs.pop() {
            let Ok(meta) = std::fs::symlink_metadata(&dir) else { continue };
            if meta.is_dir() {
                dirs.extend(std::fs::read_dir(&dir).into_iter().flatten().flatten().map(|e| e.path()));
            } else if meta.is_file() {
                files.extend(dir.into_os_string().into_string());
            }
        }
        files.sort();
        let jobs = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(1);
        let found: Vec<(String, Vec<callsites::fold::Candidate>)> = std::thread::scope(|scope| {
            let handles: Vec<_> = (0..jobs)
                .map(|j| {
                    let files = &files;
                    scope.spawn(move || {
                        let mut out = Vec::new();
                        for path in files.iter().skip(j).step_by(jobs) {
                            let Ok(data) = std::fs::read(path) else { continue };
                            // Only a program that imports all three calls can qualify.
                            let has = |needle: &[u8]| data.windows(needle.len()).any(|w| w == needle);
                            if !data.starts_with(b"\x7fELF") || !has(b"\0read\0") || !has(b"\0close\0") {
                                continue;
                            }
                            let Some(elf) = Elf::parse(data) else { continue };
                            let found = callsites::fold::candidates(path, &elf);
                            if !found.is_empty() {
                                out.push((path.clone(), found));
                            }
                        }
                        out
                    })
                })
                .collect();
            let mut all: Vec<_> = handles.into_iter().flat_map(|h| h.join().unwrap()).collect();
            all.sort_by(|a, b| a.0.cmp(&b.0));
            all
        });
        for (object, candidates) in found {
            let mut kept: Vec<(callsites::fold::Candidate, Vec<u8>)> = Vec::new();
            for c in candidates {
                let mut drop = |why: &str| *fold_dropped.entry(why.to_string()).or_default() += 1;
                if c.flags & O_ACCMODE != 0 || c.flags & !O_PLAIN != 0 {
                    drop("the open is not a plain read-only open");
                    continue;
                }
                let real = match resolve_fixed(&c.path, &closure) {
                    Some(Fixed::File(real)) => real,
                    Some(Fixed::Absent(_)) => {
                        drop("the path names no file (the kernel answers these)");
                        continue;
                    }
                    None => {
                        drop("the path could not be resolved at build time");
                        continue;
                    }
                };
                match std::fs::read(&real) {
                    Ok(bytes) if bytes.len() as u64 <= FOLD_FILE => kept.push((c, bytes)),
                    _ => drop("the file is too large to carry in the program"),
                }
            }
            // Two opens that feed one read call would need two answers from it.
            let mut uses: HashMap<u64, usize> = HashMap::new();
            for (c, _) in &kept {
                *uses.entry(c.read.vaddr).or_default() += 1;
            }
            for (c, bytes) in kept {
                if uses[&c.read.vaddr] > 1 {
                    *fold_dropped.entry("two opens share one read call".into()).or_default() += 1;
                    continue;
                }
                for site in [&c.open, &c.read].into_iter().chain(c.closes.iter()) {
                    folded.insert((object.clone(), site.vaddr));
                }
                fold_report.push(json!({
                    "object": object,
                    "function": format!("{:#x}", c.function),
                    "path": c.path,
                    "bytes": bytes.len(),
                    "closes": c.closes.len(),
                }));
                plans.entry(object.clone()).or_default().fold.push((c, bytes));
            }
        }
    }

    // In place: the site's own function supplies the constants.
    let mut by_imm: BTreeMap<(String, u64), BTreeSet<Option<Key>>> = BTreeMap::new();
    for s in sites {
        let (object, site) = (s["object"].as_str().unwrap_or(""), s["site"].as_str().unwrap_or(""));
        if let Some((nr, view_args, view_paths, imm)) = view_of(object, site) {
            by_imm.entry((object.to_string(), imm)).or_default().insert(keys.key_of(nr, view_args, &view_paths, Some((object, site))));
        }
    }
    for ((object, imm), ks) in by_imm {
        if let (1, Some(Some(key))) = (ks.len(), ks.iter().next()) {
            if let Some(n) = keys.number(key.clone()) {
                plans.entry(object).or_default().imm.insert(imm, n);
                in_place += 1;
            }
        }
    }

    // Unwrapped: callers supply the constants, through any number of calls.
    let blocked = if nonempty(&sc["loader_overrides"]) {
        Some("a reached file names a dynamic loader override")
    } else if nonempty(&sc["pthread_cancel_users"]) {
        Some("a program uses pthread_cancel, which unwinds through wrappers")
    } else {
        None
    };
    let mut link_ids: HashMap<(String, u64), u32> = HashMap::new();
    let mut links: Vec<LinkInfo> = Vec::new();
    let mut recs: Vec<Rec> = Vec::new();
    for s in sites {
        let (object, site) = (s["object"].as_str().unwrap_or(""), s["site"].as_str().unwrap_or(""));
        let view = view_of(object, site);
        for c in s["calls"].as_array().into_iter().flatten() {
            let nr = c["nr"].as_i64().unwrap_or(-1);
            // Without a number the copy could be patched with, the site stays generic.
            let usable = view.as_ref().is_some_and(|(view_nr, _, _, _)| *view_nr == nr);
            let raw: Raw = usable.then(|| (nr, args_of(&c["args"]), paths_of(&c["paths"])));
            for v in c["via"].as_array().into_iter().flatten() {
                // From the innermost call outwards, as far as each call's
                // target can be named and lies where the next one starts.
                let chain: Vec<&Value> = std::iter::once(v).chain(v["chain"].as_array().into_iter().flatten()).collect();
                let mut inside = object;
                let mut usable_links: Vec<u32> = Vec::new();
                for l in chain.iter().rev() {
                    let info = LinkInfo {
                        object: l["object"].as_str().unwrap_or("").to_string(),
                        at: parse_hex(&l["at"]),
                        len: l["len"].as_u64().unwrap_or(0) as u8,
                        kind: l["kind"].as_u64().unwrap_or(0) as u8,
                        callee: l["callee"].as_str().unwrap_or("-").to_string(),
                        target: parse_hex(&l["target"]),
                        func: None,
                    };
                    let func = if info.at == 0 || !(callsites::K_CALL..=callsites::K_JMP_MEM).contains(&info.kind) {
                        None
                    } else if info.callee != "-" {
                        sc["wrappers"][&info.callee].as_str().map(|p| (p.to_string(), Wrapper::Symbol(info.callee.clone())))
                    } else if info.target != 0 {
                        Some((info.object.clone(), Wrapper::Local(info.target)))
                    } else {
                        None
                    };
                    let Some(func) = func.filter(|(o, _)| o == inside) else { break };
                    if folded.contains(&(info.object.clone(), info.at)) {
                        break;
                    }
                    let id = *link_ids.entry((info.object.clone(), info.at)).or_insert_with(|| {
                        links.push(LinkInfo { func: Some(func), ..info });
                        links.len() as u32 - 1
                    });
                    usable_links.push(id);
                    inside = &links[id as usize].object;
                }
                if !usable_links.is_empty() {
                    usable_links.reverse();
                    recs.push(Rec { links: usable_links, site: site.to_string(), raw: raw.clone() });
                }
            }
        }
    }
    let mut by_link: HashMap<u32, Vec<(u32, u16)>> = HashMap::new();
    for (r, rec) in recs.iter().enumerate() {
        for (p, l) in rec.links.iter().enumerate() {
            by_link.entry(*l).or_default().push((r as u32, p as u16));
        }
    }
    let mut calls_in: HashMap<(String, Wrapper), BTreeSet<u32>> = HashMap::new();
    for rec in &recs {
        for pair in rec.links.windows(2) {
            if let Some(func) = &links[pair[0] as usize].func {
                calls_in.entry(func.clone()).or_default().insert(pair[1]);
            }
        }
    }
    let inplace: BTreeMap<String, BTreeMap<u64, u32>> = plans.iter().map(|(o, p)| (o.clone(), p.imm.clone())).collect();
    let mut deep = Deep {
        recs: &recs,
        links: &links,
        by_link: &by_link,
        calls_in: &calls_in,
        local,
        inplace: &inplace,
        keys: &mut keys,
        clones: BTreeMap::new(),
        top: HashMap::new(),
        deepest: 0,
    };
    let mut call_sites = 0usize;
    let mut tops: Vec<(u32, String)> = Vec::new();
    if blocked.is_none() {
        let mut all: Vec<u32> = by_link.keys().copied().collect();
        all.sort();
        for l in all {
            if let Some(ident) = deep.top(l) {
                tops.push((l, ident));
            }
        }
    } else if let Some(why) = blocked {
        *skipped.entry(why.to_string()).or_default() += by_link.len();
    }
    let deepest = deep.deepest;
    for (object, clones) in std::mem::take(&mut deep.clones) {
        plans.entry(object).or_default().clone = clones;
    }
    drop(deep);
    for (l, ident) in tops {
        let info = &links[l as usize];
        let (provider, wrapper) = info.func.clone().unwrap();
        call_sites += 1;
        let plan = plans.entry(info.object.clone()).or_default();
        match wrapper {
            Wrapper::Local(_) => plan.retarget.push((info.at, info.len, info.kind, ident)),
            Wrapper::Symbol(callee) => {
                plan.redirect.push(Redirect { at: info.at, len: info.len, kind: info.kind, callee, ident, provider })
            }
        }
    }

    // Rewrite. A copy that cannot be made takes what depends on it with it;
    // once the set of copies is settled, one pass learns where each lands
    // and the last writes the result.
    let load = |path: &str| -> Result<Elf, String> {
        Elf::parse(std::fs::read(path).map_err(|e| format!("{path}: {e}"))?).ok_or_else(|| format!("{path}: not ELF"))
    };
    type Placed = HashMap<(String, String), i64>;
    type Failed = BTreeSet<(String, String)>;
    let steps_for = |object: &str, plan: &Plan, distances: &Placed, failed: &Failed, last: bool| -> (Vec<Step>, Vec<String>, usize) {
        let mut steps: Vec<Step> = plan.imm.iter().map(|(a, n)| Step::Imm { vaddr: *a, value: *n }).collect();
        // Copies that others in this object call come first.
        let mut order: Vec<&String> = Vec::new();
        fn visit<'a>(object: &str, plan: &'a Plan, ident: &'a String, failed: &Failed, order: &mut Vec<&'a String>) {
            if order.contains(&ident) || failed.contains(&(object.to_string(), ident.clone())) {
                return;
            }
            let Some(spec) = plan.clone.get(ident) else { return };
            for c in spec.inner.iter().filter(|c| c.symbol.is_none()) {
                visit(object, plan, &c.ident, failed, order);
            }
            order.push(ident);
        }
        for ident in plan.clone.keys() {
            visit(object, plan, ident, failed, &mut order);
        }
        let id_of = |ident: &String| order.iter().position(|k| *k == ident);
        for (id, ident) in order.iter().enumerate() {
            let spec = &plan.clone[*ident];
            steps.push(Step::Clone {
                id,
                what: match &spec.wrapper {
                    Wrapper::Symbol(name) => Callee::Symbol(name.clone()),
                    Wrapper::Local(addr) => Callee::Local(*addr),
                },
                imms: spec.imms.iter().map(|(a, n)| (*a, *n)).collect(),
                inner: spec
                    .inner
                    .iter()
                    .map(|c| Inner {
                        vaddr: c.at,
                        len: c.len,
                        kind: c.kind,
                        to: match &c.symbol {
                            None => To::Copy(id_of(&c.ident).unwrap_or(usize::MAX)),
                            Some(symbol) => To::Remote {
                                symbol: symbol.clone(),
                                distance: distances.get(&(c.provider.clone(), c.ident.clone())).copied().unwrap_or(0),
                            },
                        },
                    })
                    .collect(),
            });
        }
        let mut uncopied = 0;
        if last {
            for (at, len, kind, ident) in &plan.retarget {
                match id_of(ident) {
                    Some(id) => steps.push(Step::Retarget { id, vaddr: *at, len: *len, kind: *kind }),
                    None => uncopied += 1,
                }
            }
            for (id, r) in plan.redirect.iter().enumerate() {
                match distances.get(&(r.provider.clone(), r.ident.clone())) {
                    Some(d) if !failed.contains(&(r.provider.clone(), r.ident.clone())) => steps.push(Step::Redirect {
                        id,
                        vaddr: r.at,
                        len: r.len,
                        kind: r.kind,
                        symbol: r.callee.clone(),
                        distance: *d,
                    }),
                    _ => uncopied += 1,
                }
            }
            // Last, as the rewriter expects.
            for (c, bytes) in &plan.fold {
                steps.push(Step::Fold {
                    open: c.open.clone(),
                    read: c.read.clone(),
                    closes: c.closes.clone(),
                    bytes: bytes.clone(),
                });
            }
        }
        (steps, order.into_iter().cloned().collect(), uncopied)
    };
    let mut distances: Placed = HashMap::new();
    let mut failed: Failed = BTreeSet::new();
    let mut uncopyable: BTreeMap<String, usize> = BTreeMap::new();
    let mut elfs: BTreeMap<&String, Elf> = BTreeMap::new();
    for object in plans.keys() {
        elfs.insert(object, load(object)?);
    }
    for round in 0.. {
        if round > 64 {
            return Err("the set of copied functions did not settle".into());
        }
        // What depends on a copy that failed fails with it.
        loop {
            let mut more: Failed = BTreeSet::new();
            for (object, plan) in &plans {
                for (ident, spec) in &plan.clone {
                    let here = (object.clone(), ident.clone());
                    if !failed.contains(&here) && spec.inner.iter().any(|c| failed.contains(&(c.provider.clone(), c.ident.clone()))) {
                        more.insert(here);
                    }
                }
            }
            if more.is_empty() {
                break;
            }
            *uncopyable.entry("a function it calls could not be copied".into()).or_default() += more.len();
            failed.extend(more);
        }
        let mut changed = false;
        for (object, plan) in plans.iter().filter(|(_, p)| !p.clone.is_empty()) {
            let (steps, order, _) = steps_for(object, plan, &distances, &failed, false);
            let (_, done) = callsites::rewrite(object, &elfs[object], &steps);
            for (step, d) in steps.iter().zip(&done) {
                let Step::Clone { id, .. } = step else { continue };
                let here = (object.clone(), order[*id].clone());
                match d {
                    Done::Cloned(_, delta) => changed |= distances.insert(here, *delta) != Some(*delta),
                    Done::Skipped(why) => {
                        if std::env::var_os("NIXAMURA_VERBOSE").is_some() {
                            eprintln!("specialize: no copy in {object}: {why}");
                        }
                        let why = why.split_once(": ").map(|(_, w)| w).unwrap_or(why);
                        *uncopyable.entry(why.to_string()).or_default() += 1;
                        failed.insert(here);
                        changed = true;
                    }
                    _ => {}
                }
            }
        }
        if !changed {
            break;
        }
    }
    let mut unwrapped = 0usize;
    let mut folds_done = 0usize;
    let mut copies_made = 0usize;
    let mut replace: Vec<(String, String)> = Vec::new();
    for (i, (object, plan)) in plans.iter().enumerate() {
        let (steps, order, uncopied) = steps_for(object, plan, &distances, &failed, true);
        if uncopied > 0 {
            *skipped.entry("the function called could not be copied".into()).or_default() += uncopied;
        }
        let (bytes, done) = callsites::rewrite(object, &elfs[object], &steps);
        for d in &done {
            match d {
                Done::Redirected(_) => unwrapped += 1,
                Done::Cloned(id, delta) => {
                    copies_made += 1;
                    if distances.get(&(object.clone(), order[*id].clone())) != Some(delta) {
                        return Err(format!("{object}: a copied function moved between passes"));
                    }
                }
                Done::Skipped(why) => *skipped.entry(why.clone()).or_default() += 1,
                Done::Patched => {}
                Done::Folded => folds_done += 1,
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
    let ordered = keys.order.clone();
    let rewritten: BTreeSet<&str> = replace.iter().map(|(from, _)| from.as_str()).collect();
    let mut c: Vec<String> = [
        "// SPDX-License-Identifier: GPL-2.0",
        "/* GENERATED by `nixamura specialize` from the closure's call sites. Do not edit. */",
        "#include <linux/kernel.h>",
        "#include <linux/nixamura.h>",
        "#include <linux/ptrace.h>",
        "#include \"fixed.h\"",
        "#include \"internal.h\"",
        "#include \"recipes.h\"",
        "",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect();
    let entries: BTreeSet<&str> = ordered.iter().map(|(nr, _, _, _)| table[nr].2.as_str()).collect();
    for entry in &entries {
        c.push(format!("long __x64_{entry}(const struct pt_regs *regs);"));
    }
    c.push(String::new());

    // Paths fixed at build time: one record each, with the file's bytes
    // when it is small and is not one of the rewritten programs.
    let mut fixed_ids: BTreeMap<&str, usize> = BTreeMap::new();
    let mut fixed_report = Vec::new();
    let mut carried = 0u64;
    for (_, _, path, _) in &ordered {
        let Some((_, given)) = path else { continue };
        if fixed_ids.contains_key(given.as_str()) {
            continue;
        }
        let id = fixed_ids.len();
        fixed_ids.insert(given, id);
        let quoted = serde_json::to_string(given).unwrap();
        let (err, data) = match keys.fixed[given].as_ref().unwrap() {
            Fixed::Absent(errno) => (*errno, None),
            Fixed::File(real) => {
                let size = std::fs::metadata(real).map(|m| m.len()).unwrap_or(u64::MAX);
                let carry = size <= CARRY_FILE && carried + size <= CARRY_TOTAL && !rewritten.contains(real.as_str());
                (0, if carry { std::fs::read(real).ok() } else { None })
            }
        };
        let mut data_name = "NULL".to_string();
        let mut size = 0;
        if let Some(bytes) = &data {
            carried += bytes.len() as u64;
            size = bytes.len();
            data_name = format!("nxm_fixed_data_{id}");
            c.push(format!("static const unsigned char {data_name}[] = {{"));
            for row in bytes.chunks(32) {
                c.push(format!("\t{},", row.iter().map(|b| b.to_string()).collect::<Vec<_>>().join(",")));
            }
            c.push("\t0\n};".into());
        }
        c.push(format!(
            "static struct nxm_fixed nxm_fixed_{id} = {{ .given = {quoted}, .given_len = {}, .err = {}, .data = {data_name}, .size = {size} }};",
            given.len(),
            -err
        ));
        fixed_report.push(json!({
            "path": given,
            "resolves_to": match keys.fixed[given].as_ref().unwrap() {
                Fixed::File(real) => json!(real),
                Fixed::Absent(_) => Value::Null,
            },
            "error": if err != 0 { json!(if err == ENOENT { "ENOENT" } else { "ENOTDIR" }) } else { Value::Null },
            "bytes_in_kernel": data.as_ref().map(|d| d.len()),
        }));
    }
    let generic: String = ordered.iter().map(|(nr, _, _, _)| format!("{nr}, ")).collect();
    c.push(String::new());
    c.push(format!("const unsigned int nxm_sc_count = {};", ordered.len()));
    c.push(format!("const unsigned short nxm_sc_generic[] = {{{generic}0}};"));
    c.push(format!("unsigned long nxm_sc_hits[{}];", ordered.len() + 1));
    c.push(format!("unsigned long nxm_sc_misses[{}];", ordered.len() + 1));
    c.push(format!("unsigned long nxm_kind_hits[{}];", ordered.len() + 1));
    c.push(format!("unsigned long nxm_kind_misses[{}];", ordered.len() + 1));
    c.push(format!("unsigned long nxm_sc_cost[{}];", ordered.len() + 1));
    c.push(format!("unsigned long nxm_sc_timed[{}];", ordered.len() + 1));
    c.push("const char *const nxm_sc_names[] = {".into());
    let mut report_entries = Vec::new();
    let mut with_recipes = 0usize;
    for (k, (nr, consts, path, recipes)) in ordered.iter().enumerate() {
        let (arity, name, _) = &table[nr];
        let shown: Vec<String> = (0..*arity)
            .map(|i| match (path, consts[i]) {
                (Some((arg, given)), _) if *arg == i => given.clone(),
                (_, Some(v)) => format!("{:#x}", v as u64),
                _ => "_".into(),
            })
            .collect();
        let what = format!("{name}({})", shown.join(", "));
        c.push(format!("\t{},", serde_json::to_string(&what).unwrap()));
        with_recipes += usize::from(!recipes.is_empty());
        report_entries.push(json!({
            "number": BASE + k,
            "call": what,
            "nr": nr,
            "args": consts,
            "path": path.as_ref().map(|(arg, given)| json!([arg, given])),
            "recipes": recipes,
        }));
    }
    c.extend(["\t\"\"".to_string(), "};".into(), String::new()]);
    for (k, (nr, consts, path, recipes)) in ordered.iter().enumerate() {
        let (_, name, entry) = &table[nr];
        let fixed: Vec<(usize, u64)> = consts.iter().enumerate().filter_map(|(i, v)| v.map(|v| (i, v as u64))).collect();
        let mut checks: Vec<String> = vec!["nxm_injecting()".into()];
        checks.extend(fixed.iter().map(|(i, v)| format!("regs->{} != {v:#x}UL", REGS[*i])));
        c.push(format!("static long nxm_sc_{k}(const struct pt_regs *regs)"));
        c.push("{".into());
        if let Some((arg, given)) = path {
            // The flags are the constant argument after the path.
            let flags = consts[arg + 1].unwrap_or(0);
            checks.push(format!(
                "!nxm_open_fixed(&nxm_fixed_{}, (const char __user *)regs->{}, {flags:#x}, &ret)",
                fixed_ids[given.as_str()],
                REGS[*arg]
            ));
            c.push("\tlong ret;".into());
            c.push(String::new());
            c.push(format!("\tif (unlikely({})) {{", checks.join(" || ")));
            c.push(format!("\t\tnxm_sc_misses[{k}]++;"));
            c.push(format!("\t\treturn __x64_{entry}(regs);"));
            c.push("\t}".into());
            c.push(format!("\tnxm_sc_hits[{k}]++;"));
            c.push("\treturn ret;".into());
        } else {
            c.push("\tstruct pt_regs r;".into());
            c.push(String::new());
            c.push(format!("\tif (unlikely({})) {{", checks.join(" || ")));
            c.push(format!("\t\tnxm_sc_misses[{k}]++;"));
            c.push(format!("\t\treturn __x64_{entry}(regs);"));
            c.push("\t}".into());
            c.push(format!("\tnxm_sc_hits[{k}]++;"));
            for recipe in recipes {
                c.push("\t{".into());
                c.push("\t\tlong ret;".into());
                c.push(String::new());
                c.push(format!("\t\tif (likely(nxm_r_{name}_{recipe}(regs, &ret))) {{"));
                c.push(format!("\t\t\tnxm_kind_hits[{k}]++;"));
                c.push("\t\t\treturn ret;".into());
                c.push("\t\t}".into());
                c.push(format!("\t\tnxm_kind_misses[{k}]++;"));
                c.push("\t}".into());
            }
            c.push("\tr = *regs;".into());
            for (i, v) in &fixed {
                c.push(format!("\tr.{} = {v:#x}UL;", REGS[*i]));
            }
            c.push(format!("\t[[clang::always_inline]] return __x64_{entry}(&r);"));
        }
        c.push("}".into());
        c.push(String::new());
    }
    c.push("static __always_inline long nxm_sc_dispatch(const struct pt_regs *regs, unsigned int which)".into());
    c.push("{".into());
    c.push("\tswitch (which) {".into());
    for k in 0..ordered.len() {
        c.push(format!("\tcase {k}: return nxm_sc_{k}(regs);"));
    }
    c.extend(["\t}".to_string(), "\treturn -ENOSYS;".into(), "}".into(), String::new()]);
    c.extend(
        [
            "long nxm_sc_call(const struct pt_regs *regs, unsigned int which)",
            "{",
            "\tif (nxm_measuring()) {",
            "\t\tu64 before = nxm_measure_now();",
            "\t\tlong ret = nxm_sc_dispatch(regs, which);",
            "",
            "\t\tnxm_sc_cost[which] += nxm_measure_now() - before;",
            "\t\tnxm_sc_timed[which]++;",
            "\t\treturn ret;",
            "\t}",
            "\treturn nxm_sc_dispatch(regs, which);",
            "}",
            "",
        ]
        .map(String::from),
    );
    std::fs::write(format!("{out_dir}/special.c"), c.join("\n")).map_err(|e| e.to_string())?;

    let generic_sites = sites
        .iter()
        .filter(|s| {
            s["calls"]
                .as_array()
                .into_iter()
                .flatten()
                .all(|c| {
                    keys.key_of(
                        c["nr"].as_i64().unwrap_or(-1),
                        args_of(&c["args"]),
                        &paths_of(&c["paths"]),
                        Some((s["object"].as_str().unwrap_or(""), s["site"].as_str().unwrap_or(""))),
                    )
                    .is_none()
                })
        })
        .count();
    let report = json!({
        "schema": "nixamura.special/v1",
        "entries": report_entries,
        "fixed_paths": fixed_report,
        "fixed_bytes_in_kernel": carried,
        "constant_paths_not_fixed": keys.unfixed_paths,
        "in_place": in_place,
        "unwrapped": unwrapped,
        "wrapper_copies": copies_made,
        "call_sites_through_wrappers": call_sites,
        "deepest_copy_chain": deepest,
        "sites": sites.len(),
        "generic_sites": generic_sites,
        "skipped": skipped,
        "uncopyable_wrappers": uncopyable,
        "objects_rewritten": replace.len(),
        "level": if level2 { 2 } else { 1 },
        "folded_reads": fold_report,
        "folded_reads_done": folds_done,
        "folded_reads_blocked": fold_blocked,
        "folded_reads_dropped": fold_dropped,
        "entries_with_recipes": with_recipes,
        "seen_without_recipe": keys
            .no_recipe
            .iter()
            .map(|((call, kind), n)| json!({"call": call, "kind": kind, "calls": n}))
            .collect::<Vec<Value>>(),
    });
    std::fs::write(format!("{out_dir}/special.json"), serde_json::to_string_pretty(&report).unwrap() + "\n")
        .map_err(|e| e.to_string())?;
    eprintln!(
        "specialize: {} entries; {} sites patched in place, {} of {} call sites unwrapped through {} function copies (chains up to {} calls deep), {} objects rewritten",
        ordered.len(),
        in_place,
        unwrapped,
        call_sites,
        copies_made,
        deepest,
        replace.len()
    );
    for (why, n) in skipped.iter().chain(uncopyable.iter()) {
        eprintln!("specialize:   left generic ({n}): {why}");
    }
    Ok(())
}
