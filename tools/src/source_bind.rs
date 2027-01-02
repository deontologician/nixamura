//! source-bind: the dynamic loader's work, done once when the image is built.
//!
//!   nixamura source-bind --units <file> --libc <dir> --dl <dir>
//!       [--allocator <file>] [--late 1] [--carried 1] --plugins <file> --out <dir>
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
//! same way. Where they do not (one program has a getenv of its own,
//! another does not), the file has a variant per way: each program's code
//! is then bound for that program alone, and the image holds a copy of the
//! file for each. That multiplies in a closure of many programs.
//!
//! With `--late` a name that binds one way in one program and another way
//! in the next is taken for what it is, not known when the image is built,
//! only when a process starts, and that is when it is bound. For each file
//! and each name it uses, what the name comes to is a table over the
//! programs the file is in, and "differently" means the table has two
//! different entries: another file, or another copy of the same file. A
//! function is then a jump through a pointer, in one file made here
//! (`late`); files whose tables agree where both are present share the
//! pointer. An object is storage in that file, which every file finds
//! first. Each program's start code fills in the pointers and the objects'
//! first contents from its column of the tables. What a loader does for
//! every name is done here for these. This is repeated until nothing new
//! is found, since a file with several copies gives the files that use
//! it several too, until their uses of it are bound late as well.
//!
//! A name stays bound here, with a copy of the file per way, where it
//! cannot be bound that way: it is neither a plain function nor an object
//! of known size wherever it is defined, some program leaves it unbound,
//! or it is an object that two files of one program find in different
//! files. Two files that share no pointer for a function have two
//! addresses for it, also in a program where it is one function for both:
//! code that compares such addresses across files is not served. Out
//! //! come
//!
//!   v/<n>/unit       the directory of the file variant <n> is of
//!   v/<n>/map        `<name> <new name>` for every name it defines or needs:
//!                    its own get the prefix `nxu<n>_`, the others the name
//!                    of the definition they bind to, or 0
//!   v/<n>/undefine   `<kind> <name>` for definitions of its own that another
//!                    file's takes the place of
//!   p/<n>/program.h  what userland/start.c is compiled with for a program
//!   late/late.c      the file of names bound when a process starts, if any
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
    /// The files it names, in its order: a path, or `=<name>` for a name
    /// that is not on its RUNPATH and is whatever loaded library has it.
    needed: Vec<String>,
    soname: Option<String>,
    runpath: Vec<String>,
    entry: Option<String>,
    /// What its exported names are, for a file with a table that says.
    types: Option<HashMap<u32, What>>,
}

