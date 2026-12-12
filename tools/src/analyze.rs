// SPDX-License-Identifier: GPL-2.0
//! Work out which system calls a closure's programs can make.
//!
//!   nixamura analyze --syscalls syscalls.tsv --facts facts.json \
//!       --store-paths paths.txt --out syscalls.json [--jobs N]
//!
//! Runs the call-site extractor over every x86-64 ELF object in the closure,
//! again and again until the summaries of wrapper functions stop changing,
//! so that constants are followed through wrappers across library
//! boundaries. Then walks the combined call graph from every program's entry
//! point and reports the system calls on reachable code.
//!
//! What counts as reachable:
//!   - a file can be run or loaded only if something that runs mentions it.
//!     Starting from the units' command lines, a file is reached when a
//!     reached file contains its store path, or contains the name of an
//!     executable as a whole word in a script (a PATH lookup), or names it
//!     in DT_NEEDED. This is the rule Nix itself uses to find references,
//!     applied per file;
//!   - a shared object nothing links against is taken to be a plugin that
//!     may be dlopen'd, with every exported function callable. It is reached
//!     when its store path is mentioned and either it sits in a directory of
//!     its own kind (no linked libraries beside it) or its file name is
//!     mentioned;
//!   - a function whose address is stored or computed anywhere in a loaded
//!     object is callable, with unknown arguments.
//!
//! A call whose number cannot be resolved makes the result "open": the
//! caller must keep every system call.

use crate::callsites::{self, Output, Table, Target, Tpl};
use crate::elf::{self, Elf};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

/// Idioms the dataflow cannot see through, resolved by what the code is
/// known to do. glibc runs set*id on every thread by handing the call number
/// to a helper in a struct; the numbers are those of the callers:
/// setuid setgid setreuid setregid setgroups setresuid setresgid.
const SETXID: [i64; 7] = [105, 106, 113, 114, 116, 117, 119];
const MODELS: [&str; 4] =
    ["__nptl_setxid", "__GI___nptl_setxid", "__nptl_setxid_sighandler", "__GI___nptl_setxid_sighandler"];

/// Go's counterpart of the setxid broadcast: `syscall.AllThreadsSyscall`
/// makes a call on the current thread, then has every other thread repeat
/// it from a record of its number and arguments. This is the function that
/// repeats. The first call is an ordinary call site with the number in a
/// register, and is analysed as one.
const GO_REPLAY: &str = "runtime.runPerThreadSyscall";

pub struct Obj {
    pub path: String,
    pub real: String,
    needed: Vec<String>,
    soname: Option<String>,
    runpath: Vec<String>,
    pub executable: bool,
    deps: Vec<usize>,
    pub plugin: bool,
    pub out: Output,
    imported: BTreeSet<Arc<str>>,
    imports_sig: String,
}

fn realpath(p: &str) -> String {
    std::fs::canonicalize(p).map(|p| p.to_string_lossy().into_owned()).unwrap_or_else(|_| p.to_string())
}

fn walk(root: &Path, f: &mut dyn FnMut(&Path)) {
    let Ok(rd) = std::fs::read_dir(root) else { return };
    let mut entries: Vec<PathBuf> = rd.flatten().map(|e| e.path()).collect();
    entries.sort();
    for p in entries {
        match std::fs::symlink_metadata(&p) {
            Ok(m) if m.is_dir() => walk(&p, f),
            Ok(_) => f(&p),
            Err(_) => {}
        }
    }
}

