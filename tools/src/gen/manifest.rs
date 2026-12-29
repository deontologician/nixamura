// SPDX-License-Identifier: GPL-2.0
//! manifest.json: every assumption the image relies on.

use serde::Serialize;
use serde_json::Value;

use super::facts::{Facts, Syscalls};
use super::kconfig::ConfigOption;
use super::rootfs::Stats;
use super::unit::Service;

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Manifest<'a> {
    schema: &'static str,
    closure: Closure<'a>,
    kernel_config: Vec<Reason>,
    system_calls: Option<Surface<'a>>,
    assumptions: Vec<Assumption>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Closure<'a> {
    host_name: &'a str,
    platform: &'a str,
    store_paths: Vec<&'a String>,
    files: u64,
    dirs: u64,
    symlinks: u64,
    bytes: u64,
}

#[derive(Serialize)]
struct Reason {
    option: String,
    value: String,
    reason: String,
}

/// What the call-site analysis found.
#[derive(Serialize)]
struct Surface<'a> {
    analysed_objects: Value,
    programs_reached: Value,
    call_sites_reached: Value,
    system_calls_kept: &'a [String],
    unresolved_sites: &'a [Value],
}

#[derive(Serialize)]
struct Assumption {
    id: String,
    class: &'static str,
    statement: String,
    source: String,
    guard: String,
}

/// Every assumption the image relies on, and how each is secured.
///
/// class "static":   derived from the closure; folded in unconditionally.
/// class "acknowledged": neither derived nor guarded; the author listed its
///                       id in nixamura.assume. These are the debts against
///                       the project's soundness rule.
pub fn emit_manifest<'a>(
    facts: &'a Facts,
    services: &[Service],
    config_opts: &[ConfigOption],
    store_paths: &'a [String],
    stats: &Stats,
    syscalls: Option<&'a Syscalls>,
) -> Manifest<'a> {
    let mut assumptions = Vec::new();
    let mut fixed = |ident: &str, statement: &str, source: &str, guard: &str| {
        assumptions.push(Assumption {
            id: ident.into(),
            class: "static",
            statement: statement.into(),
            source: source.into(),
            guard: guard.into(),
        });
    };

    let immutable = "none needed: the value lives in the read-only image";
    let names: Vec<&str> = services.iter().map(|s| s.name.as_str()).collect();
    let targets = facts.targets.join(", ");
    fixed(
        "service-set",
        &format!(
            "The system runs exactly these units, started in this order: {}. \
             Roots: {}; the rest are pulled in by Wants=, \
             Requires= or a target ({}).",
            names.join(", "),
            facts.roots.join(", "),
            if targets.is_empty() { "no targets" } else { &targets },
        ),
        "nixamura.services; systemd Wants=, Requires=, After=, Before=",
        immutable,
    );
    if !facts.allocated_ids.is_empty() {
        fixed(
            "ids/allocated",
            &format!(
                "Accounts without a static id get one at build time instead of at activation: {}.",
                facts.allocated_ids.join(", ")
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
    let net = &facts.network;
    let iface = &net.interface;
    fixed(
        "network/address",
        &format!(
            "{} has {}/{}, default route via {}.",
            iface.name, iface.address, iface.prefix_length, net.default_gateway,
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
    let mut surface = None;
    match syscalls {
        None => fixed(
            "kernel/syscall-surface",
            "No call-site analysis was run; the kernel keeps every system call.",
            "generator",
            "none needed",
        ),
        Some(syscalls) => {
            let stat = |key: &str| syscalls.stats.get(key).cloned().unwrap_or(Value::from(0));
            surface = Some(Surface {
                analysed_objects: stat("objects"),
                programs_reached: stat("executables_reached"),
                call_sites_reached: stat("sites_reached"),
                system_calls_kept: &syscalls.names,
                unresolved_sites: &syscalls.dynamic,
            });
            let trap = "kernel/nixamura/strict.c: a removed call is logged on the console \
                        and the caller is killed with SIGSYS";
            let models = match syscalls.stats.get("library_models") {
                Some(Value::Array(models)) => models.len(),
                Some(Value::Object(models)) => models.len(),
                _ => 0,
            };
            let modeled_sites = stat("modeled_sites").to_string();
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
            if syscalls.open {
                fixed(
                    "kernel/syscall-surface",
                    &format!(
                        "{} reachable call sites take their system call number \
                         from run-time input, so the kernel keeps every system call.",
                        syscalls.dynamic.len()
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
                        syscalls.names.len(),
                        stat("sites_reached"),
                        stat("objects_loaded"),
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
    // Vouched for by the author in nixamura.assume; the extractor refuses to
    // build while any of these is unacknowledged.
    for item in &facts.assumptions {
        assumptions.push(Assumption {
            id: item.id.clone(),
            class: "acknowledged",
            statement: item.statement.clone(),
            source: item.source.clone(),
            guard: item.guard.clone(),
        });
    }

    let mut store_paths: Vec<&String> = store_paths.iter().collect();
    store_paths.sort();
    Manifest {
        schema: "nixamura.manifest/v2",
        closure: Closure {
            host_name: &facts.host_name,
            platform: &facts.platform,
            store_paths,
            files: stats.files,
            dirs: stats.dirs,
            symlinks: stats.symlinks,
            bytes: stats.bytes,
        },
        kernel_config: config_opts
            .iter()
            .map(|opt| Reason {
                option: format!("CONFIG_{}", opt.option),
                value: opt.value.clone(),
                reason: opt.why.clone(),
            })
            .collect(),
        system_calls: surface,
        assumptions,
    }
}
