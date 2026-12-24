// SPDX-License-Identifier: GPL-2.0
//! nixamura's build-time tools, as one program with subcommands.
//!
//!   nixamura gen            facts -> residual init, kernel config, manifest
//!   nixamura mkcpio         pack the image's root filesystem
//!   nixamura syscall-table  list a kernel tree's system calls, or prune its table
//!   nixamura lto-keep       names the kernel's LTO link must keep visible
//!   nixamura callsites      system call sites of one ELF object
//!   nixamura analyze        system calls a whole closure can make
//!   nixamura specialize     levels 1 and 2: per-call-site kernel entries and rewritten programs
//!   nixamura snapshot       level 2: read what a snapshot boot recorded
//!   nixamura measure        per-entry cost, with and without specialization
//!   nixamura programs       find programs in source form and emit what links them in
//!   nixamura elf-names        give plain names to the symbols of machine code
//!   nixamura source-programs  list a source-form closure's programs
//!   nixamura source-closure   leave the build machine's store paths out of a source-form closure
//!   nixamura source-syscalls  which system calls projected programs can make
//!   nixamura ir-program     make a linked program module fit for the kernel's link
//!   nixamura probe          ask a running service one question (tests)
//!
//! Nothing here ends up in an image; the image holds the C these tools
//! generate and the programs they rewrite.

mod analyze;
mod callsites;
mod cpio;
mod elf;
mod gen;
mod ir_program;
mod lto_keep;
mod measure;
mod native_ifunc;
mod probe;
mod elf_names;
mod programs;
mod snapshot;
mod source_bind;
mod source_dlopen;
mod source_syscalls;
mod specialize;
mod syscall_table;

use std::process::ExitCode;

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let Some((command, rest)) = args.split_first() else {
        eprintln!("usage: nixamura <gen|mkcpio|syscall-table|lto-keep|callsites|analyze|specialize|snapshot|measure|probe|programs|elf-names|source-programs|source-closure|ir-program|ir-sites|source-syscalls|source-dlopen|source-bind> ...");
        return ExitCode::from(2);
    };
    let result = match command.as_str() {
        "gen" => gen::main(rest),
        "mkcpio" => cpio::main(rest),
        "syscall-table" => syscall_table::main(rest),
        "lto-keep" => lto_keep::main(rest),
        "callsites" => callsites::main(rest),
        "analyze" => analyze::main(rest),
        "specialize" => specialize::main(rest),
        "snapshot" => snapshot::main(rest),
        "measure" => measure::main(rest),
        "probe" => probe::main(rest),
        "programs" => programs::main(rest),
        "elf-names" => elf_names::main(rest),
        "source-programs" => programs::list_main(rest),
        "source-closure" => programs::closure_main(rest),
        "ir-program" => ir_program::main(rest),
        "ir-sites" => ir_program::sites_main(rest),
        "source-syscalls" => source_syscalls::main(rest),
        "source-dlopen" => source_dlopen::main(rest),
        "source-bind" => source_bind::main(rest),
        "native-ifunc" => native_ifunc::main(rest),
        "native-undefine" => native_ifunc::undefine_main(rest),
        other => Err(format!("unknown command '{other}'")),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(message) => {
            eprintln!("nixamura {command}: {message}");
            ExitCode::FAILURE
        }
    }
}