fn find_elfs(store_paths: &[String]) -> Vec<Obj> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for sp in store_paths {
        walk(Path::new(sp), &mut |p| {
            let Ok(m) = std::fs::symlink_metadata(p) else { return };
            if !m.is_file() || m.len() < 64 || !seen.insert((m.dev(), m.ino())) {
                return;
            }
            let mut head = [0u8; 64];
            {
                use std::io::Read;
                let Ok(mut f) = std::fs::File::open(p) else { return };
                if f.read_exact(&mut head).is_err() || !elf::is_candidate(&head) {
                    return;
                }
            }
            let Ok(data) = std::fs::read(p) else { return };
            let Some(e) = Elf::parse(data) else { return };
            let dynamic = e.dynamic();
            let mut o = Obj {
                path: p.to_string_lossy().into_owned(),
                real: realpath(&p.to_string_lossy()),
                needed: Vec::new(),
                soname: None,
                runpath: Vec::new(),
                executable: e.kind == elf::ET_EXEC || e.has_interp(),
                deps: Vec::new(),
                plugin: false,
                out: Output::default(),
                imported: BTreeSet::new(),
                imports_sig: String::new(),
            };
            for &(tag, value) in &dynamic {
                let Some(s) = e.dynstr(&dynamic, value) else { continue };
                match tag {
                    elf::DT_NEEDED => o.needed.push(s.to_string()),
                    elf::DT_SONAME => o.soname = Some(s.to_string()),
                    elf::DT_RPATH | elf::DT_RUNPATH => o.runpath.extend(s.split(':').map(str::to_string)),
                    _ => {}
                }
            }
            out.push(o);
        });
    }
    out
}

fn basename(p: &str) -> &str {
    p.rsplit('/').next().unwrap_or(p)
}

fn dirname(p: &str) -> &str {
    p.rsplit_once('/').map(|(d, _)| d).unwrap_or("")
}

/// Resolve DT_NEEDED names to objects in the closure.
fn link(objs: &mut [Obj]) {
    let by_real: HashMap<String, usize> = objs.iter().enumerate().map(|(i, o)| (o.real.clone(), i)).collect();
    let mut by_name: HashMap<String, Vec<usize>> = HashMap::new();
    for (i, o) in objs.iter().enumerate() {
        by_name.entry(basename(&o.path).to_string()).or_default().push(i);
        if let Some(s) = &o.soname {
            by_name.entry(s.clone()).or_default().push(i);
        }
    }
    let mut linked = HashSet::new();
    for i in 0..objs.len() {
        let origin = dirname(&objs[i].path).to_string();
        let mut deps = Vec::new();
        for n in &objs[i].needed {
            let found = objs[i].runpath.iter().find_map(|d| {
                let d = d.replace("$ORIGIN", &origin).replace("${ORIGIN}", &origin);
                by_real.get(&realpath(&format!("{d}/{n}"))).copied()
            });
            match found {
                Some(f) => deps.push(f),
                // Found through the loader's own search or a parent's path:
                // take every object of that name.
                None => deps.extend(by_name.get(n).into_iter().flatten().filter(|c| **c != i)),
            }
        }
        linked.extend(deps.iter().copied());
        objs[i].deps = deps;
    }
    for (i, o) in objs.iter_mut().enumerate() {
        o.plugin = !o.executable && !linked.contains(&i);
    }
}

// --------------------------------------------------------------- extraction

fn run_all(objs: &[Obj], todo: &[usize], table: &Table, imports: &[Vec<(Arc<str>, Tpl)>], jobs: usize) -> Vec<Output> {
    let next = AtomicUsize::new(0);
    let results: Mutex<Vec<Option<Output>>> = Mutex::new((0..todo.len()).map(|_| None).collect());
    std::thread::scope(|scope| {
        for _ in 0..jobs.max(1) {
            scope.spawn(|| loop {
                let k = next.fetch_add(1, Ordering::Relaxed);
                if k >= todo.len() {
                    break;
                }
                let o = &objs[todo[k]];
                let out = std::fs::read(&o.path)
                    .ok()
                    .and_then(Elf::parse)
                    .map(|e| callsites::extract(&o.path, &e, &table.arity, &table.path_args, &imports[k]))
                    .unwrap_or_default();
                results.lock().unwrap()[k] = Some(out);
            });
        }
    });
    results.into_inner().unwrap().into_iter().map(|o| o.unwrap()).collect()
}

