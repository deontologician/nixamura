//! source-bind: the dynamic loader's work, done once when the image is built.
//!
//!   nixamura source-bind --units <file> --libc <dir> --dl <dir>
//!       [--allocator <file>] --plugins <file> --out <dir>
//!
//! Each file of a source-form closure was projected once (source/unit.sh):
//! `--units` lists the directories. A program is such a file with an entry.
//! For each program this finds what the loader would: the libraries it
//! names, in the loader's search order, with the allocator and the C
//! library behind them; the shared objects its code could
//! dlopen (`--plugins` lists the closure's), each with the libraries only it
//! names; and for every name a file needs, the first file in that order
//! that exports it. A name nothing exports stops the build unless the
//! reference is weak.
//!
//! One copy of a file serves every program in which all its names bind the
//! same way. Where they do not (one program replaces the allocator, another
//! does not), the file has a variant per way. Out come
//!
//!   v/<n>/unit       the directory of the file variant <n> is of
//!   v/<n>/map        `<name> <new name>` for every name it defines or needs:
//!                    its own get the prefix `nxu<n>_`, the others the name
//!                    of the definition they bind to, or 0
//!   v/<n>/undefine   `<kind> <name>` for definitions of its own that another
//!                    file's takes the place of
//!   p/<n>/program.h  what userland/start.c is compiled with for a program
//!   index.tsv        `<path>\t<entry>`
//!   starts.tsv       `<entry>\t<n>` for each distinct program

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::fmt::Write as _;

use crate::{ir, source_dlopen};

#[derive(Default)]
struct Unit {
    dir: String,
    path: String,
    opaque: bool,
    /// name -> kind (func, glob, alias, native)
    defs: HashMap<u32, String>,
    /// (name, weak)
    undef: Vec<(u32, bool)>,
    exports: HashSet<u32>,
    aliases: HashMap<u32, u32>,
    preempt: Vec<u32>,
    needed: Vec<String>,
    runpath: Vec<String>,
    entry: Option<String>,
}

#[derive(Default)]
struct Names {
    ids: HashMap<String, u32>,
    text: Vec<String>,
}

impl Names {
    fn id(&mut self, name: &str) -> u32 {
        if let Some(id) = self.ids.get(name) {
            return *id;
        }
        let id = self.text.len() as u32;
        self.ids.insert(name.to_string(), id);
        self.text.push(name.to_string());
        id
    }
}

