//! mix: run a program's bitcode on the inputs known at build time and emit
//! what is left.
//!
//!   mix IN.bc -o OUT.bc [--entry NAME] [--env K=V]... [--no-env] [--stats] -- ARGV0 ARG1 ...
//!
//! The entry function (the C library's `_start_c` when the module has one,
//! else `main`) is evaluated with the given argument vector. With `--env`
//! or `--no-env` the environment is exactly the one given; otherwise it is
//! not known. Memory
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
    let mut entry = None;
    let mut env: Option<Vec<Vec<u8>>> = None;
    let mut stats = false;
    let mut facts: Vec<(u64, Option<u64>, i64)> = Vec::new();
    let mut argv: Vec<Vec<u8>> = Vec::new();
    while let Some(a) = args.next() {
        match a.as_str() {
            "-o" => output = args.next(),
            "--entry" => entry = args.next(),
            "--env" => env.get_or_insert_with(Vec::new).push(args.next().expect("--env K=V").into_bytes()),
            "--no-env" => {
                env.get_or_insert_with(Vec::new);
            }
            "--stats" => stats = true,
            "--sys" => {
                // NR=RESULT or NR:ARG=RESULT
                let a = args.next().unwrap_or_else(|| die("--sys NR[:ARG]=RESULT"));
                let parsed = (|| {
                    let (call, result) = a.split_once('=')?;
                    let (nr, arg) = match call.split_once(':') {
                        Some((nr, arg)) => (nr, Some(arg.parse::<u64>().ok()?)),
                        None => (call, None),
                    };
                    Some((nr.parse::<u64>().ok()?, arg, result.parse::<i64>().ok()?))
                })();
                facts.push(parsed.unwrap_or_else(|| die("--sys NR[:ARG]=RESULT")));
            }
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
    // Evaluation nests as deep as the program's calls and branches do.
    let work = std::thread::Builder::new().stack_size(2 << 30).spawn(move || unsafe {
        let m = ir::read_module(&input);
        let entry = entry.unwrap_or_else(|| {
            let start = llvm_sys::core::LLVMGetNamedFunction(m, c"_start_c".as_ptr());
            if !start.is_null() && llvm_sys::core::LLVMCountBasicBlocks(start) > 0 { "_start_c" } else { "main" }.to_string()
        });
        let report = eval::specialize(m, &entry, &argv, env.as_deref(), &facts);
        if stats {
            eprint!("{report}");
        }
        ir::verify(m);
        let out = CString::new(output).unwrap();
        if llvm_sys::bit_writer::LLVMWriteBitcodeToFile(m, out.as_ptr()) != 0 {
            die("cannot write the output");
        }
    });
    if work.expect("cannot start a thread").join().is_err() {
        std::process::exit(101);
    }
}

pub fn die(msg: &str) -> ! {
    eprintln!("mix: {msg}");
    std::process::exit(1)
}