fn adopt(o: &mut Obj, out: Output) {
    o.imported = out
        .edges
        .iter()
        .filter_map(|(_, t)| match t {
            Target::Import(n) => Some(n.clone()),
            _ => None,
        })
        .collect();
    o.out = out;
}

fn extract_all(objs: &mut [Obj], table: &Table, jobs: usize) -> Result<(), String> {
    // First pass without knowing what each object imports: give it nothing,
    // learn its imports and its own summaries. Objects whose imports turn
    // out to have summaries are run again with them, until nothing changes.
    let all: Vec<usize> = (0..objs.len()).collect();
    let none: Vec<Vec<(Arc<str>, Tpl)>> = vec![Vec::new(); objs.len()];
    for (i, out) in run_all(objs, &all, table, &none, jobs).into_iter().enumerate() {
        adopt(&mut objs[i], out);
    }
    for pass in 0..12 {
        let mut summaries: HashMap<&str, Vec<(usize, &Tpl)>> = HashMap::new();
        for (i, o) in objs.iter().enumerate() {
            for (name, t) in &o.out.summaries {
                summaries.entry(name).or_default().push((i, t));
            }
        }
        let mut todo = Vec::new();
        let mut imports = Vec::new();
        let mut sigs = Vec::new();
        for (i, o) in objs.iter().enumerate() {
            let mut list = Vec::new();
            let mut sig = String::new();
            for n in &o.imported {
                for (provider, t) in summaries.get(&**n).into_iter().flatten() {
                    if *provider != i {
                        sig.push_str(n);
                        sig.push(' ');
                        sig.push_str(&t.signature());
                        sig.push('\n');
                        list.push((n.clone(), (*t).clone()));
                    }
                }
            }
            if sig != o.imports_sig {
                todo.push(i);
                imports.push(list);
                sigs.push(sig);
            }
        }
        if todo.is_empty() {
            return Ok(());
        }
        eprintln!("analyze: pass {}: {} objects import wrappers", pass + 2, todo.len());
        let outs = run_all(objs, &todo, table, &imports, jobs);
        for ((i, out), sig) in todo.into_iter().zip(outs).zip(sigs) {
            adopt(&mut objs[i], out);
            objs[i].imports_sig = sig;
        }
    }
    Err("wrapper summaries did not settle".into())
}

// ------------------------------------------------------------ file mentions

fn find(hay: &[u8], needle: &[u8]) -> bool {
    if needle.is_empty() || hay.len() < needle.len() {
        return needle.is_empty();
    }
    let first = needle[0];
    let last = hay.len() - needle.len();
    let mut i = 0;
    while i <= last {
        match hay[i..=last].iter().position(|b| *b == first) {
            None => return false,
            Some(k) => {
                i += k;
                if &hay[i..i + needle.len()] == needle {
                    return true;
                }
                i += 1;
            }
        }
    }
    false
}

fn is_word(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'+' | b'-')
}

/// Every `/nix/store/<hash>-<name>[/...]` in `data`.
fn store_refs(data: &[u8]) -> Vec<String> {
    const PREFIX: &[u8] = b"/nix/store/";
    let mut out = Vec::new();
    let mut i = 0;
    while i + PREFIX.len() + 34 <= data.len() {
        let Some(k) = data[i..].iter().position(|b| *b == b'/') else { break };
        i += k;
        if !data[i..].starts_with(PREFIX) {
            i += 1;
            continue;
        }
        let h = i + PREFIX.len();
        let hash_ok = data.len() >= h + 34
            && data[h..h + 32].iter().all(|b| b.is_ascii_digit() || b.is_ascii_lowercase())
            && data[h + 32] == b'-';
        if !hash_ok {
            i += 1;
            continue;
        }
        let mut end = h + 33;
        while end < data.len() && (is_word(data[end]) || data[end] == b'/') {
            end += 1;
        }
        if end > h + 33 {
            out.push(String::from_utf8_lossy(&data[i..end]).into_owned());
        }
        i = end;
    }
    out
}

fn store_root(p: &str) -> String {
    p.split('/').take(4).collect::<Vec<_>>().join("/")
}