fn lines(dir: &str, file: &str) -> Result<Vec<String>, String> {
    match std::fs::read_to_string(format!("{dir}/{file}")) {
        Ok(text) => Ok(text.lines().filter(|l| !l.is_empty()).map(str::to_string).collect()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(e) => Err(format!("{dir}/{file}: {e}")),
    }
}

fn read_unit(dir: &str, names: &mut Names) -> Result<Unit, String> {
    let mut unit = Unit { dir: dir.to_string(), ..Unit::default() };
    unit.path = lines(dir, "path")?.into_iter().next().ok_or_else(|| format!("{dir}/path: empty"))?;
    unit.opaque = std::path::Path::new(&format!("{dir}/opaque")).exists();
    for line in lines(dir, "defs")? {
        let mut it = line.split(' ');
        let (Some(name), Some(_origin), Some(kind)) = (it.next(), it.next(), it.next()) else {
            return Err(format!("{dir}/defs: bad line {line:?}"));
        };
        let id = names.id(name);
        unit.defs.insert(id, kind.to_string());
    }
    for line in lines(dir, "undef")? {
        let (kind, name) = line.split_once(' ').ok_or_else(|| format!("{dir}/undef: bad line {line:?}"))?;
        unit.undef.push((names.id(name), kind == "W"));
    }
    for line in lines(dir, "exports")? {
        unit.exports.insert(names.id(&line));
    }
    for line in lines(dir, "aliases")? {
        let (name, implementation) = line.split_once(' ').ok_or_else(|| format!("{dir}/aliases: bad line {line:?}"))?;
        unit.aliases.insert(names.id(name), names.id(implementation));
    }
    for line in lines(dir, "preempt")? {
        unit.preempt.push(names.id(&line));
    }
    unit.needed = lines(dir, "needed")?;
    unit.runpath = lines(dir, "runpath")?;
    unit.entry = lines(dir, "entry")?.into_iter().next();
    Ok(unit)
}

/// How the names of one file bind in one place: what it takes from which
/// file, and which of its own definitions give way.
#[derive(Clone, PartialEq, Eq, Hash)]
struct Sig {
    unit: usize,
    /// (name, the file and the name there; None for a weak reference
    /// nothing satisfies)
    binds: Vec<(u32, Option<(usize, u32)>)>,
    undefine: Vec<u32>,
}

/// The files one program is linked against, in the loader's search order,
/// and for every exported name the first of them that has it.
struct Scope {
    order: Vec<usize>,
    first: HashMap<u32, usize>,
}

struct Plugin {
    unit: usize,
    /// The libraries only it names, then itself: the order to start them in.
    start: Vec<usize>,
}

struct Program {
    exe: usize,
    scope: std::rc::Rc<Scope>,
    /// The order to run constructors in.
    start: Vec<usize>,
    dl: bool,
    plugins: Vec<Plugin>,
    names: Vec<(String, usize)>,
    /// file -> how it binds here
    sigs: HashMap<usize, usize>,
}

struct Binder {
    units: Vec<Unit>,
    names: Names,
    by_path: HashMap<String, usize>,
    libc: usize,
    dl: usize,
    allocator: Option<usize>,
    /// The unwinder a program gets that was not linked against one, where
    /// the C library itself needs one (glibc).
    unwinder: Option<usize>,
    sigs: Vec<Sig>,
    sig_ids: HashMap<Sig, usize>,
    scopes: HashMap<Vec<usize>, std::rc::Rc<Scope>>,
    modules: HashMap<usize, std::rc::Rc<ir::Module>>,
    targets: HashMap<Vec<usize>, std::rc::Rc<source_dlopen::Targets>>,
    special: HashSet<u32>,
    /// (program, library) where the order of dlopen calls would decide
    /// how the library's names bind.
    order_dependent: BTreeSet<(usize, usize)>,
}

enum Bound {
    Sig(Sig),
    /// Names it needs that nothing exports.
    Missing(Vec<u32>),
}

impl Binder {
    fn needed(&self, unit: usize) -> Result<Vec<usize>, String> {
        self.units[unit]
            .needed
            .iter()
            .map(|path| {
                self.by_path
                    .get(path)
                    .copied()
                    .ok_or_else(|| format!("{} names {path}, which was not projected", self.units[unit].path))
            })
            .collect()
    }

    /// The libraries a file names, breadth first, without those in `known`.
    fn libraries(&self, from: usize, known: &HashSet<usize>) -> Result<Vec<usize>, String> {
        let mut out = Vec::new();
        let mut seen: HashSet<usize> = HashSet::from([from]);
        let mut queue = VecDeque::from([from]);
        while let Some(unit) = queue.pop_front() {
            for library in self.needed(unit)? {
                if seen.insert(library) && !known.contains(&library) {
                    out.push(library);
                    queue.push_back(library);
                }
            }
        }
        Ok(out)
    }

    /// The same files with each after the ones it names.
    fn start_order(&self, from: usize, among: &HashSet<usize>) -> Result<Vec<usize>, String> {
        fn visit(b: &Binder, unit: usize, among: &HashSet<usize>, seen: &mut HashSet<usize>, out: &mut Vec<usize>) -> Result<(), String> {
            if !seen.insert(unit) {
                return Ok(());
            }
            for library in b.needed(unit)? {
                if among.contains(&library) {
                    visit(b, library, among, seen, out)?;
                }
            }
            out.push(unit);
            Ok(())
        }
        let mut out = Vec::new();
        visit(self, from, among, &mut HashSet::new(), &mut out)?;
        Ok(out)
    }

    fn scope(&mut self, order: Vec<usize>) -> std::rc::Rc<Scope> {
        if let Some(scope) = self.scopes.get(&order) {
            return scope.clone();
        }
        let mut first = HashMap::new();
        for (position, unit) in order.iter().enumerate() {
            for name in &self.units[*unit].exports {
                first.entry(*name).or_insert(position);
            }
        }
        let scope = std::rc::Rc::new(Scope { order: order.clone(), first });
        self.scopes.insert(order, scope.clone());
        scope
    }

    /// The first file that exports a name, and its place in the search
    /// order: the program's files, then those of the object being opened.
    fn find(&self, scope: &Scope, local: &[usize], name: u32) -> Option<(usize, usize)> {
        if let Some(position) = scope.first.get(&name) {
            return Some((scope.order[*position], *position));
        }
        local
            .iter()
            .position(|unit| self.units[*unit].exports.contains(&name))
            .map(|i| (local[i], scope.order.len() + i))
    }

    fn bind(&self, unit: usize, scope: &Scope, local: &[usize]) -> Result<Bound, String> {
        let u = &self.units[unit];
        let position = scope
            .order
            .iter()
            .position(|x| *x == unit)
            .or_else(|| local.iter().position(|x| *x == unit).map(|i| scope.order.len() + i))
            .ok_or("a file is bound outside its search order")?;
        let target = |definer: usize, name: u32| -> Result<(usize, u32), String> {
            let d = &self.units[definer];
            if d.opaque {
                return Err(format!(
                    "{} takes {} from {}, which carries no bitcode",
                    u.path, self.names.text[name as usize], d.path
                ));
            }
            Ok((definer, d.aliases.get(&name).copied().unwrap_or(name)))
        };
        let mut binds = Vec::new();
        let mut missing = Vec::new();
        for (name, weak) in &u.undef {
            if self.special.contains(name) || crate::ir_program::parse_site(&self.names.text[*name as usize]).is_some() {
                continue;
            }
            match self.find(scope, local, *name) {
                Some((definer, _)) => binds.push((*name, Some(target(definer, *name)?))),
                None if *weak => binds.push((*name, None)),
                None => missing.push(*name),
            }
        }
        if !missing.is_empty() {
            return Ok(Bound::Missing(missing));
        }
        let mut undefine = Vec::new();
        if !u.opaque {
            for name in &u.preempt {
                if !u.exports.contains(name) || !u.defs.contains_key(name) {
                    continue;
                }
                if let Some((definer, at)) = self.find(scope, local, *name) {
                    if at < position && definer != unit {
                        binds.push((*name, Some(target(definer, *name)?)));
                        undefine.push(*name);
                    }
                }
            }
        }
        binds.sort();
        undefine.sort();
        Ok(Bound::Sig(Sig { unit, binds, undefine }))
    }

    fn sig(&mut self, sig: Sig) -> usize {
        if let Some(id) = self.sig_ids.get(&sig) {
            return *id;
        }
        let id = self.sigs.len();
        self.sig_ids.insert(sig.clone(), id);
        self.sigs.push(sig);
        id
    }

    fn missing_text(&self, unit: usize, missing: &[u32]) -> String {
        let mut names: Vec<&str> = missing.iter().map(|n| self.names.text[*n as usize].as_str()).collect();
        names.sort();
        let shown = names.len().min(12);
        let more = if names.len() > shown { format!(" and {} more", names.len() - shown) } else { String::new() };
        format!("{}: nothing it is linked against exports {}{more}", self.units[unit].path, names[..shown].join(" "))
    }

    fn module(&mut self, unit: usize) -> Result<std::rc::Rc<ir::Module>, String> {
        if let Some(module) = self.modules.get(&unit) {
            return Ok(module.clone());
        }
        let module = if self.units[unit].opaque {
            ir::Module::default()
        } else {
            ir::Module::parse(&ir::disassemble(&format!("{}/module.bc", self.units[unit].dir))?)
        };
        let module = std::rc::Rc::new(module);
        self.modules.insert(unit, module.clone());
        Ok(module)
    }

    /// The file names the code of these files passes to dlopen.
    fn dl_targets(&mut self, mut units: Vec<usize>) -> Result<std::rc::Rc<source_dlopen::Targets>, String> {
        units.sort();
        units.dedup();
        if let Some(targets) = self.targets.get(&units) {
            return Ok(targets.clone());
        }
        let modules: Vec<std::rc::Rc<ir::Module>> =
            units.iter().map(|u| self.module(*u)).collect::<Result<_, _>>()?;
        let refs: Vec<&ir::Module> = modules.iter().map(|m| &**m).collect();
        let targets = std::rc::Rc::new(source_dlopen::analyze(&refs));
        self.targets.insert(units, targets.clone());
        Ok(targets)
    }

    fn program(&mut self, exe: usize, candidates: &[usize]) -> Result<Program, String> {
        let libraries = self.libraries(exe, &HashSet::new())?;
        let mut order = vec![exe];
        order.extend(&libraries);
        let dlopen = self.names.id("dlopen");
        let dl = order.iter().any(|u| self.units[*u].undef.iter().any(|(n, _)| *n == dlopen));
        let mut first = Vec::new();
        first.push(self.libc);
        // The allocator comes after the program's own libraries and
        // before the C library: it replaces the C library's, and anything
        // the program or its libraries define replaces it in turn.
        if let Some(allocator) = self.allocator {
            if !order.contains(&allocator) {
                order.push(allocator);
                first.push(allocator);
            }
        }
        if dl {
            order.push(self.dl);
            first.push(self.dl);
        }
        // glibc unwinds (thread cancellation, backtrace) with a library it
        // loads by name when it first needs it. In an image, which loads
        // nothing, a program whose own link left the unwinder out (a build
        // that passes --as-needed drops what it does not call) is given
        // the set's, after everything it does have.
        if let Some(unwinder) = self.unwinder {
            let has = |binder: &Binder, name: &str| binder.names.ids.get(name).map_or(false, |id| order.iter().any(|u| binder.units[*u].exports.contains(id)));
            if !order.contains(&unwinder) && !has(self, "_Unwind_Backtrace") {
                order.push(unwinder);
                first.push(unwinder);
            }
        }
        order.push(self.libc);
        let global: HashSet<usize> = order.iter().copied().collect();
        let mut start = first;
        let among: HashSet<usize> = libraries.iter().copied().chain([exe]).collect();
        for unit in self.start_order(exe, &among)? {
            if !start.contains(&unit) {
                start.push(unit);
            }
        }
        let scope = self.scope(order.clone());
        let mut program = Program { exe, scope: scope.clone(), start, dl, plugins: Vec::new(), names: Vec::new(), sigs: HashMap::new() };
        // A library without bitcode can only be left out, which is right
        // exactly when nothing binds to it; bind() stops at the first
        // name that does.
        program.start.retain(|unit| !self.units[*unit].opaque);
        let bitcode: Vec<usize> = order.iter().copied().filter(|unit| !self.units[*unit].opaque).collect();
        for unit in &bitcode {
            match self.bind(*unit, &scope, &[])? {
                Bound::Sig(sig) => {
                    let id = self.sig(sig);
                    program.sigs.insert(*unit, id);
                }
                Bound::Missing(missing) => return Err(self.missing_text(*unit, &missing)),
            }
        }
        if !dl {
            return Ok(program);
        }

        // dlopen. Where every call passes a constant file name, those
        // files are the answer. Where some call computes the name it may be
        // any shared object the program can find, and the answer is every
        // one in the closure. Either way the loader's own test applies: an
        // object whose undefined names the program's files, the object's
        // own libraries and the C library can supply could be loaded, and
        // is built in. Its names bind as the loader would bind them when
        // it is opened: after the program's, among itself and the
        // libraries only it names.
        let candidate: HashSet<usize> = candidates.iter().copied().collect();
        let mut tried: HashSet<usize> = HashSet::new();
        let mut code: Vec<usize> = order.clone();
        loop {
            let targets = self.dl_targets(code.clone())?;
            let before = program.plugins.len();
            let mut wanted = Vec::new();
            for name in &targets.names {
                // A name with a directory is that file. One without is
                // looked for as the loader would for a library some object
                // of the program asks for: on the RUNPATH of each.
                let found = if name.contains('/') {
                    std::fs::canonicalize(name).ok()
                } else {
                    code.iter()
                        .flat_map(|u| self.units[*u].runpath.iter())
                        .map(|dir| format!("{dir}/{name}"))
                        .find(|p| std::path::Path::new(p).exists())
                        .and_then(|p| std::fs::canonicalize(p).ok())
                };
                let Some(unit) = found.and_then(|p| self.by_path.get(p.to_str()?).copied()) else { continue };
                if !candidate.contains(&unit) {
                    continue;
                }
                if !name.contains('/') && !program.names.iter().any(|(n, u)| n == name && *u == unit) {
                    program.names.push((name.clone(), unit));
                }
                wanted.push(unit);
            }
            let open = !targets.open.is_empty();
            if open {
                wanted.extend(candidates);
            }
            for unit in wanted {
                if global.contains(&unit) || !tried.insert(unit) {
                    continue;
                }
                let mut local = vec![unit];
                local.extend(self.libraries(unit, &global)?);
                let mut bound = Vec::new();
                let mut loadable = true;
                for member in &local {
                    match self.bind(*member, &scope, &local) {
                        Ok(Bound::Sig(sig)) => bound.push((*member, sig)),
                        Ok(Bound::Missing(_)) => {
                            loadable = false;
                            break;
                        }
                        Err(e) => {
                            return Err(format!(
                                "{} could dlopen {}, and then {e}",
                                self.units[exe].path, self.units[unit].path
                            ))
                        }
                    }
                }
                if !loadable {
                    continue;
                }
                if let Some(member) = local.iter().find(|m| self.units[**m].opaque) {
                    return Err(format!(
                        "{} could dlopen {}, and {} carries no bitcode",
                        self.units[exe].path, self.units[unit].path, self.units[*member].path
                    ));
                }
                for (member, sig) in bound {
                    let id = self.sig(sig);
                    // A library an object taken earlier brought along
                    // is already bound, as it would be in a process
                    // that opened that one first (the acknowledged
                    // assumption `dlopen-order`).
                    match program.sigs.get(&member) {
                        Some(earlier) if *earlier != id => {
                            self.order_dependent.insert((exe, member));
                        }
                        Some(_) => {}
                        None => {
                            program.sigs.insert(member, id);
                        }
                    }
                }
                let among: HashSet<usize> = local.iter().copied().collect();
                let start = self.start_order(unit, &among)?;
                for member in &local {
                    if !code.contains(member) {
                        code.push(*member);
                    }
                }
                program.plugins.push(Plugin { unit, start });
            }
            // An object just taken may itself load others.
            if open || program.plugins.len() == before {
                break;
            }
        }
        program.names.retain(|(_, unit)| program.plugins.iter().any(|p| p.unit == *unit));
        Ok(program)
    }
}

pub fn main(args: &[String]) -> Result<(), String> {
    let usage = "usage: nixamura source-bind --units <file> --libc <dir> --dl <dir> [--allocator <file>] [--unwinder <file>] [--linked <file>] --plugins <file> --out <dir>";
    let mut opt: HashMap<&str, &str> = HashMap::new();
    for pair in args.chunks(2) {
        match pair {
            [k, v] => opt.insert(k.as_str(), v.as_str()),
            _ => return Err(usage.into()),
        };
    }
    let need = |k: &str| opt.get(k).copied().ok_or_else(|| format!("missing {k}\n{usage}"));
    let out = need("--out")?;
    let read = |p: &str| std::fs::read_to_string(p).map_err(|e| format!("{p}: {e}"));

    let mut names = Names::default();
    let mut units = Vec::new();
    let mut by_path = HashMap::new();
    let mut dirs: Vec<String> = read(need("--units")?)?.lines().filter(|l| !l.is_empty()).map(str::to_string).collect();
    let special_dirs = [need("--libc")?, need("--dl")?];
    dirs.extend(special_dirs.iter().map(|d| d.to_string()));
    for dir in &dirs {
        let unit = read_unit(dir, &mut names)?;
        if by_path.insert(unit.path.clone(), units.len()).is_some() {
            return Err(format!("{} was projected twice", unit.path));
        }
        units.push(unit);
    }
    let (libc, dl) = (units.len() - 2, units.len() - 1);
    let allocator = match opt.get("--allocator") {
        Some(path) => Some(*by_path.get(*path).ok_or_else(|| format!("the allocator {path} was not projected"))?),
        None => None,
    };
    let unwinder = match opt.get("--unwinder") {
        Some(path) => Some(*by_path.get(*path).ok_or_else(|| format!("the unwinder {path} was not projected"))?),
        None => None,
    };
    if let Some(unwinder) = unwinder {
        if units[unwinder].opaque {
            return Err(format!("the unwinder {} carries no bitcode", units[unwinder].path));
        }
    }
    // Not named: where the C library needs one, the closure's own (the
    // library with bitcode that exports the unwinder's interface; the
    // first by path, should there be two).
    let unwinder = unwinder.or_else(|| {
        let id = *names.ids.get("_Unwind_Backtrace")?;
        if !units[libc].undef.iter().any(|(name, _)| *name == id) {
            return None;
        }
        (0..units.len())
            .filter(|unit| *unit != libc && !units[*unit].opaque && units[*unit].exports.contains(&id))
            .min_by(|a, b| units[*a].path.cmp(&units[*b].path))
    });
    if let Some(allocator) = allocator {
        if units[allocator].opaque {
            return Err(format!("the allocator {} carries no bitcode", units[allocator].path));
        }
    }
    let candidates: Vec<usize> = read(need("--plugins")?)?
        .lines()
        .filter_map(|path| by_path.get(path).copied())
        .collect::<BTreeSet<usize>>()
        .into_iter()
        .collect();
    // What the kernel defines for every program.
    let special: HashSet<u32> = ["nxm_sys"].iter().map(|n| names.id(n)).collect();
    let mut binder = Binder {
        units,
        names,
        by_path,
        libc,
        dl,
        allocator,
        unwinder,
        sigs: Vec::new(),
        sig_ids: HashMap::new(),
        scopes: HashMap::new(),
        modules: HashMap::new(),
        targets: HashMap::new(),
        special,
        order_dependent: BTreeSet::new(),
    };

    // Programs, by path. The same executable at two paths is one program.
    let mut executables: Vec<usize> = (0..binder.units.len()).filter(|u| binder.units[*u].entry.is_some()).collect();
    executables.sort_by(|a, b| binder.units[*a].path.cmp(&binder.units[*b].path));
    let mut index = String::new();
    let mut seen: HashSet<String> = HashSet::new();
    let mut programs = Vec::new();
    let mut errors = Vec::new();
    for exe in executables {
        let entry = binder.units[exe].entry.clone().unwrap();
        writeln!(index, "{}\t{entry}", binder.units[exe].path).unwrap();
        if binder.units[exe].opaque {
            errors.push(format!("{} carries no bitcode", binder.units[exe].path));
            continue;
        }
        if !seen.insert(entry) {
            continue;
        }
        match binder.program(exe, &candidates) {
            Ok(program) => programs.push(program),
            Err(e) => errors.push(e),
        }
    }
    if !errors.is_empty() {
        return Err(format!("these cannot be linked into the image:\n  {}", errors.join("\n  ")));
    }

    // Variants. Two uses of a file are the same variant when its names
    // bind to the same names of the same variants of other files; files
    // may need each other in a circle, so this is found by refinement:
    // start from how each use binds to files, and split until every use
    // of a class binds to the same classes.
    let mut color: Vec<HashMap<usize, usize>> = programs.iter().map(|p| p.sigs.clone()).collect();
    let mut classes = binder.sigs.len();
    loop {
        let mut ids: HashMap<(usize, Vec<usize>), usize> = HashMap::new();
        let mut next: Vec<HashMap<usize, usize>> = Vec::with_capacity(programs.len());
        for (p, program) in programs.iter().enumerate() {
            let mut colors = HashMap::with_capacity(program.sigs.len());
            for (unit, sig) in &program.sigs {
                let mut definers: Vec<usize> = binder.sigs[*sig].binds.iter().filter_map(|(_, to)| to.map(|(u, _)| u)).collect();
                definers.sort();
                definers.dedup();
                let key = (color[p][unit], definers.iter().map(|d| color[p][d]).collect::<Vec<usize>>());
                let n = ids.len();
                colors.insert(*unit, *ids.entry(key).or_insert(n));
            }
            next.push(colors);
        }
        let count = ids.len();
        color = next;
        if count == classes {
            break;
        }
        classes = count;
    }
    // Numbered in the order programs and their files come.
    let mut variant: HashMap<usize, usize> = HashMap::new();
    let mut representative: Vec<(usize, usize)> = Vec::new();
    for (p, program) in programs.iter().enumerate() {
        let mut order: Vec<usize> = program.scope.order.clone();
        for plugin in &program.plugins {
            order.extend(&plugin.start);
        }
        for unit in order.into_iter().filter(|unit| program.sigs.contains_key(unit)) {
            let class = color[p][&unit];
            if !variant.contains_key(&class) {
                variant.insert(class, representative.len());
                representative.push((p, unit));
            }
        }
    }
    let variant_of = |p: usize, unit: usize| variant[&color[p][&unit]];

    // Where the copies go: the files with the most, and for the first of
    // them what makes two of its copies differ, followed from file to
    // file to a name that binds differently.
    {
        let mut copies: HashMap<usize, usize> = HashMap::new();
        for (_, unit) in &representative {
            *copies.entry(*unit).or_default() += 1;
        }
        let mut most: Vec<(usize, usize)> = copies.into_iter().filter(|(_, n)| *n > 1).map(|(u, n)| (n, u)).collect();
        most.sort_by(|a, b| b.cmp(a));
        for (n, unit) in most.iter().take(5) {
            eprintln!("source-bind: {n} copies of {}", binder.units[*unit].path);
        }
        if let Some((_, unit)) = most.first() {
            let users: Vec<usize> = (0..programs.len()).filter(|p| programs[*p].sigs.contains_key(unit)).collect();
            let other = users.iter().copied().find(|p| variant_of(*p, *unit) != variant_of(users[0], *unit));
            if let Some(b) = other {
                let a = users[0];
                let mut at = *unit;
                for _ in 0..12 {
                    let (sa, sb) = (&binder.sigs[programs[a].sigs[&at]], &binder.sigs[programs[b].sigs[&at]]);
                    if sa != sb {
                        let to: HashMap<u32, Option<(usize, u32)>> = sb.binds.iter().copied().collect();
                        let differs = sa.binds.iter().find(|(name, target)| to.get(name) != Some(target));
                        let file = |t: Option<(usize, u32)>| t.map_or("nothing", |(u, _)| binder.units[u].path.as_str());
                        match differs {
                            Some((name, target)) => eprintln!(
                                "source-bind:   {} takes {} from {} in one program and from {} in another",
                                binder.units[at].path,
                                binder.names.text[*name as usize],
                                file(*target),
                                file(to.get(name).copied().flatten())
                            ),
                            None => {
                                let (ua, ub): (HashSet<u32>, HashSet<u32>) =
                                    (sa.undefine.iter().copied().collect(), sb.undefine.iter().copied().collect());
                                let mut names: Vec<&str> =
                                    ua.symmetric_difference(&ub).map(|n| binder.names.text[*n as usize].as_str()).collect();
                                names.sort();
                                names.truncate(12);
                                eprintln!(
                                    "source-bind:   {} gives way to another file's definition in one program and not in another: {}",
                                    binder.units[at].path,
                                    names.join(" ")
                                );
                            }
                        }
                        break;
                    }
                    let next = sa.binds.iter().filter_map(|(_, to)| to.map(|(u, _)| u)).find(|u| {
                        programs[a].sigs.contains_key(u) && programs[b].sigs.contains_key(u) && variant_of(a, *u) != variant_of(b, *u)
                    });
                    match next {
                        Some(u) => {
                            eprintln!("source-bind:   {} differs with {}", binder.units[at].path, binder.units[u].path);
                            at = u;
                        }
                        None => break,
                    }
                }
            }
        }
    }

    // And every first cause, with NXM_BIND_WHY set: each name some file
    // takes from different files in different programs, with how many
    // files do. The copies of everything else follow from these.
    if let Ok(only) = std::env::var("NXM_BIND_WHY") {
        let mut splits: BTreeMap<(String, Vec<String>), BTreeSet<usize>> = BTreeMap::new();
        // (Set to part of a path, only the files with it in theirs.)
        for unit in (0..binder.units.len()).filter(|u| only == "1" || binder.units[*u].path.contains(&only)) {
            let mut targets: HashMap<u32, BTreeSet<Option<usize>>> = HashMap::new();
            let mut sigs: HashSet<usize> = HashSet::new();
            for program in &programs {
                let Some(sig) = program.sigs.get(&unit) else { continue };
                if !sigs.insert(*sig) {
                    continue;
                }
                for (name, to) in &binder.sigs[*sig].binds {
                    targets.entry(*name).or_default().insert(to.map(|(u, _)| u));
                }
            }
            for (name, to) in targets.into_iter().filter(|(_, to)| to.len() > 1) {
                let files = to.iter().map(|u| u.map_or("nothing".to_string(), |u| binder.units[u].path.clone())).collect();
                splits.entry((binder.names.text[name as usize].clone(), files)).or_default().insert(unit);
            }
        }
        let mut splits: Vec<_> = splits.into_iter().collect();
        splits.sort_by_key(|(_, units)| std::cmp::Reverse(units.len()));
        for ((name, files), units) in splits.iter().take(60) {
            let first = units.iter().next().map_or("", |u| binder.units[*u].path.as_str());
            eprintln!("source-bind: why: {name} in {} files (first {first}) from: {}", units.len(), files.join(" | "));
        }
        eprintln!("source-bind: why: {} such names", splits.len());
    }

    let write = |p: String, data: &str| std::fs::write(&p, data).map_err(|e| format!("{p}: {e}"));
    for (n, (p, unit)) in representative.iter().enumerate() {
        let dir = format!("{out}/v/{n}");
        std::fs::create_dir_all(&dir).map_err(|e| format!("{dir}: {e}"))?;
        let u = &binder.units[*unit];
        let sig = &binder.sigs[programs[*p].sigs[unit]];
        let undefine: HashSet<u32> = sig.undefine.iter().copied().collect();
        let mut map = BTreeMap::new();
        for name in u.defs.keys() {
            if !undefine.contains(name) {
                let text = &binder.names.text[*name as usize];
                map.insert(text.clone(), format!("nxu{n}_{text}"));
            }
        }
        for (name, to) in &sig.binds {
            let new = match to {
                Some((definer, implementation)) => {
                    // The definition found may itself have given way to
                    // another file's, in the order this program's copy of
                    // that file was bound in: then it is that one.
                    let (mut definer, mut implementation) = (*definer, *implementation);
                    for _ in 0..8 {
                        let theirs = &binder.sigs[programs[*p].sigs[&definer]];
                        if !theirs.undefine.contains(&implementation) {
                            break;
                        }
                        match theirs.binds.iter().find(|(n, _)| *n == implementation) {
                            Some((_, Some(next))) => (definer, implementation) = *next,
                            _ => break,
                        }
                    }
                    format!("nxu{}_{}", variant_of(*p, definer), binder.names.text[implementation as usize])
                }
                None => "0".to_string(),
            };
            map.insert(binder.names.text[*name as usize].clone(), new);
        }
        let map: String = map.iter().map(|(name, new)| format!("{name} {new}\n")).collect();
        write(format!("{dir}/map"), &map)?;
        let undefine: String =
            sig.undefine.iter().map(|name| format!("{} {}\n", u.defs[name], binder.names.text[*name as usize])).collect();
        write(format!("{dir}/undefine"), &undefine)?;
        write(format!("{dir}/unit"), &format!("{}\n", u.dir))?;
    }

    let mut starts = String::new();
    let mut plugins = 0usize;
    for (p, program) in programs.iter().enumerate() {
        let dir = format!("{out}/p/{p}");
        std::fs::create_dir_all(&dir).map_err(|e| format!("{dir}: {e}"))?;
        let entry = binder.units[program.exe].entry.as_ref().unwrap();
        let v = |unit: usize| variant_of(p, unit);
        // Where a name the start code uses is, as the program's own files
        // would find it.
        let global = |name: &str| -> Result<String, String> {
            let id = binder.names.ids.get(name).copied();
            let found = id.and_then(|id| binder.find(&program.scope, &[], id).map(|(unit, _)| (unit, id)));
            let (unit, id) = found.ok_or_else(|| format!("{}: nothing it is linked against exports {name}", binder.units[program.exe].path))?;
            let implementation = binder.units[unit].aliases.get(&id).copied().unwrap_or(id);
            Ok(format!("nxu{}_{}", v(unit), binder.names.text[implementation as usize]))
        };
        let mut h = String::new();
        writeln!(h, "/* {} */", binder.units[program.exe].path).unwrap();
        writeln!(h, "#define NXM_ENTRY {entry}").unwrap();
        writeln!(h, "#define NXM_MAIN nxu{}_main", v(program.exe)).unwrap();
        writeln!(h, "#define NXM_LIBC_START_MAIN {}", global("__libc_start_main")?).unwrap();
        writeln!(h, "#define NXM_ATEXIT {}", global("__cxa_atexit")?).unwrap();
        // A program linked against an unwinder has it read the image's
        // unwind tables: the loader it would ask describes no such file.
        // So does `_Unwind_Resume`, which compiled code calls by that one
        // name whichever copy of the unwinder its program has.
        if let (Ok(add), Ok(resume)) = (global("__unw_add_dynamic_eh_frame_section"), global("_Unwind_Resume")) {
            writeln!(h, "#define NXM_UNWIND_ADD {add}").unwrap();
            writeln!(h, "#define NXM_UNWIND_RESUME {resume}").unwrap();
        }
        let list = |units: &[usize]| units.iter().map(|u| format!(" U(nxu{}_nxm_unit)", v(*u))).collect::<String>();
        writeln!(h, "#define NXM_UNITS{}", list(&program.start)).unwrap();
        if program.dl {
            writeln!(h, "#define NXM_DL_SET nxu{}_nxm_dl_set", v(binder.dl)).unwrap();
            writeln!(h, "#define NXM_DL_SELF nxu{}_nxm_dl", v(program.exe)).unwrap();
            let mut flat = Vec::new();
            let mut libs = String::new();
            for plugin in &program.plugins {
                write!(libs, " L(nxu{}_nxm_dl, {}, {})", v(plugin.unit), flat.len(), plugin.start.len()).unwrap();
                flat.extend(&plugin.start);
            }
            writeln!(h, "#define NXM_DL_UNITS{}", list(&flat)).unwrap();
            writeln!(h, "#define NXM_DL_LIBS{libs}").unwrap();
            let mut table = String::new();
            for (name, unit) in &program.names {
                let at = program.plugins.iter().position(|pl| pl.unit == *unit).unwrap();
                write!(table, " N(\"{}\", {at})", name.replace(['"', '\\'], "")).unwrap();
            }
            writeln!(h, "#define NXM_DL_NAMES{table}").unwrap();
            plugins += program.plugins.len();
        }
        write(format!("{dir}/program.h"), &h)?;
        writeln!(starts, "{entry}\t{p}").unwrap();
    }
    let libraries: BTreeSet<usize> = binder.order_dependent.iter().map(|(_, library)| *library).collect();
    for library in libraries {
        let count = binder.order_dependent.iter().filter(|(_, l)| *l == library).count();
        eprintln!(
            "source-bind: {} is bound as for the first object that brings it along; another order of dlopen calls would bind it differently (in {count} programs)",
            binder.units[library].path
        );
    }
    write(format!("{out}/index.tsv"), &index)?;
    write(format!("{out}/starts.tsv"), &starts)?;
    // The copies some program starts with. The others are reached only by
    // dlopen, and the projection can compile those apart from the rest.
    // With --linked, only the copies the listed programs start with: the
    // projection then compiles every other copy apart as well, which is as
    // correct and keeps the kernel's link to what the list names.
    let linked: Option<BTreeSet<String>> = match opt.get("--linked") {
        Some(file) => Some(read(file)?.lines().filter(|l| !l.is_empty()).map(str::to_string).collect()),
        None => None,
    };
    if let Some(linked) = &linked {
        for path in linked {
            if !programs.iter().any(|program| &binder.units[program.exe].path == path) {
                return Err(format!("{path} is to be linked into the kernel, and is not a program of this closure"));
            }
        }
    }
    let mut started: BTreeSet<usize> = BTreeSet::new();
    for (p, program) in programs.iter().enumerate() {
        if linked.as_ref().is_some_and(|linked| !linked.contains(&binder.units[program.exe].path)) {
            continue;
        }
        for unit in program.scope.order.iter().chain(&program.start) {
            if let Some(c) = color[p].get(unit) {
                started.insert(variant[c]);
            }
        }
    }
    let started: String = started.iter().map(|n| format!("{n}\n")).collect();
    write(format!("{out}/started"), &started)?;
    eprintln!(
        "source-bind: {} programs at {} paths, {} files in {} variants, {} shared objects built in for dlopen",
        programs.len(),
        index.lines().count(),
        representative.iter().map(|(_, u)| *u).collect::<HashSet<_>>().len(),
        representative.len(),
        plugins
    );
    Ok(())
}
