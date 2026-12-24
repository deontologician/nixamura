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
mod hold;
mod vfork;
mod ir;

use std::ffi::CString;

fn main() {
    let mut args = std::env::args().skip(1);
    let mut input = None;
    let mut output = None;
    let mut entry = None;
    let mut env: Option<Vec<Vec<u8>>> = None;
    let mut stats = false;
    let mut complete = false;
    let mut facts: Vec<(u64, Option<u64>, i64)> = Vec::new();
    let mut argv: Vec<Vec<u8>> = Vec::new();
    let mut files: Option<std::collections::HashSet<Vec<u8>>> = None;
    let mut execs_out: Option<String> = None;
    while let Some(a) = args.next() {
        match a.as_str() {
            "-o" => output = args.next(),
            "--entry" => entry = args.next(),
            "--env" => env.get_or_insert_with(Vec::new).push(args.next().expect("--env K=V").into_bytes()),
            "--no-env" => {
                env.get_or_insert_with(Vec::new);
            }
            "--stats" => stats = true,
            // Fail unless evaluation reached the program's own end with
            // no call that can start a program left as written.
            "--complete" => complete = true,
            // Run a command whose output the program reads from a pipe,
            // here and now, to know what it will read. Only where running
            // the program's commands is safe (a build sandbox).
            "--run-commands" => std::env::set_var("MIX_RUN_COMMANDS", "1"),
            // A program started with a known file, arguments and
            // environment is started from DIR instead, under a name made
            // of the three ("as" in the --execs list).
            // With --exec-dir: before such a program is started, the
            // function mix.exec.<name>(argv, envp) is called, which whoever
            // links the result defines: it enters the specialized program
            // in this process, or returns.
            "--exec-call" => std::env::set_var("MIX_EXEC_CALL", "1"),
            // From a fork to the wait for that child, SIGCHLD is held, so
            // that the child's end is noticed at the wait and not by a
            // handler before it (src/hold.c). A handler set for SIGCHLD
            // runs later than it otherwise would, never earlier.
            "--hold-sigchld" => std::env::set_var("MIX_HOLD_SIGCHLD", "1"),
            "--vfork" => std::env::set_var("MIX_VFORK", "1"),
            "--exec-dir" => std::env::set_var("MIX_EXEC_DIR", args.next().unwrap_or_else(|| die("--exec-dir DIR"))),
            // The files that exist, each by its absolute path: one, or a
            // list of them, one to a line. Any other absolute path is
            // then taken not to exist (checked where the program runs).
            "--file" => {
                files.get_or_insert_with(Default::default).insert(args.next().unwrap_or_else(|| die("--file PATH")).into_bytes());
            }
            "--files" => {
                let list = args.next().unwrap_or_else(|| die("--files LIST"));
                let text = std::fs::read(&list).unwrap_or_else(|_| die(&format!("cannot read {list}")));
                let set = files.get_or_insert_with(Default::default);
                for line in text.split(|c| *c == b'\n').filter(|l| !l.is_empty()) {
                    set.insert(line.to_vec());
                }
            }
            // A file that exists and whose content is what it is now on
            // this machine: reads of it are evaluated.
            "--sealed-file" => {
                // PATH, or PATH=LOCAL where the content is in another
                // file on this machine.
                let v = args.next().unwrap_or_else(|| die("--sealed-file PATH[=LOCAL]"));
                let (run, local) = v.split_once('=').unwrap_or((&v, &v));
                if std::fs::read(local).is_err() {
                    die(&format!("cannot read {local}"));
                }
                files.get_or_insert_with(Default::default).insert(run.as_bytes().to_vec());
                let all = match std::env::var("MIX_SEALED") {
                    Ok(a) => format!("{a}\n{v}"),
                    Err(_) => v,
                };
                std::env::set_var("MIX_SEALED", all);
            }
            "--execs" => execs_out = args.next(),
            // A resource limit the program is started with:
            // --rlimit RESOURCE=SOFT[:HARD], numbers or "inf".
            "--rlimit" => {
                let v = args.next().unwrap_or_else(|| die("--rlimit RESOURCE=SOFT[:HARD]"));
                let all = match std::env::var("MIX_RLIMITS") {
                    Ok(a) => format!("{a},{v}"),
                    Err(_) => v.clone(),
                };
                std::env::set_var("MIX_RLIMITS", all);
            }
            // What a system call that names PATH answers:
            // --path-result PATH=RESULT (a negative errno, or 0).
            "--path-result" => {
                let v = args.next().unwrap_or_else(|| die("--path-result PATH=RESULT"));
                let all = match std::env::var("MIX_PATH_RESULTS") {
                    Ok(a) => format!("{a}\n{v}"),
                    Err(_) => v.clone(),
                };
                std::env::set_var("MIX_PATH_RESULTS", all);
            }
            // The program is started with every signal at its default.
            "--signals-default" => std::env::set_var("MIX_SIGNALS_DEFAULT", "1"),
            // The working directory the program is started in.
            "--cwd" => std::env::set_var("MIX_CWD", args.next().unwrap_or_else(|| die("--cwd DIR"))),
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
            // What a call with two given arguments returns and writes
            // through its third: --sys-out NR:ARG1:ARG2=RESULT:HEX
            "--sys-out" => {
                let v = args.next().unwrap_or_else(|| die("--sys-out NR:ARG1:ARG2=RESULT:HEX"));
                let all = match std::env::var("MIX_SYS_OUT") {
                    Ok(a) => format!("{a},{v}"),
                    Err(_) => v.clone(),
                };
                std::env::set_var("MIX_SYS_OUT", all);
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
        let (report, execs) = eval::specialize(m, &entry, &argv, env.as_deref(), &facts, files.as_ref());
        if let Some(path) = &execs_out {
            // One line to a call: where it stands, the file, then the
            // argument vector and the environment as JSON arrays.
            let quote = |b: &[u8]| {
                let mut s = String::from("\"");
                for &c in b {
                    match c {
                        b'"' => s.push_str("\\\""),
                        b'\\' => s.push_str("\\\\"),
                        0x20..=0x7e => s.push(c as char),
                        _ => s.push_str(&format!("\\u{:04x}", c)),
                    }
                }
                s.push('"');
                s
            };
            let list = |v: &Option<Vec<Vec<u8>>>| match v {
                Some(v) => format!("[{}]", v.iter().map(|x| quote(x)).collect::<Vec<_>>().join(",")),
                None => "null".to_string(),
            };
            let mut text = String::new();
            for e in &execs {
                text.push_str(&format!(
                    "{{\"path\":{},\"as\":{},\"exists\":{},\"under_branches\":{},\"argv\":{},\"env\":{}}}\n",
                    quote(&e.path),
                    e.started_as.as_ref().map_or("null".to_string(), |a| quote(a)),
                    e.exists.map_or("null".to_string(), |b| b.to_string()),
                    e.under,
                    list(&e.argv),
                    list(&e.envp)
                ));
            }
            if std::fs::write(path, text).is_err() {
                die("cannot write the list of programs started");
            }
        }
        if stats {
            eprint!("{report}");
        }
        if complete && report.contains("mix: incomplete: ") {
            if !stats {
                for line in report.lines().filter(|l| l.starts_with("mix: incomplete: ")) {
                    eprintln!("{line}");
                }
            }
            std::process::exit(3);
        }
        if std::env::var("MIX_HOLD_SIGCHLD").is_ok() {
            hold::link(m);
            if std::env::var("MIX_VFORK").is_ok() {
                vfork::link(m);
            }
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