struct Narrow {
    reached: BTreeSet<String>,
    why: HashMap<String, String>,
    queue: Vec<String>,
    words: HashSet<Vec<u8>>,
    roots_seen: HashSet<String>,
    current: String,
}

impl Narrow {
    fn reach_file(&mut self, real: String, how: &str) {
        if !self.reached.contains(&real) && Path::new(&real).is_file() {
            self.why.insert(real.clone(), format!("{how} in {}", self.current));
            self.reached.insert(real.clone());
            self.queue.push(real);
        }
    }

    fn scan(
        &mut self,
        data: &[u8],
        with_words: bool,
        links: &[(Vec<u8>, String)],
        commands: &HashMap<Vec<u8>, BTreeSet<String>>,
    ) {
        for m in store_refs(data) {
            self.roots_seen.insert(store_root(&m));
            // A mention may run on into what follows it; try shorter forms.
            let mut m = m.as_str();
            while m.matches('/').count() >= 3 {
                let p = Path::new(m);
                if p.is_file() {
                    self.reach_file(realpath(m), "path");
                    break;
                }
                if p.exists() {
                    break;
                }
                match m["/nix/store/".len()..].rfind('/') {
                    Some(k) => m = &m[.."/nix/store/".len() + k],
                    None => break,
                }
            }
        }
        for (link, target) in links {
            if find(data, link) {
                self.reach_file(target.clone(), &format!("path {}", String::from_utf8_lossy(link)));
            }
        }
        // Command names are looked for in scripts. A compiled program is
        // taken to start others by a path it contains, or through a shell
        // script; strings in a binary are too often prose to tell.
        if with_words && data.starts_with(b"#!") {
            for w in data.split(|b| !is_word(*b)).filter(|w| w.len() >= 2) {
                if self.words.insert(w.to_vec()) {
                    for real in commands.get(w).into_iter().flatten() {
                        self.reach_file(real.clone(), &format!("command name '{}'", String::from_utf8_lossy(w)));
                    }
                }
            }
        }
    }
}

/// The files a service can come to run or load, by following mentions.
fn narrow(objs: &[Obj], store_paths: &[String], facts: &Value) -> (BTreeSet<String>, HashMap<String, String>) {
    let by_real: HashMap<&str, usize> = objs.iter().enumerate().map(|(i, o)| (o.real.as_str(), i)).collect();
    let mut commands: HashMap<Vec<u8>, BTreeSet<String>> = HashMap::new();
    for sp in store_paths {
        walk(Path::new(sp), &mut |p| {
            let Ok(m) = std::fs::metadata(p) else { return };
            if !m.is_file() || m.permissions().mode() & 0o111 == 0 {
                return;
            }
            let real = realpath(&p.to_string_lossy());
            if by_real.get(real.as_str()).is_some_and(|i| !objs[*i].executable) {
                return;
            }
            let name = p.file_name().unwrap().to_string_lossy().into_owned().into_bytes();
            commands.entry(name).or_default().insert(real);
        });
    }
    let links: Vec<(Vec<u8>, String)> = facts["links"]
        .as_object()
        .into_iter()
        .flatten()
        .filter_map(|(k, v)| Some((k.clone().into_bytes(), realpath(v.as_str()?))))
        .collect();
    let linked_dirs: HashSet<&str> = objs.iter().filter(|o| !o.plugin).map(|o| dirname(&o.real)).collect();

    let mut n = Narrow {
        reached: BTreeSet::new(),
        why: HashMap::new(),
        queue: Vec::new(),
        words: HashSet::new(),
        roots_seen: HashSet::new(),
        current: "the units' command lines".into(),
    };
    let configs: Vec<Value> =
        facts["services"].as_array().into_iter().flatten().map(|s| s["serviceConfig"].clone()).collect();
    n.scan(Value::Array(configs).to_string().as_bytes(), false, &links, &commands);
    loop {
        while let Some(real) = n.queue.pop() {
            let Ok(data) = std::fs::read(&real) else { continue };
            n.current = real.clone();
            n.scan(&data, true, &links, &commands);
            if let Some(i) = by_real.get(real.as_str()) {
                for d in &objs[*i].deps {
                    n.reach_file(objs[*d].real.clone(), "DT_NEEDED");
                }
            }
        }
        let before = n.reached.len();
        for o in objs.iter().filter(|o| o.plugin) {
            if n.reached.contains(&o.real) || !n.roots_seen.contains(&store_root(&o.real)) {
                continue;
            }
            let named = n.words.contains(basename(&o.path).as_bytes())
                || o.soname.as_ref().is_some_and(|s| n.words.contains(s.as_bytes()));
            if !linked_dirs.contains(dirname(&o.real)) || named {
                n.current = "its store path, mentioned by a reached file".into();
                n.reach_file(o.real.clone(), "plugin");
            }
        }
        if n.reached.len() == before {
            break;
        }
    }
    (n.reached, n.why)
}

