// SPDX-License-Identifier: GPL-2.0
//! nixamura generator: closure facts -> residual source.
//!
//!   nixamura gen --facts F --store-paths P [--syscalls S] [--special J] --out DIR
//!
//! Input is the facts file written by the configuration extractor
//! (nix/facts.nix) plus the list of store paths in the closure. Output is a
//! directory holding everything the kernel build needs that depends on the
//! closure:
//!
//!   closure.c          the residual init: the unit graph compiled to C
//!   kernel.config      Kconfig fragment derived from the facts
//!   initramfs.list     every file of the closure, for `nixamura mkcpio`
//!   syscalls.keep      the system call numbers the kernel keeps, or "all"
//!   etc/               the few /etc files generated from the facts
//!   credentials/       the credentials units set literally
//!   manifest.json      every assumption the image relies on
//!
//! Nothing here interprets units at run time. The generator plays the part of
//! the init system once, at build time, and writes down what would have happened.

mod closure_c;
pub mod json;
mod kconfig;
mod manifest;
pub mod py;
mod rootfs;
#[cfg(test)]
mod tests;
mod unit;

use std::fs;
use std::path::Path;

use json::Json;
use unit::Service;

const SCHEMA: &str = "nixamura.closure/v2";

const USAGE: &str = "usage: nixamura gen --facts F --store-paths P [--syscalls S] [--special J] --out DIR";

struct Args {
    /// facts JSON from nix/facts.nix
    facts: String,
    /// file listing the closure's store paths
    store_paths: String,
    /// call-site analysis from `nixamura analyze`
    syscalls: Option<String>,
    /// level-1 report from `nixamura specialize`
    special: Option<String>,
    /// output directory
    out: String,
}

fn parse_args(args: &[String]) -> Result<Args, String> {
    let (mut facts, mut store_paths, mut syscalls, mut special, mut out) = (None, None, None, None, None);
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        let (name, inline) = match arg.split_once('=') {
            Some((name, value)) => (name, Some(value.to_string())),
            None => (arg.as_str(), None),
        };
        let slot = match name {
            "--facts" => &mut facts,
            "--store-paths" => &mut store_paths,
            "--syscalls" => &mut syscalls,
            "--special" => &mut special,
            "--out" => &mut out,
            _ => return Err(format!("unrecognized argument {arg}\n{USAGE}")),
        };
        let value = inline.or_else(|| args.next().cloned());
        *slot = Some(value.ok_or_else(|| format!("{name} needs a value\n{USAGE}"))?);
    }
    let required = |value: Option<String>, name: &str| value.ok_or_else(|| format!("{name} is required\n{USAGE}"));
    Ok(Args {
        facts: required(facts, "--facts")?,
        store_paths: required(store_paths, "--store-paths")?,
        // An empty --syscalls is no analysis, so a caller can pass it always.
        syscalls: syscalls.filter(|path| !path.is_empty()),
        special: special.filter(|path| !path.is_empty()),
        out: required(out, "--out")?,
    })
}

fn read(path: &str) -> Result<String, String> {
    fs::read_to_string(path).map_err(|error| format!("{path}: {error}"))
}

fn read_json(path: &str) -> Result<Json, String> {
    json::parse(&read(path)?).map_err(|error| format!("{path}: {error}"))
}

/// `path` made absolute and tidied without looking at the filesystem, like
/// Python's os.path.abspath: the directory is written into initramfs.list.
fn absolute(path: &str) -> Result<String, String> {
    let joined = if path.starts_with('/') {
        path.to_string()
    } else {
        let cwd = std::env::current_dir().map_err(|error| format!("current directory: {error}"))?;
        format!("{}/{path}", cwd.to_str().ok_or("current directory is not UTF-8")?)
    };
    let mut parts: Vec<&str> = Vec::new();
    for part in joined.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            name => parts.push(name),
        }
    }
    // POSIX keeps exactly two leading slashes distinct from one.
    let root = if joined.starts_with("//") && !joined.starts_with("///") { "//" } else { "/" };
    Ok(format!("{root}{}", parts.join("/")))
}

