// SPDX-License-Identifier: GPL-2.0
//! nixamura generator: closure facts -> residual source.
//!
//!   nixamura gen --facts F --store-paths P [--syscalls S] --out DIR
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
mod facts;
mod kconfig;
mod manifest;
mod rootfs;
#[cfg(test)]
mod tests;
mod unit;

use std::fs;
use std::path::Path;

use facts::{Facts, Syscalls, SCHEMA};
use unit::Service;

const USAGE: &str = "usage: nixamura gen --facts F --store-paths P [--syscalls S] --out DIR";

struct Args {
    /// facts JSON from nix/facts.nix
    facts: String,
    /// file listing the closure's store paths
    store_paths: String,
    /// call-site analysis from `nixamura analyze`
    syscalls: Option<String>,
    /// output directory
    out: String,
}

fn parse_args(args: &[String]) -> Result<Args, String> {
    let (mut facts, mut store_paths, mut syscalls, mut out) = (None, None, None, None);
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
        out: required(out, "--out")?,
    })
}

fn read(path: &str) -> Result<String, String> {
    fs::read_to_string(path).map_err(|error| format!("{path}: {error}"))
}

/// A JSON file as a `T`. An error names the field it is about.
fn read_json<T: serde::de::DeserializeOwned>(path: &str) -> Result<T, String> {
    let text = read(path)?;
    serde_path_to_error::deserialize(&mut serde_json::Deserializer::from_str(&text))
        .map_err(|error| format!("{path}: {error}"))
}

/// The facts file. Its schema is looked at first, so that a file of another
/// version is called that and not a file with a field missing.
fn read_facts(path: &str) -> Result<Facts, String> {
    let value: serde_json::Value = read_json(path)?;
    if value["schema"] != SCHEMA {
        return Err(format!("{path}: facts schema is {}, expected {SCHEMA:?}", value["schema"]));
    }
    serde_path_to_error::deserialize(value).map_err(|error| format!("{path}: {error}"))
}

/// `path` made absolute and tidied without looking at the filesystem: the
/// directory is written into initramfs.list.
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

    let facts = read_facts(&args.facts)?;
    // The facts file is in the closure of whatever built this, not in the
    // image.
    let facts_path = fs::canonicalize(&args.facts).map_err(|error| format!("{}: {error}", args.facts))?;
    let store_paths: Vec<String> = read(&args.store_paths)?
        .split_whitespace()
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
    let services: Result<Vec<Service>, String> =
        facts.services.iter().map(|fact| Service::new(fact, &facts.host_name)).collect();
    let services = unit::order_services(services?)?;

    let etc_files = rootfs::emit_etc(&facts, &services, &outdir)?;
    let (initramfs, stats) = rootfs::emit_initramfs_list(&services, &store_paths, &etc_files, &outdir, &facts)?;
    let syscalls: Option<Syscalls> = args.syscalls.as_deref().map(read_json).transpose()?;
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
        Some(syscalls) if !syscalls.open => syscalls.numbers.iter().map(|nr| format!("{nr}\n")).collect(),
        _ => "all\n".to_string(),
    };
    let manifest = manifest::emit_manifest(&facts, &services, &config_opts, &store_paths, &stats, syscalls);
    let manifest = serde_json::to_string_pretty(&manifest).map_err(|error| format!("manifest.json: {error}"))?;
    let outputs = [
        ("closure.c", closure_c::emit_closure_c(&facts, &services)),
        ("kernel.config", kconfig::emit_kernel_config(&config_opts)),
        ("initramfs.list", initramfs),
        ("syscalls.keep", keep),
        ("manifest.json", manifest + "\n"),
    ];
    for (name, content) in outputs {
        let path = format!("{outdir}/{name}");
        fs::write(&path, content).map_err(|error| format!("{path}: {error}"))?;
    }
    Ok(())
}