// ------------------------------------------------------------- reachability

type Key = (usize, u64);

struct Reach<'a> {
    objs: &'a [Obj],
    providers: HashMap<&'a str, Vec<Key>>,
    loaded: HashSet<usize>,
    reached: HashSet<Key>,
    weak: HashSet<Key>,
    demanded: HashSet<&'a str>,
    demanded_weak: HashSet<&'a str>,
    work: Vec<Key>,
}

impl<'a> Reach<'a> {
    fn enter(&mut self, key: Key, weak: bool) {
        if weak {
            self.weak.insert(key);
        }
        if self.reached.insert(key) {
            self.work.push(key);
        }
    }

    fn demand(&mut self, name: &'a str, weak: bool) {
        if weak {
            self.demanded_weak.insert(name);
        } else if self.demanded.contains(name) {
            return;
        }
        self.demanded.insert(name);
        for key in self.providers.get(name).cloned().unwrap_or_default() {
            if self.loaded.contains(&key.0) {
                self.enter(key, weak);
            }
        }
    }

    fn load(&mut self, i: usize) {
        if !self.loaded.insert(i) {
            return;
        }
        let o = &self.objs[i];
        for r in &o.out.taken {
            self.enter((i, *r), true);
        }
        for n in &o.out.taken_imports {
            self.demand(n, true);
        }
        for (name, r) in &o.out.exports {
            if o.plugin {
                self.enter((i, *r), true);
            } else if self.demanded.contains(&**name) {
                let weak = self.demanded_weak.contains(&**name);
                self.enter((i, *r), weak);
            }
        }
        for d in &o.deps {
            self.load(*d);
        }
    }
}

fn reach<'a>(objs: &'a [Obj], allowed: &BTreeSet<String>) -> Reach<'a> {
    let mut r = Reach {
        objs,
        providers: HashMap::new(),
        loaded: HashSet::new(),
        reached: HashSet::new(),
        weak: HashSet::new(),
        demanded: HashSet::new(),
        demanded_weak: HashSet::new(),
        work: Vec::new(),
    };
    for (i, o) in objs.iter().enumerate() {
        for (name, addr) in &o.out.exports {
            r.providers.entry(name).or_default().push((i, *addr));
        }
    }
    for (i, o) in objs.iter().enumerate() {
        if allowed.contains(&o.real) {
            r.load(i);
        }
    }
    let orphans: Vec<HashSet<u64>> = objs.iter().map(|o| o.out.orphans.iter().copied().collect()).collect();
    let mut edges: Vec<HashMap<u64, Vec<&Target>>> = Vec::new();
    for o in objs {
        let mut m: HashMap<u64, Vec<&Target>> = HashMap::new();
        for (from, to) in &o.out.edges {
            m.entry(*from).or_default().push(to);
        }
        edges.push(m);
    }
    while let Some((i, region)) = r.work.pop() {
        if orphans[i].contains(&region) {
            r.weak.insert((i, region));
        }
        for t in edges[i].get(&region).cloned().unwrap_or_default() {
            match t {
                Target::Import(n) => r.demand(n, false),
                Target::Local(a) => r.enter((i, *a), false),
            }
        }
    }
    r
}