/// Whether a store path is a prebuilt bootstrap compiler.
fn is_bootstrap(path: &str) -> bool {
    path.contains("-bootstrap-")
        || path.ends_with("-bootstrap")
        || ["-ghc-binary-", "-rustc-bootstrap-", "-cargo-bootstrap-"].iter().any(|marker| path.contains(marker))
}

pub fn main(args: &[String]) -> Result<(), String> {
    let args = parse_args(args)?;

    let facts = read_json(&args.facts)?;
    if facts.get("schema").and_then(Json::as_str) != Some(SCHEMA) {
        let found = facts.get("schema").map(py::value_repr).unwrap_or("None".into());
        return Err(format!("facts schema is {found}, expected {}", py::repr(SCHEMA)));
    }
    // The facts file is in the closure of whatever built this, not in the
    // image.
    let facts_path = fs::canonicalize(&args.facts).map_err(|error| format!("{}: {error}", args.facts))?;
    let store_paths: Vec<String> = py::split(&read(&args.store_paths)?)
        .filter(|path| fs::canonicalize(Path::new(path)).ok().as_ref() != Some(&facts_path))
        .map(String::from)
        .collect();

    // The source-only rule lets bootstrap compilers through as build tools.
    // None may end up in the image.
    if let Some(path) = store_paths.iter().find(|path| is_bootstrap(path)) {
        return Err(format!("a prebuilt bootstrap compiler is in the closure: {path}"));
    }

    let outdir = absolute(&args.out)?;
    fs::create_dir_all(&outdir).map_err(|error| format!("{outdir}: {error}"))?;
    let host = py::to_str(facts.at("hostName")?);
    let mut services = Vec::new();
    for fact in facts.at("services")?.items() {
        services.push(Service::new(fact, &host)?);
    }
    let services = unit::order_services(services)?;

    let etc_files = rootfs::emit_etc(&facts, &services, &outdir)?;
    let directories = facts.get("directories").map(Json::items).unwrap_or_default();
    let (initramfs, stats) =
        rootfs::emit_initramfs_list(
            &services,
            &store_paths,
            &etc_files,
            &outdir,
            facts.get("links"),
            directories,
            facts.get("volumes").map(Json::items).unwrap_or_default(),
        )?;
    let syscalls = args.syscalls.as_deref().map(read_json).transpose()?;
    let syscalls = syscalls.as_ref();
    // Programs that carry the bitcode of their link, which the projection
    // turns into modules for the kernel's link.
    let mut bitcode_programs = 0usize;
    for sp in &store_paths {
        crate::programs::walk(std::path::Path::new(sp), &mut |p| {
            let executable = std::fs::symlink_metadata(p)
                .map(|m| m.is_file() && std::os::unix::fs::PermissionsExt::mode(&m.permissions()) & 0o111 != 0)
                .unwrap_or(false);
            if executable && crate::programs::stock(p) == Some(true) {
                bitcode_programs += 1;
            }
        });
    }
    let config_opts = kconfig::kernel_config(&facts, &services, syscalls, bitcode_programs)?;
    let keep = match syscalls {
        Some(syscalls) if !py::truthy(syscalls.at("open")?) => {
            syscalls.at("numbers")?.items().iter().map(|nr| py::to_str(nr) + "\n").collect()
        }
        _ => "all\n".to_string(),
    };
    let special = args.special.as_deref().map(read_json).transpose()?;
    let manifest =
        manifest::emit_manifest(&facts, &services, &config_opts, &store_paths, &stats, syscalls, special.as_ref())?;
    let outputs = [
        ("closure.c", closure_c::emit_closure_c(&facts, &services)?),
        ("kernel.config", kconfig::emit_kernel_config(&config_opts)),
        ("initramfs.list", initramfs),
        ("syscalls.keep", keep),
        ("manifest.json", json::dumps(&manifest) + "\n"),
    ];
    for (name, content) in outputs {
        let path = format!("{outdir}/{name}");
        fs::write(&path, content).map_err(|error| format!("{path}: {error}"))?;
    }
    Ok(())
}
