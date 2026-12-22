//! mix: run a program's bitcode on the inputs known at build time and emit
//! what is left.
//!
//!   mix IN.bc -o OUT.bc [--entry main] [--stats] -- ARGV0 ARG1 ...
//!
//! The entry function is evaluated with the given argument vector. Memory
//! is modelled byte by byte; an instruction whose inputs are all known is
//! computed here, any other is emitted into a trace. Where evaluation has
//! to give up (a branch on a value only known when the program runs), the
//! trace writes the known memory out and jumps into the original code.
//! The entry function keeps its original body behind a guard that compares
//! the real argument vector with the one given here.

mod eval;
mod ir;

use std::ffi::CString;

fn main() {
    let mut args = std::env::args().skip(1);
    let mut input = None;
    let mut output = None;
    let mut entry = "main".to_string();
    let mut stats = false;
    let mut argv: Vec<Vec<u8>> = Vec::new();
    while let Some(a) = args.next() {
        match a.as_str() {
            "-o" => output = args.next(),
            "--entry" => entry = args.next().expect("--entry NAME"),
            "--stats" => stats = true,
            "--" => {
                argv = args.by_ref().map(|s| s.into_bytes()).collect();
            }
            _ if input.is_none() => input = Some(a),
            _ => die(&format!("unexpected argument: {a}")),
        }
    }
    let input = input.unwrap_or_else(|| die("usage: mix IN.bc -o OUT.bc -- ARGV..."));
    let output = output.unwrap_or_else(|| die("no output given (-o)"));
    if argv.is_empty() {
        die("no argument vector given (after --)");
    }
    unsafe {
        let m = ir::read_module(&input);
        let report = eval::specialize(m, &entry, &argv);
        if stats {
            eprint!("{report}");
        }
        ir::verify(m);
        let out = CString::new(output).unwrap();
        if llvm_sys::bit_writer::LLVMWriteBitcodeToFile(m, out.as_ptr()) != 0 {
            die("cannot write the output");
        }
    }
}

pub fn die(msg: &str) -> ! {
    eprintln!("mix: {msg}");
    std::process::exit(1)
}