fn hex(v: u64) -> String {
    format!("{v:#x}")
}

struct Call {
    nr: i64,
    args: [Option<i64>; 6],
    paths: [Option<Arc<str>>; 6],
    via: Vec<Value>,
    seen: HashSet<String>,
}

pub fn main(args: &[String]) -> Result<(), String> {
    let mut opt: HashMap<&str, &str> = HashMap::new();
    let mut it = args.iter();
    while let Some(a) = it.next() {
        let v = it.next().ok_or_else(|| format!("{a} needs a value"))?;
        opt.insert(a.as_str(), v.as_str());
    }
    let need = |k: &str| opt.get(k).copied().ok_or_else(|| format!("missing {k}"));
    let full_table = callsites::read_table(need("--syscalls")?)?;
    let table = &full_table.rows;
    let read = |p: &str| std::fs::read_to_string(p).map_err(|e| format!("{p}: {e}"));
    let store_paths: Vec<String> =
        read(need("--store-paths")?)?.lines().map(str::trim).filter(|l| !l.is_empty()).map(str::to_string).collect();
    let facts: Value = serde_json::from_str(&read(need("--facts")?)?).map_err(|e| format!("facts: {e}"))?;
    let jobs = match opt.get("--jobs") {
        Some(j) => j.parse().map_err(|_| "--jobs: not a number".to_string())?,
        None => std::thread::available_parallelism().map(|n| n.get()).unwrap_or(1),
    };
    let out_path = need("--out")?;

    let mut objs = find_elfs(&store_paths);
    link(&mut objs);
    extract_all(&mut objs, &full_table, jobs)?;
    let (allowed, why) = narrow(&objs, &store_paths, &facts);
    let r = reach(&objs, &allowed);

    let names: HashMap<i64, &str> = table.iter().map(|(nr, _, name, _)| (*nr, name.as_str())).collect();
    let name_of = |n: i64| names.get(&n).map(|s| s.to_string()).unwrap_or_else(|| format!("nr{n}"));
    let by_path: HashMap<&str, usize> = objs.iter().enumerate().map(|(i, o)| (o.path.as_str(), i)).collect();
    let mut numbers = BTreeSet::new();
    let mut dynamic: BTreeMap<(String, u64), Value> = BTreeMap::new();
    let mut sites: BTreeMap<(String, u64), Vec<Call>> = BTreeMap::new();
    // Which entry of a site's list holds a given call; a wrapper everything
    // goes through has too many to search each time.
    type CallKey = (String, u64, i64, [Option<i64>; 6], [Option<Arc<str>>; 6]);
    let mut index: HashMap<CallKey, usize> = HashMap::new();
    let mut modeled = 0usize;
    // A program in source form is linked into the image; what it calls is
    // in its module, which this analysis does not read.
    for p in crate::programs::find(&store_paths) {
        dynamic.insert(
            (p.path.clone(), 0),
            json!({"object": p.path, "site": "-", "symbol": "source-form program: its calls are not analyzed", "reached_in": p.path}),
        );
    }

    for (i, o) in objs.iter().enumerate() {
        if !r.loaded.contains(&i) {
            continue;
        }
        for rec in &o.out.records {
            let orphan_site = rec.region == 0;
            let key = (i, rec.region);
            if !orphan_site && !r.reached.contains(&key) {
                continue;
            }
            if rec.open && !orphan_site && !r.weak.contains(&key) {
                continue;
            }
            let nrs: Vec<i64> = match rec.nr {
                Some(n) => vec![n],
                None => {
                    let sym = by_path
                        .get(&*rec.origin)
                        .and_then(|j| objs[*j].out.symbols.get(&rec.site))
                        .map(|s| s.to_string())
                        .unwrap_or_else(|| "-".into());
                    let caller = o.out.symbols.get(&rec.region).map(|s| &**s).unwrap_or("-");
                    if MODELS.contains(&sym.as_str()) {
                        modeled += 1;
                        SETXID.to_vec()
                    } else if o.out.is_go && caller == GO_REPLAY {
                        // It makes no call that was not first made, with its
                        // number in view, by the function that asked.
                        modeled += 1;
                        Vec::new()
                    } else {
                        dynamic.entry((rec.origin.to_string(), rec.site)).or_insert_with(|| {
                            json!({"object": &*rec.origin, "site": hex(rec.site), "symbol": sym, "reached_in": o.path})
                        });
                        continue;
                    }
                }
            };
            for n in nrs {
                numbers.insert(n);
                let calls = sites.entry((rec.origin.to_string(), rec.site)).or_default();
                let via = json!({
                    "object": o.path, "at": hex(rec.via), "len": rec.via_len, "kind": rec.via_kind,
                    "callee": rec.callee.as_deref().unwrap_or("-"), "target": hex(rec.via_target), "nr_imm": hex(rec.nr_imm), "depth": rec.depth,
                    "chain": rec.chain.iter().map(|l| json!({
                        "object": &*l.object, "at": hex(l.at), "len": l.len, "kind": l.kind,
                        "callee": l.callee.as_deref().unwrap_or("-"), "target": hex(l.target),
                    })).collect::<Vec<_>>(),
                });
                let k = *index.entry((rec.origin.to_string(), rec.site, n, rec.args, rec.paths.clone())).or_insert_with(|| {
                    calls.push(Call { nr: n, args: rec.args, paths: rec.paths.clone(), via: Vec::new(), seen: HashSet::new() });
                    calls.len() - 1
                });
                if calls[k].seen.insert(via.to_string()) {
                    calls[k].via.push(via);
                }
            }
        }
    }

    // What a rewriter needs to know about each reachable site and wrapper.
    let mut local: Map<String, Value> = Map::new();
    for (origin, site) in sites.keys() {
        let Some(j) = by_path.get(origin.as_str()) else { continue };
        let mut views: Vec<(Option<i64>, [Option<i64>; 6], [Option<Arc<str>>; 6], u64)> = Vec::new();
        for rec in &objs[*j].out.records {
            if rec.via == 0 && rec.site == *site && *rec.origin == **origin {
                let v = (rec.nr, rec.args, rec.paths.clone(), rec.nr_imm);
                if !views.contains(&v) {
                    views.push(v);
                }
            }
        }
        if let [(Some(nr), view_args, view_paths, imm)] = &views[..] {
            if *imm != 0 {
                let view_paths: Vec<Option<&str>> = view_paths.iter().map(|p| p.as_deref()).collect();
                local.entry(origin.clone()).or_insert_with(|| json!({}))[hex(*site)] =
                    json!({"nr": nr, "args": view_args, "paths": view_paths, "nr_imm": hex(*imm)});
            }
        }
    }
    let mut providers: BTreeMap<&str, BTreeSet<&str>> = BTreeMap::new();
    for (i, o) in objs.iter().enumerate().filter(|(i, _)| r.loaded.contains(i)) {
        let _ = i;
        for (name, _) in &o.out.exports {
            providers.entry(name).or_default().insert(&o.path);
        }
    }
    let wrappers: Map<String, Value> = providers
        .iter()
        .filter(|(_, p)| p.len() == 1)
        .map(|(n, p)| (n.to_string(), json!(p.iter().next().unwrap())))
        .collect();
    let loaded = |i: usize| r.loaded.contains(&i);
    let cancel: BTreeSet<&str> = objs
        .iter()
        .enumerate()
        .filter(|(i, o)| {
            loaded(*i)
                && (o.imported.contains("pthread_cancel") || o.out.taken_imports.iter().any(|n| &**n == "pthread_cancel"))
        })
        .map(|(_, o)| o.path.as_str())
        .collect();

    // A reached file that names a dynamic-loader override could change which
    // library a call binds to. The loader and libc name them all; skip those.
    const OVERRIDES: [&[u8]; 3] = [b"LD_PRELOAD", b"LD_AUDIT", b"LD_LIBRARY_PATH"];
    let mut loader_overrides = Vec::new();
    for real in &allowed {
        let base = basename(real);
        if base.starts_with("ld-linux") || base.starts_with("libc.so") || base.starts_with("libc-") {
            continue;
        }
        let Ok(data) = std::fs::read(real) else { continue };
        if OVERRIDES.iter().any(|n| find(&data, n)) {
            loader_overrides.push(real.clone());
        }
    }
    for svc in facts["services"].as_array().into_iter().flatten() {
        let text = svc.to_string();
        if OVERRIDES.iter().any(|n| find(text.as_bytes(), n)) {
            loader_overrides.push(format!("unit {}", svc["name"].as_str().unwrap_or("?")));
        }
    }

    let count = |f: &dyn Fn(usize, &Obj) -> bool| objs.iter().enumerate().filter(|(i, o)| f(*i, o)).count();
    let stats = json!({
        "objects": objs.len(),
        "objects_loaded": r.loaded.len(),
        "modeled_sites": modeled,
        "library_models": objs
            .iter()
            .enumerate()
            .filter(|(i, o)| r.loaded.contains(i) && !o.out.relays.is_empty())
            .map(|(_, o)| json!({
                "object": o.path,
                "functions": o.out.relays.iter().map(|a| hex(*a)).collect::<Vec<_>>(),
                "model": "system calls through a private table of function pointers that forward to syscall(): called only by this library's own indirect calls, with the number as first argument",
            }))
            .collect::<Vec<_>>(),
        "executables": count(&|_, o| o.executable),
        "executables_reached": count(&|i, o| o.executable && loaded(i)),
        "plugins": count(&|_, o| o.plugin),
        "plugins_reached": count(&|i, o| o.plugin && loaded(i)),
        "functions": objs.iter().map(|o| o.out.functions).sum::<usize>(),
        "functions_reached": r.reached.len(),
        "syscall_instructions": objs.iter().map(|o| o.out.syscall_insns).sum::<usize>(),
        "sites_reached": sites.len(),
    });
    let mut sorted: Vec<&Obj> = objs.iter().collect();
    sorted.sort_by(|a, b| a.path.cmp(&b.path));
    let programs: Map<String, Value> = sorted
        .iter()
        .filter(|o| o.executable && allowed.contains(&o.real))
        .map(|o| (o.path.clone(), json!(why.get(&o.real).cloned().unwrap_or_default())))
        .collect();
    let site_list: Vec<Value> = sites
        .iter_mut()
        .map(|((object, site), calls)| {
            calls.sort_by_key(|c| (c.nr, format!("{:?}{:?}", c.args, c.paths)));
            let calls: Vec<Value> = calls
                .iter()
                .map(|c| json!({"nr": c.nr, "name": name_of(c.nr), "args": c.args, "paths": c.paths.iter().map(|p| p.as_deref()).collect::<Vec<_>>(), "via": c.via}))
                .collect();
            json!({"object": object, "site": hex(*site), "calls": calls})
        })
        .collect();
    let out = json!({
        "schema": "nixamura.syscalls/v1",
        "open": !dynamic.is_empty(),
        "numbers": numbers,
        "names": numbers.iter().map(|n| name_of(*n)).collect::<Vec<_>>(),
        "dynamic": dynamic.values().collect::<Vec<_>>(),
        "stats": stats,
        "loader_overrides": loader_overrides,
        "local": local,
        "wrappers": wrappers,
        "pthread_cancel_users": cancel,
        "programs": programs,
        "sites": site_list,
    });
    let text = serde_json::to_string_pretty(&out).map_err(|e| e.to_string())?;
    std::fs::write(out_path, text + "\n").map_err(|e| format!("{out_path}: {e}"))?;
    eprintln!(
        "analyze: {} objects, {} reachable sites, {} of {} system calls, {} unresolved",
        objs.len(),
        sites.len(),
        numbers.len(),
        table.len(),
        dynamic.len()
    );
    Ok(())
}