/// What an exported name is (source/unit.sh, `types`).
#[derive(Clone, Copy, PartialEq, Eq)]
enum What {
    Function,
    /// Its size, the most its alignment can be (as a power of two), and
    /// where in its file it is: two names at one place are one object.
    Object { size: u64, align: u32, at: u32 },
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
    if std::path::Path::new(&format!("{dir}/types")).exists() {
        let mut types = HashMap::new();
        let mut twice = HashSet::new();
        for line in lines(dir, "types")? {
            let words: Vec<&str> = line.split(' ').collect();
            let number = |text: &str| text.parse::<u64>().map_err(|_| format!("{dir}/types: bad line {line:?}"));
            let what = match words[..] {
                [_, "F"] => What::Function,
                [_, "O", size, align, at] => What::Object { size: number(size)?, align: number(align)? as u32, at: names.id(at) },
                _ => return Err(format!("{dir}/types: bad line {line:?}")),
            };
            let name = names.id(words[0]);
            if types.insert(name, what).is_some_and(|before| before != what) {
                twice.insert(name);
            }
        }
        types.retain(|name, _| !twice.contains(name));
        unit.types = Some(types);
    }
    unit.needed = lines(dir, "needed")?;
    unit.soname = std::fs::read_to_string(format!("{dir}/soname")).ok().map(|s| s.trim().to_string()).filter(|s| !s.is_empty());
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
    /// The file of names bound when a process starts: first in every
    /// search order, once it is known which names those are.
    late: Option<usize>,
    /// (file, name) -> the late file's name for it: a function this file
    /// takes from, or gives way to, different files in different programs.
    slots: HashMap<(usize, u32), u32>,
    /// The closure has programs that stay executable files, and their
    /// shared objects with them (`--carried`).
    carried: bool,
    allocator: Option<usize>,
    /// The unwinder a program gets that was not linked against one, where
    /// the C library itself needs one (glibc).
    unwinder: Option<usize>,
    /// The unwinder's names that the C library leaves undefined.
    unwind: Vec<u32>,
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

/// A function bound when a process starts: the files that reach it
/// through one pointer, and for each program what the pointer is set to.
struct LateFunction {
    name: String,
    files: Vec<usize>,
    to: HashMap<usize, (usize, u32)>,
}

/// An object bound when a process starts: what it is at its largest, and
/// for each program the definition it starts as.
struct LateObject {
    name: u32,
    what: What,
    from: HashMap<usize, (usize, u32)>,
}

enum Bound {
    Sig(Sig),
    /// Names it needs that nothing exports.
    Missing(Vec<u32>),
}

/// Why the files a file names could not be had.
enum Unnamed {
    /// A file of the closure that was not projected: the build's fault.
    NotProjected(String),
    /// A name the loader would not find either: loading fails.
    NotLoaded(String),
}

impl From<Unnamed> for String {
    fn from(why: Unnamed) -> String {
        match why {
            Unnamed::NotProjected(s) | Unnamed::NotLoaded(s) => s,
        }
    }
}

impl Binder {
    /// The files `unit` names. A name that is not on its RUNPATH is the
    /// library of that name among those `loaded`, as it is for the loader,
    /// which looks at what it has before it looks anywhere.
    fn needed(&self, unit: usize, loaded: &dyn Fn(usize) -> bool) -> Result<Vec<usize>, Unnamed> {
        let path = &self.units[unit].path;
        self.units[unit]
            .needed
            .iter()
            .map(|needed| match needed.strip_prefix('=') {
                None => self
                    .by_path
                    .get(needed)
                    .copied()
                    .ok_or_else(|| Unnamed::NotProjected(format!("{path} names {needed}, which was not projected"))),
                Some(name) => (0..self.units.len())
                    .find(|&other| loaded(other) && self.units[other].soname.as_deref() == Some(name))
                    .ok_or_else(|| {
                        Unnamed::NotLoaded(format!(
                            "{path} names {name}, which is not on its RUNPATH and which nothing loaded before it is"
                        ))
                    }),
            })
            .collect()
    }

