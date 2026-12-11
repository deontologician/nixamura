// SPDX-License-Identifier: GPL-2.0
//! manifest.json: every assumption the image relies on.

use super::json::Json;
use super::kconfig::ConfigOption;
use super::py;
use super::rootfs::Stats;
use super::unit::Service;

/// The strings of a list in the facts, for joining into a sentence.
fn strings(value: Option<&Json>) -> Vec<String> {
    value.map(Json::items).unwrap_or_default().iter().map(py::to_str).collect()
}

fn count(value: u64) -> Json {
    Json::Int(value.into())
}

/// `len()` of a list in the analysis.
fn len(value: &Json) -> usize {
    match value {
        Json::Object(pairs) => pairs.len(),
        other => other.items().len(),
    }
}

/// Every assumption the image relies on, and how each is secured.
///
/// class "static":   derived from the closure; folded in unconditionally.
/// class "acknowledged": neither derived nor guarded; the author listed its
///                       id in nixamura.assume. These are the debts against
///                       the project's soundness rule.
pub fn emit_manifest(
    facts: &Json,
    services: &[Service],
    config_opts: &[ConfigOption],
    store_paths: &[String],
    stats: &Stats,
    syscalls: Option<&Json>,
    special: Option<&Json>,
) -> Result<Json, String> {
    let mut assumptions = Vec::new();
    let mut add = |ident: Json, class: &str, statement: Json, source: Json, guard: Json| {
        assumptions.push(Json::object([
            ("id", ident),
            ("class", Json::str(class)),
            ("statement", statement),
            ("source", source),
            ("guard", guard),
        ]));
    };
    let mut fixed = |ident: &str, statement: &str, source: &str, guard: &str| {
        add(Json::str(ident), "static", Json::str(statement), Json::str(source), Json::str(guard));
    };

    let immutable = "none needed: the value lives in the read-only image";
    let names: Vec<&str> = services.iter().map(|s| s.name.as_str()).collect();
    let targets = strings(facts.get("targets")).join(", ");
    fixed(
        "service-set",
        &format!(
            "The system runs exactly these units, started in this order: {}. \
             Roots: {}; the rest are pulled in by Wants=, \
             Requires= or a target ({}).",
            names.join(", "),
            strings(facts.get("roots")).join(", "),
            if targets.is_empty() { "no targets" } else { &targets },
        ),
        "nixamura.services; systemd Wants=, Requires=, After=, Before=",
        immutable,
    );
    if facts.get("allocatedIds").is_some_and(py::truthy) {
        fixed(
            "ids/allocated",
            &format!(
                "Accounts without a static id get one at build time instead of at activation: {}.",
                strings(facts.get("allocatedIds")).join(", ")
            ),
            "users.users; users.groups",
            "none needed: ids are only visible through the generated /etc/passwd and /etc/group",
        );
    }
    for svc in services {
        let commands: Vec<String> = svc.commands().map(|command| command.argv.join(" ")).collect();
        let commands = commands.join("; ");
        fixed(
            &format!("service/{}/exec", svc.name),
            &format!(
                "{} (Type={}) runs {} as uid {}, gid {}, umask {:04o}, restart={}.",
                svc.name,
                svc.kind,
                if commands.is_empty() { "nothing" } else { &commands },
                svc.uid,
                svc.gid,
                svc.umask,
                svc.restart,
            ),
            &format!("systemd.services.{}.serviceConfig; users.users.{}", svc.name, svc.user.name),
            immutable,
        );
    }
    let net = facts.at("network")?;
    let iface = net.at("interface")?;
    fixed(
        "network/address",
        &format!(
            "{} has {}/{}, default route via {}.",
            py::to_str(iface.at("name")?),
            py::to_str(iface.at("address")?),
            py::to_str(iface.at("prefixLength")?),
            py::to_str(net.at("defaultGateway")?),
        ),
        "networking.interfaces; networking.defaultGateway",
        immutable,
    );
    fixed(
        "kernel/config",
        &format!(
            "The kernel is built from allnoconfig plus {} options; \
             each records the fact that requires it (see kernel.config).",
            config_opts.len()
        ),
        "generator",
        "a missing feature fails loudly: ENOSYS or a boot failure",
    );
    let mut surface = Json::Null;
    match syscalls {
        None => fixed(
            "kernel/syscall-surface",
            "No call-site analysis was run; the kernel keeps every system call.",
            "generator",
            "none needed",
        ),
        Some(syscalls) => {
            let st = syscalls.at("stats")?;
            let stat = |key: &str| st.get(key).cloned().unwrap_or(Json::Int(0));
            let names = syscalls.at("names")?;
            let dynamic = syscalls.at("dynamic")?;
            surface = Json::object([
                ("analysed_objects", stat("objects")),
                ("programs_reached", stat("executables_reached")),
                ("call_sites_reached", stat("sites_reached")),
                ("system_calls_kept", names.clone()),
                ("unresolved_sites", dynamic.clone()),
            ]);
            let trap = "kernel/nixamura/strict.c: a removed call is logged on the console \
                        and the caller is killed with SIGSYS";
            let models = st.get("library_models").map(len).unwrap_or(0);
            let modeled_sites = py::to_str(&stat("modeled_sites"));
            if models > 0 || modeled_sites != "0" {
                fixed(
                    "kernel/syscall-surface/models",
                    &format!(
                        "Some call sites take their number from a place the analysis cannot follow \
                         by reading code, and are covered by what is known of the library instead: \
                         {modeled_sites} sites in glibc's setxid broadcast and Go's all-threads \
                         replay (both repeat a call another site made in view), and {models} \
                         libraries that call syscall() through a private table of function \
                         pointers (libcap). These are statements about those libraries, not \
                         derived from the closure.",
                    ),
                    "tools/src/analyze.rs (MODELS, GO_REPLAY); tools/src/callsites.rs (RELAY_MODELS)",
                    trap,
                );
            }
            if py::truthy(syscalls.at("open")?) {
                fixed(
                    "kernel/syscall-surface",
                    &format!(
                        "{} reachable call sites take their system call number \
                         from run-time input, so the kernel keeps every system call.",
                        len(dynamic)
                    ),
                    "call-site extractor (tools/src/callsites.rs)",
                    "none needed",
                );
            } else {
                fixed(
                    "kernel/syscall-surface",
                    &format!(
                        "The closure's programs can make {} distinct system calls, \
                         found at {} call sites in {} \
                         loaded objects. Every other system call is removed from the kernel, with the \
                         code only it reached.",
                        len(names),
                        py::to_str(&stat("sites_reached")),
                        py::to_str(&stat("objects_loaded")),
                    ),
                    "call-site extractor (tools/src/callsites.rs)",
                    trap,
                );
                fixed(
                    "syscalls/reachable-programs",
                    "A file is run or loaded only if something that runs mentions it: by store \
                     path, by command name in a script, by DT_NEEDED, or, for a shared object \
                     nothing links against, by its store path together with a directory of \
                     plugins or its own file name. Interpreter library sources are not read \
                     for command names.",
                    "closure analysis (tools/src/analyze.rs)",
                    trap,
                );
                fixed(
                    "syscalls/visible-code",
                    "Code is entered only where the analysis can see: program entry points, \
                     direct calls and jumps, exported functions another object imports, and \
                     functions whose address is stored or computed. No program issues system \
                     calls from code it generates at run time, and dlsym is applied only to \
                     plugins.",
                    "call-site extractor (tools/src/callsites.rs)",
                    trap,
                );
                fixed(
                    "syscalls/c-calling-convention",
                    "C objects preserve the callee-saved registers across calls and do not \
                     write another function's stack frame unless given its address.",
                    "call-site extractor (tools/src/callsites.rs)",
                    trap,
                );
            }
        }
    }
    fixed(
        "store/sealed",
        "Nothing under /nix/store is created, removed, renamed or written after boot.",
        "the closure is the image's whole store",
        "enforced: PID 1 marks every inode under /nix immutable before the first unit starts \
         (kernel/nixamura/seal.c)",
    );
    if let Some(special) = special {
        let fixed_paths = special.get("fixed_paths").map(len).unwrap_or(0);
        if fixed_paths > 0 {
            fixed(
                "specialized-calls/fixed-paths",
                &format!(
                    "{fixed_paths} constant store paths that programs open read-only are resolved at \
                     build time: the open skips the path walk, or fails at once for a path that does \
                     not exist. {} bytes of those files are carried in the kernel and read from there. \
                     Every directory on such a path is searchable and the file readable by everyone.",
                    special.get("fixed_bytes_in_kernel").map(py::to_str).unwrap_or_else(|| "0".into()),
                ),
                "level-1 planner (tools/src/specialize.rs); store/sealed",
                "each open compares the path text, the caller's root and mount namespace, and the \
                 mount generation; the first use resolves the path the ordinary way and compares the \
                 file's bytes (kernel/nixamura/fixed.c). Any mismatch takes the ordinary path",
            );
        }
        let folds = special.get("folded_reads").map(len).unwrap_or(0);
        if folds > 0 {
            fixed(
                "specialized-calls/folded-reads",
                &format!(
                    "{folds} places where a program opens a constant store path, reads it once and \
                     closes it make no system call: the file's bytes are carried in the program and \
                     the read is a copy. Proven per function from its instructions: the descriptor \
                     reaches only that read and close. Not checked at run time, and different from \
                     an ordinary kernel in these ways: the open cannot fail for lack of descriptors; \
                     a read into an unwritable buffer faults where it would have returned EFAULT; the \
                     file's access time does not change; the descriptor is not in /proc/<pid>/fd.",
                ),
                "tools/src/callsites/fold.rs; store/sealed; no program in the closure can call \
                 mount, chroot or pivot_root, so the path names the same file in every process",
                "none at run time: the build refuses the rewrite unless its conditions hold",
            );
        }
        let recipes = special.get("entries_with_recipes").map(py::to_str).unwrap_or_else(|| "0".into());
        if recipes != "0" {
            fixed(
                "specialized-calls/descriptor-kinds",
                &format!(
                    "{recipes} kinds of call first try a recipe written for the kind of object a \
                     snapshot boot of the level-1 image saw their descriptor name (for example a TCP \
                     socket): the ordinary handler's work with its lookups through operation tables \
                     replaced by direct calls. The snapshot decides only where a recipe is tried.",
                ),
                "snapshot boot (kernel/nixamura/trace.c, tools/src/snapshot.rs); recipes in \
                 kernel/nixamura/recipes.c",
                "each recipe looks up the descriptor it is given and compares its file, socket and \
                 protocol operations with the ones it was written for; on a mismatch it has done \
                 nothing and the ordinary handler runs. Booting with nixamura.inject=1 makes every \
                 such guard miss",
            );
        }
        let n = |key: &str| special.get(key).map(py::to_str).unwrap_or_else(|| "0".into());
        fixed(
            "specialized-calls/arguments",
            &format!(
                "{} kinds of call (a system call together with its constant arguments) have \
                 their own kernel entry, compiled with the constants folded in. {} call sites \
                 load such an entry's number in place; {} more reach one through a private \
                 copy of a library wrapper.",
                special.get("entries").map(len).unwrap_or(0),
                n("in_place"),
                n("unwrapped"),
            ),
            "level-1 planner (tools/src/specialize.rs)",
            "each entry compares the registers with its constants; a mismatch runs the \
             ordinary handler and is counted (boot with nixamura.report=<seconds> to print the counts)",
        );
        fixed(
            "specialized-calls/wrapper-binding",
            "A call redirected to a copy of a library wrapper would have bound to that \
             library's wrapper: the name has one definition among the objects the closure \
             loads, at one address, the importing object binds at load time, and no reached \
             file names LD_PRELOAD, LD_AUDIT or LD_LIBRARY_PATH.",
            "level-1 planner (tools/src/specialize.rs)",
            "checked at build time for every redirected call; a call that fails a check keeps the ordinary wrapper",
        );
        fixed(
            "specialized-calls/no-unwinding",
            "Nothing unwinds the stack through a copied wrapper: the copies carry no unwind \
             tables. No loaded object uses pthread_cancel.",
            "level-1 planner (tools/src/specialize.rs)",
            "checked at build time: with a pthread_cancel user in the closure no wrapper is copied",
        );
    }
    // Vouched for by the author in nixamura.assume; the extractor refuses to
    // build while any of these is unacknowledged.
    for item in facts.at("assumptions")?.items() {
        add(
            item.at("id")?.clone(),
            "acknowledged",
            item.at("statement")?.clone(),
            item.at("source")?.clone(),
            item.at("guard")?.clone(),
        );
    }

    let mut sorted_paths: Vec<&String> = store_paths.iter().collect();
    sorted_paths.sort();
    let closure = Json::object([
        ("hostName", facts.at("hostName")?.clone()),
        ("platform", facts.at("platform")?.clone()),
        ("storePaths", Json::Array(sorted_paths.into_iter().map(Json::str).collect())),
        ("files", count(stats.files)),
        ("dirs", count(stats.dirs)),
        ("symlinks", count(stats.symlinks)),
        ("bytes", count(stats.bytes)),
    ]);
    let kernel_config = config_opts
        .iter()
        .map(|opt| {
            Json::object([
                ("option", Json::str(format!("CONFIG_{}", opt.option))),
                ("value", Json::str(&opt.value)),
                ("reason", Json::str(&opt.why)),
            ])
        })
        .collect();
    Ok(Json::object([
        ("schema", Json::str("nixamura.manifest/v2")),
        ("closure", closure),
        ("kernelConfig", Json::Array(kernel_config)),
        ("systemCalls", surface),
        ("specializedCalls", special.cloned().unwrap_or(Json::Null)),
        ("assumptions", Json::Array(assumptions)),
    ]))
}