    /// The libraries a file names, breadth first, without those in `known`.
    fn libraries(&self, from: usize, known: &HashSet<usize>) -> Result<Vec<usize>, Unnamed> {
        let mut out = Vec::new();
        let mut seen: HashSet<usize> = HashSet::from([from]);
        let mut queue = VecDeque::from([from]);
        while let Some(unit) = queue.pop_front() {
            let named = self.needed(unit, &|other| seen.contains(&other) || known.contains(&other))?;
            for library in named {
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
            for library in b.needed(unit, &|other| among.contains(&other))? {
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
            if let (Some(late), Some(slot)) = (self.late, self.slots.get(&(unit, *name))) {
                binds.push((*name, Some((late, *slot))));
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
                // Its own uses of a function bound when the process starts
                // go the way everyone's do, wherever it stands here.
                if let (Some(late), Some(slot)) = (self.late, self.slots.get(&(unit, *name))) {
                    binds.push((*name, Some((late, *slot))));
                    undefine.push(*name);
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
        // An object bound when the process starts lives in the late file,
        // for every file alike. The file whose definition starts it off
        // may use its own without asking the loader (a program always
        // does): it is given the late file's too, or what it wrote there
        // would be seen by nobody else.
        if let Some(late) = self.late.filter(|late| *late != unit && !u.opaque) {
            for (name, kind) in &self.units[late].defs {
                if kind != "glob" || !u.exports.contains(name) || !u.defs.contains_key(name) || undefine.contains(name) {
                    continue;
                }
                let first = scope.order.iter().chain(local).find(|x| **x != late && self.units[**x].exports.contains(name));
                if first == Some(&unit) {
                    binds.push((*name, Some(target(late, *name)?)));
                    undefine.push(*name);
                }
            }
        }
        binds.sort();
        undefine.sort();
        Ok(Bound::Sig(Sig { unit, binds, undefine }))
    }

    /// What a name is in a file that exports it. A file without a table
    /// of that (one made for the image) says so for the functions its
    /// module defines.
    fn what(&self, unit: usize, name: u32) -> Option<What> {
        let u = &self.units[unit];
        match &u.types {
            Some(types) => types.get(&name).copied(),
            None => {
                let implementation = u.aliases.get(&name).unwrap_or(&name);
                (u.defs.get(implementation).map(String::as_str) == Some("func")).then_some(What::Function)
            }
        }
    }

    /// The definition a bound name comes to in one program: the one found
    /// may itself have given way to another file's, in the order this
    /// program's copy of that file was bound in, and then it is that one.
    fn settle(&self, sigs: &HashMap<usize, usize>, mut to: (usize, u32)) -> (usize, u32) {
        for _ in 0..8 {
            let theirs = &self.sigs[sigs[&to.0]];
            if !theirs.undefine.contains(&to.1) {
                break;
            }
            match theirs.binds.iter().find(|(n, _)| *n == to.1) {
                Some((_, Some(next))) => to = *next,
                _ => break,
            }
        }
        to
    }

    /// What is bound when a process starts. For a file and a name it uses
    /// or defines, the definition that name comes to is a table over the
    /// programs the file is in; where that table has two different entries
    /// the name is bound late, for every file that touches it. Two copies
    /// of one file are two definitions (`copies` says which copy a program
    /// has), so that a file with several does not give every file that
    /// uses it several too.
    ///
    /// The names found are added to `tables` and `objects`; true if any
    /// were. Bound again with those, there may be more.
    ///
    /// A function is a pointer. Files whose tables agree wherever both
    /// are present share one, and so one address for the function.
    ///
    /// An object is one place for all files, so within each program they
    /// have to agree on whose it is; it is as large as its largest
    /// definition, and a definition that shares its address with another
    /// exported name would become two.
    ///
    /// A name is left as it was, with a copy of the file per way, where
    /// somewhere it is neither of these or a weak reference to it finds
    /// nothing.
    fn late(
        &self,
        programs: &[Program],
        copies: Option<&[HashMap<usize, usize>]>,
        tables: &mut BTreeMap<(String, usize), HashMap<usize, (usize, u32)>>,
        objects: &mut BTreeMap<String, LateObject>,
    ) -> bool {
        let own_object = |unit: usize, name: u32| match self.what(unit, name)? {
            What::Function => Some(What::Function),
            What::Object { at, .. }
                if self.units[unit].types.as_ref()?.values().filter(|w| matches!(w, What::Object { at: other, .. } if *other == at)).count() > 1 =>
            {
                None
            }
            object => Some(object),
        };
        // What a file's use of a name comes to in one program, and what
        // the name is in the file it was found in.
        // and which copy of that file the program has. (A file's own
        // definition is the one in whichever copy is asking.)
        let uses = |p: usize, visit: &mut dyn FnMut(usize, u32, Option<(usize, u32)>, Option<What>, usize)| {
            for (unit, sig) in &programs[p].sigs {
                let (u, sig) = (&self.units[*unit], &self.sigs[*sig]);
                for (name, to) in &sig.binds {
                    if to.is_some_and(|(definer, _)| Some(definer) == self.late) {
                        continue;
                    }
                    let what = to.and_then(|(definer, _)| if self.units[definer].opaque { None } else { own_object(definer, *name) });
                    let to = to.map(|to| self.settle(&programs[p].sigs, to));
                    let copy = to.zip(copies).map_or(0, |((definer, _), copies)| copies[p][&definer]);
                    visit(*unit, *name, to, what, copy);
                }
                for name in &u.preempt {
                    if u.exports.contains(name) && u.defs.contains_key(name) && !sig.undefine.contains(name) {
                        visit(*unit, *name, Some((*unit, *name)), own_object(*unit, *name), 0);
                    }
                }
            }
        };
        let mut first: HashMap<(usize, u32), (Option<(usize, u32)>, usize)> = HashMap::new();
        let mut varies: HashSet<u32> = HashSet::new();
        let mut kind: HashMap<u32, Option<What>> = HashMap::new();
        for p in 0..programs.len() {
            // (name -> whose it is here, None once two files disagree)
            let mut here: HashMap<u32, Option<(usize, u32)>> = HashMap::new();
            uses(p, &mut |unit, name, to, what, copy| {
                let merged = match (kind.get(&name).copied(), what) {
                    (None, what) => what,
                    (Some(Some(What::Function)), Some(What::Function)) => what,
                    (Some(Some(What::Object { size: s, align: n, at })), Some(What::Object { size: t, align: m, .. })) => {
                        Some(What::Object { size: s.max(t), align: n.max(m), at })
                    }
                    _ => None,
                };
                kind.insert(name, merged);
                if *first.entry((unit, name)).or_insert((to, copy)) != (to, copy) {
                    varies.insert(name);
                }
                if *here.entry(name).or_insert(to) != to {
                    here.insert(name, None);
                }
            });
            for (name, whose) in here {
                if whose.is_none() && matches!(kind.get(&name), Some(Some(What::Object { .. }))) {
                    kind.insert(name, None);
                }
            }
        }
        drop(first);
        varies.retain(|name| kind[name].is_some());
        for p in 0..programs.len() {
            uses(p, &mut |unit, name, to, _, _| {
                if !varies.contains(&name) {
                    return;
                }
                let text = self.names.text[name as usize].clone();
                match kind[&name] {
                    Some(What::Function) => {
                        tables.entry((text, unit)).or_default().insert(p, to.unwrap());
                    }
                    Some(what) => {
                        objects.entry(text).or_insert_with(|| LateObject { name, what, from: HashMap::new() }).from.insert(p, to.unwrap());
                    }
                    None => unreachable!(),
                }
            });
        }
        !varies.is_empty()
    }

    /// The pointers for the functions bound when a process starts: files
    /// whose tables agree wherever both are present share one.
    fn pointers(tables: &BTreeMap<(String, usize), HashMap<usize, (usize, u32)>>) -> Vec<LateFunction> {
        let mut functions: Vec<LateFunction> = Vec::new();
        let mut begin = 0;
        let mut last = String::new();
        for ((name, unit), table) in tables.clone() {
            if name != last {
                begin = functions.len();
                last = name.clone();
            }
            let fits = |f: &LateFunction| table.iter().all(|(p, to)| f.to.get(p).is_none_or(|other| other == to));
            match functions[begin..].iter().position(fits) {
                Some(i) => {
                    functions[begin + i].to.extend(table);
                    functions[begin + i].files.push(unit);
                }
                None => functions.push(LateFunction { name, files: vec![unit], to: table }),
            }
        }
        functions
    }

    /// The copies. Two uses of a file are the same copy when its names
    /// bind to the same names of the same copies of other files; files
    /// may need each other in a circle, so this is found by refinement:
    /// start from how each use binds to files, and split until every use
    /// of a class binds to the same classes. For each program, the class
    /// of each of its files.
    fn copies(&self, programs: &[Program]) -> Vec<HashMap<usize, usize>> {
        let mut color: Vec<HashMap<usize, usize>> = programs.iter().map(|p| p.sigs.clone()).collect();
        let mut classes = self.sigs.len();
        loop {
            let mut ids: HashMap<(usize, Vec<usize>), usize> = HashMap::new();
            let mut next: Vec<HashMap<usize, usize>> = Vec::with_capacity(programs.len());
            for (p, program) in programs.iter().enumerate() {
                let mut colors = HashMap::with_capacity(program.sigs.len());
                for (unit, sig) in &program.sigs {
                    let mut definers: Vec<usize> = self.sigs[*sig].binds.iter().filter_map(|(_, to)| to.map(|(u, _)| u)).collect();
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
                return color;
            }
            classes = count;
        }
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
        let module = if self.units[unit].opaque || Some(unit) == self.late {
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
        let mut order: Vec<usize> = self.late.into_iter().chain([exe]).collect();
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
            let has = |binder: &Binder, id: &u32| order.iter().any(|u| binder.units[*u].exports.contains(id));
            if !order.contains(&unwinder) && !self.unwind.iter().all(|id| has(self, id)) {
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
            let named = wanted.len();
            if open {
                wanted.extend(candidates);
            }
            for (nth, unit) in wanted.into_iter().enumerate() {
                if global.contains(&unit) || !tried.insert(unit) {
                    continue;
                }
                // A shared object of a program that stays an executable
                // file is in the closure for that program. One that a
                // linked-in program names is still asked for below; one
                // it could only come to by a computed name is not built
                // in, and opening it fails when the program runs. The same
                // for one that needs such a library.
                // And for one that names a library the loader would not
                // find in this program.
                let mut local = vec![unit];
                match self.libraries(unit, &global) {
                    Ok(libraries) => local.extend(libraries),
                    Err(Unnamed::NotLoaded(_)) => continue,
                    Err(why) => return Err(why.into()),
                }
                if self.carried && nth >= named && local.iter().any(|m| self.units[*m].opaque) {
                    continue;
                }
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
    let usage = "usage: nixamura source-bind --units <file> --libc <dir> --dl <dir> [--allocator <file>] [--unwinder <file>] [--linked <file>] [--late 1] [--carried 1] --plugins <file> --out <dir>";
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
    // What the C library wants of an unwinder depends on what the closure
    // calls of it: backtrace() wants one set of names, thread cancellation
    // another.
    let unwind: Vec<u32> = units[libc].undef.iter().map(|(name, _)| *name).filter(|name| names.text[*name as usize].starts_with("_Unwind_")).collect();
    // Not named: where the C library needs one, the closure's own (the
    // library with bitcode that exports those names; the first by path,
    // should there be two).
    let unwinder = unwinder.or_else(|| {
        if unwind.is_empty() {
            return None;
        }
        (0..units.len())
            .filter(|unit| *unit != libc && !units[*unit].opaque && unwind.iter().all(|id| units[*unit].exports.contains(id)))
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
        late: None,
        slots: HashMap::new(),
        carried: opt.contains_key("--carried"),
        allocator,
        unwinder,
        unwind,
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
    let mut errors = Vec::new();
    executables.retain(|exe| {
        let entry = binder.units[*exe].entry.clone().unwrap();
        writeln!(index, "{}\t{entry}", binder.units[*exe].path).unwrap();
        if binder.units[*exe].opaque {
            errors.push(format!("{} carries no bitcode", binder.units[*exe].path));
            return false;
        }
        seen.insert(entry)
    });
    let bind_all = |binder: &mut Binder, errors: &mut Vec<String>| -> Vec<Program> {
        (binder.sigs, binder.sig_ids, binder.order_dependent) = Default::default();
        let mut programs = Vec::new();
        for exe in &executables {
            match binder.program(*exe, &candidates) {
                Ok(program) => programs.push(program),
                Err(e) => errors.push(e),
            }
        }
        programs
    };
    let mut programs = bind_all(&mut binder, &mut errors);
    if !errors.is_empty() {
        return Err(format!("these cannot be linked into the image:\n  {}", errors.join("\n  ")));
    }
    // Bound once to see which names bind differently from program to
    // program; then again with the file that holds those in front.
    // An object is one place every file finds by its name, since the late
    // file comes first in every search order; a function is a pointer the
    // files that agree on it are given by a name of the late file's own.
    // Found, bound again with them, and looked for again: until then a
    // file with copies gave the files that use it copies.
    let (mut tables, mut objects, mut functions) = (BTreeMap::new(), BTreeMap::new(), Vec::new());
    let mut copies: Option<Vec<HashMap<usize, usize>>> = None;
    while opt.contains_key("--late") && binder.late(&programs, copies.as_deref(), &mut tables, &mut objects) {
        functions = Binder::pointers(&tables);
        let mut unit = Unit { dir: format!("{out}/late"), path: "the names bound when a process starts".to_string(), ..Unit::default() };
        for object in objects.values() {
            unit.defs.insert(object.name, "glob".to_string());
            unit.exports.insert(object.name);
        }
        binder.slots.clear();
        for (slot, function) in functions.iter().enumerate() {
            let symbol = binder.names.id(&format!("nxm_late.{slot}.{}", function.name));
            unit.defs.insert(symbol, "func".to_string());
            let name = binder.names.id(&function.name);
            for file in &function.files {
                binder.slots.insert((*file, name), symbol);
            }
        }
        unit.defs.insert(binder.names.id("nxm_late"), "glob".to_string());
        match binder.late {
            Some(late) => binder.units[late] = unit,
            None => {
                binder.late = Some(binder.units.len());
                binder.units.push(unit);
            }
        }
        binder.scopes.clear();
        programs = bind_all(&mut binder, &mut errors);
        if !errors.is_empty() {
            return Err(format!("these cannot be linked into the image:\n  {}", errors.join("\n  ")));
        }
        copies = Some(binder.copies(&programs));
    }
    let late: Vec<LateObject> = objects.into_values().collect();

    let color = binder.copies(&programs);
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
        // The names bound now: for each, the definition this program's
        // own files find first.
        if let Some(unit) = binder.late {
            let (mut code, mut data) = (String::new(), String::new());
            for (slot, function) in functions.iter().enumerate() {
                let Some((definer, name)) = function.to.get(&p) else { continue };
                let own = if binder.sigs[program.sigs[definer]].undefine.contains(name) { "own." } else { "" };
                write!(code, " C({slot}, \"nxu{}_{own}{}\")", v(*definer), binder.names.text[*name as usize]).unwrap();
            }
            for (nth, object) in late.iter().enumerate() {
                let Some((definer, name)) = object.from.get(&p) else { continue };
                let Some(What::Object { size, .. }) = binder.what(*definer, object.name) else { continue };
                let own = if binder.sigs[program.sigs[definer]].undefine.contains(name) { "own." } else { "" };
                let (slot, text) = (functions.len() + nth, &binder.names.text);
                write!(data, " D({slot}, \"nxu{}_{}\", \"nxu{}_{own}{}\", {size})", v(unit), text[object.name as usize], v(*definer), text[*name as usize]).unwrap()
            }
            writeln!(h, "#define NXM_LATE nxu{}_nxm_late", v(unit)).unwrap();
            writeln!(h, "#define NXM_LATE_CODE{code}").unwrap();
            writeln!(h, "#define NXM_LATE_DATA{data}").unwrap();
        }
        write(format!("{dir}/program.h"), &h)?;
        writeln!(starts, "{entry}\t{p}").unwrap();
    }
    if let Some(unit) = binder.late {
        let dir = &binder.units[unit].dir;
        std::fs::create_dir_all(dir).map_err(|e| format!("{dir}: {e}"))?;
        // A function is a jump through its pointer, which leaves the
        // arguments where the caller put them; an object is the room for
        // it. (Each under a name of C's own: the real one may be none.)
        let mut c = format!("/* The names bound when a process starts (nixamura source-bind). */\nvoid *nxm_late[{}];\n", functions.len() + late.len());
        c.push_str("#define C(slot, name) \\\n\t__attribute__((naked)) void nxm_c##slot(void) __asm__(name); \\\n\tvoid nxm_c##slot(void) { __asm__(\"jmpq *%P0(%%rip)\" : : \"i\"(&nxm_late[slot])); }\n");
        c.push_str("#define D(slot, name, size, align) \\\n\tchar nxm_d##slot[size] __asm__(name) __attribute__((aligned(align)));\n");
        for (slot, function) in functions.iter().enumerate() {
            writeln!(c, "C({slot}, \"nxm_late.{slot}.{}\")", function.name).unwrap();
        }
        for (nth, object) in late.iter().enumerate() {
            let What::Object { size, align, .. } = object.what else { unreachable!() };
            writeln!(c, "D({}, \"{}\", {size}, {})", functions.len() + nth, binder.names.text[object.name as usize], 1u64 << align).unwrap();
        }
        write(format!("{dir}/late.c"), &c)?;
        write(format!("{dir}/path"), &format!("{}\n", binder.units[unit].path))?;
        let names: HashSet<&str> = functions.iter().map(|f| f.name.as_str()).collect();
        eprintln!(
            "source-bind: bound when a process starts: {} functions through {} pointers, {} objects",
            names.len(),
            functions.len(),
            late.len()
        );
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

#[cfg(test)]
mod tests {
    use super::*;

    fn unit(root: &std::path::Path, dir: &str, files: &[(&str, &str)]) -> String {
        let dir = root.join(dir);
        std::fs::create_dir_all(&dir).unwrap();
        for (file, text) in files {
            std::fs::write(dir.join(file), text).unwrap();
        }
        dir.to_str().unwrap().to_string()
    }

    /// Two programs use one library. The first has a getenv and a hook of
    /// its own, which the library and the C library then use; the second
    /// leaves both to the C library.
    #[test]
    fn a_library_named_off_the_runpath_is_the_loaded_one_of_that_name() {
        let root = std::env::temp_dir().join(format!("nixamura-bind-soname-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let libc = unit(&root, "libc", &[
            ("path", "libc\n"),
            ("defs", "__cxa_atexit N native\n__libc_start_main N native\n"),
            ("exports", "__cxa_atexit\n__libc_start_main\n"),
        ]);
        let dl = unit(&root, "dl", &[("path", "dl\n"), ("defs", "dlopen M func\n"), ("exports", "dlopen\n")]);
        let a = unit(&root, "a", &[("path", "/lib/liba.so\n"), ("soname", "liba.so.1\n"), ("defs", "a M func\n"), ("exports", "a\n")]);
        let b = unit(&root, "b", &[
            ("path", "/lib/libb.so\n"),
            ("needed", "=liba.so.1\n"),
            ("defs", "b M func\n"),
            ("exports", "b\n"),
            ("undef", "U a\n"),
        ]);
        let program = |dir: &str, needed: &str| {
            unit(&root, dir, &[
                ("path", &format!("/bin/{dir}\n")),
                ("entry", "nxm_e\n"),
                ("needed", needed),
                ("defs", "main M func\n"),
                ("exports", "main\n"),
                ("undef", "U b\n"),
            ])
        };
        let file = |name: &str, text: String| {
            let path = root.join(name);
            std::fs::write(&path, text).unwrap();
            path.to_str().unwrap().to_string()
        };
        let run = |name: &str, units: String| {
            let out = root.join(name).to_str().unwrap().to_string();
            let args: Vec<String> = ["--units", &file(&format!("{name}.units"), units), "--libc", &libc, "--dl", &dl, "--plugins", &file("plugins", String::new()), "--out", &out]
                .iter()
                .map(|s| s.to_string())
                .collect();
            main(&args).map(|_| out)
        };
        // A program that loads liba itself: libb's name for it is that file.
        let with = program("with", "/lib/liba.so\n/lib/libb.so\n");
        let out = run("out", format!("{a}\n{b}\n{with}\n")).unwrap();
        let maps: String = std::fs::read_dir(format!("{out}/v"))
            .unwrap()
            .map(|d| std::fs::read_to_string(d.unwrap().path().join("map")).unwrap_or_default())
            .collect();
        assert!(maps.lines().any(|l| l.starts_with("a nxu") && l.ends_with("_a")), "{maps}");
        // One that does not: the loader would fail, and so does the binder.
        let without = program("without", "/lib/libb.so\n");
        let error = run("out2", format!("{a}\n{b}\n{without}\n")).unwrap_err();
        assert!(error.contains("liba.so.1, which is not on its RUNPATH"), "{error}");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_name_that_binds_differently_in_two_programs_is_bound_when_a_process_starts() {
        let root = std::env::temp_dir().join(format!("nixamura-bind-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let libc = unit(&root, "libc", &[
            ("path", "libc\n"),
            ("defs", "__cxa_atexit N native\n__libc_start_main N native\ngetenv N native\nhook N native\n"),
            ("exports", "__cxa_atexit\n__libc_start_main\ngetenv\nhook\n"),
            ("preempt", "hook\n"),
            ("types", "__cxa_atexit F\n__libc_start_main F\ngetenv F\nhook O 8 3 10/libc\n"),
        ]);
        let dl = unit(&root, "dl", &[("path", "dl\n"), ("defs", "dlopen M func\n"), ("exports", "dlopen\n")]);
        let library = unit(&root, "a", &[
            ("path", "/lib/liba.so\n"),
            ("defs", "a M func\n"),
            ("exports", "a\n"),
            ("undef", "U getenv\nU hook\n"),
            ("types", "a F\n"),
        ]);
        let one = unit(&root, "one", &[
            ("path", "/bin/one\n"),
            ("entry", "nxm_e1\n"),
            ("needed", "/lib/liba.so\n"),
            ("defs", "getenv M func\nhook M glob\nmain M func\n"),
            ("exports", "getenv\nhook\nmain\n"),
            ("undef", "U a\n"),
            ("types", "getenv F\nhook O 8 4 20\nmain F\n"),
        ]);
        let two = unit(&root, "two", &[
            ("path", "/bin/two\n"),
            ("entry", "nxm_e2\n"),
            ("needed", "/lib/liba.so\n"),
            ("defs", "main M func\n"),
            ("exports", "main\n"),
            ("undef", "U a\n"),
            ("types", "main F\n"),
        ]);
        let file = |name: &str, text: String| {
            let path = root.join(name);
            std::fs::write(&path, text).unwrap();
            path.to_str().unwrap().to_string()
        };
        let out = root.join("out").to_str().unwrap().to_string();
        let args: Vec<String> = ["--units", &file("units", format!("{library}\n{one}\n{two}\n")), "--libc", &libc, "--dl", &dl, "--late", "1", "--plugins", &file("plugins", String::new()), "--out", &out]
            .iter()
            .map(|s| s.to_string())
            .collect();
        main(&args).unwrap();
        let read = |path: &str| std::fs::read_to_string(format!("{out}/{path}")).unwrap();
        // One copy of each file: the late file, the first program, the
        // library, the C library, the second program.
        assert_eq!(std::fs::read_dir(format!("{out}/v")).unwrap().count(), 5);
        let late = read("late/late.c");
        assert!(late.contains("C(0, \"nxm_late.0.getenv\")\n") && late.contains("D(1, \"hook\", 8, 16)\n"), "{late}");
        // The library takes both from the late file, the function by
        // the name of its pointer; the first program takes its own hook
        // from there too, and the C library's hook gives way for good.
        assert!(read("v/2/map").contains("getenv nxu0_nxm_late.0.getenv\n") && read("v/2/map").contains("hook nxu0_hook\n"));
        assert_eq!(read("v/1/undefine"), "glob hook\n");
        assert!(read("v/1/map").contains("getenv nxu1_getenv\n") && read("v/1/map").contains("hook nxu0_hook\n"));
        assert_eq!(read("v/3/undefine"), "native hook\n");
        // And each program says where they come from in it.
        let (first, second) = (read("p/0/program.h"), read("p/1/program.h"));
        assert!(first.contains("#define NXM_LATE nxu0_nxm_late\n"));
        assert!(first.contains("#define NXM_LATE_CODE C(0, \"nxu1_getenv\")\n"), "{first}");
        assert!(first.contains("#define NXM_LATE_DATA D(1, \"nxu0_hook\", \"nxu1_own.hook\", 8)\n"), "{first}");
        assert!(second.contains("#define NXM_LATE_CODE C(0, \"nxu3_getenv\")\n"), "{second}");
        assert!(second.contains("#define NXM_LATE_DATA D(1, \"nxu0_hook\", \"nxu3_own.hook\", 8)\n"), "{second}");
        std::fs::remove_dir_all(&root).unwrap();
    }
}
