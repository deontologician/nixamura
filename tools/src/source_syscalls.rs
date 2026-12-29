//! Which system calls a projected program can make.
//!
//!   nixamura source-syscalls ir < module.ll        numbers, one a line
//!   nixamura source-syscalls native < objdump -d   the same for machine code
//!   nixamura source-syscalls image --projected <dir> --table <tsv> --out <json>
//!
//! A program of the source-form package set reaches the kernel in two ways.
//! Its module calls `nxm_sys()` (nixamura ir-program turned the C library's
//! inline `syscall` instructions into those calls), nearly always with a
//! constant number once the few functions that pass a number through are
//! taken into account. Its native object, hand-written assembly, executes
//! `syscall` after loading the number into the accumulator. Both are read
//! here. What cannot be read (a number computed at run time) makes the
//! answer "open", with the place, and an image with one open program keeps
//! every system call.
//!
//! This is the analysis `nixamura analyze` does on machine code, on a form
//! where it is nearly exact: the module has already lost everything the
//! program cannot reach.

use std::collections::{BTreeSet, HashMap, HashSet};

use crate::ir::{self, Module};
use std::io::Read;

/// Functions of the C library that make a system call whose number another
/// function handed them through memory, where reading the code does not
/// follow it: musl's `do_setxid` runs on every thread what `__setxid` was
/// called with. (relay, the function whose first argument is the number.)
/// A statement about that library, like the models in analyze.rs.
const RELAYS: [(&str, &str); 1] = [("do_setxid", "__setxid")];

/// A function's name as its library wrote it. The image holds several
/// copies of a library, each under its own prefix, and where two copies'
/// local functions meet in one module the linker numbers the later ones
/// (`do_setxid.18761`). Callers match on the end of this.
fn written(name: &str) -> &str {
    match name.rsplit_once('.') {
        Some((base, digits)) if !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()) => base,
        _ => name,
    }
}

#[derive(Default, Debug, PartialEq)]
pub struct Reach {
    pub numbers: BTreeSet<u64>,
    pub open: Vec<String>,
}

/// The numbers a program's modules can ask the kernel for. The modules
/// are read one at a time and each one's text is let go: what is asked of
/// them is asked of all together (ir::reach), since a function of one
/// module passes a number on for the callers in another.
#[derive(Default)]
pub struct Reader {
    modules: Vec<Module>,
    reach: Reach,
}

impl Reader {
    pub fn add(&mut self, ir: &str) {
        if !ir.contains("@nxm_sys(") && ir.contains("asm sideeffect \"syscall\"") {
            self.reach.open.push("the module still has inline syscall instructions".to_string());
        }
        // Assembly that was not the plain instruction and so stayed: the
        // number is read where the text itself loads it, as in a native
        // object.
        for line in ir.lines() {
            let Some(at) = line.find(" asm ") else { continue };
            let Some(text) = line[at..].split('"').nth(1) else { continue };
            let statements: Vec<&str> =
                text.split("\\0A").flat_map(|l| l.split(';')).map(|l| l.trim_start_matches("\\09").trim()).collect();
            for (i, statement) in statements.iter().enumerate() {
                if *statement != "syscall" {
                    continue;
                }
                let number = statements[..i].iter().rev().find_map(|earlier| {
                    let rest = earlier.strip_prefix("mov")?.trim_start_matches(['l', 'q']).trim_start();
                    let (value, register) = rest.split_once(',')?;
                    matches!(register.trim(), "%rax" | "%eax").then_some(())?;
                    value.trim().strip_prefix("$$")?.parse::<u64>().ok()
                });
                match number {
                    Some(number) => {
                        self.reach.numbers.insert(number);
                    }
                    None => self.reach.open.push("inline assembly makes a system call with a number it does not load itself".to_string()),
                }
            }
        }
        self.modules.push(Module::parse(ir));
    }

    pub fn finish(self) -> Reach {
        let Reader { modules, mut reach } = self;
        let all: Vec<&Module> = modules.iter().collect();
        let found = ir::reach(&all, "nxm_sys", 0);
        let calls = || all.iter().flat_map(|m| m.functions.iter().flat_map(move |(name, f)| f.calls.iter().map(move |c| (*m, name, c))));
        // A call site's own entry carries the number in its name.
        for (module, _, call) in calls() {
            if let Some((number, _)) = crate::ir_program::parse_site(&module.resolve(&call.callee)) {
                reach.numbers.insert(number);
            }
        }
        let mut arrivals: Vec<(&str, &str, Option<&str>)> =
            found.arrivals.iter().map(|a| (a.caller.as_str(), a.callee.as_str(), a.arg.as_deref())).collect();
        // A relay makes the call some other function was given the number
        // for: the number is the first argument of each call of that one.
        let relay = |caller: &str| RELAYS.iter().find(|(relay, _)| written(caller).ends_with(relay)).map(|(_, source)| *source);
        let constant = |arg: &Option<&str>| arg.and_then(|a| a.parse::<u64>().ok());
        let relayed: BTreeSet<&str> =
            arrivals.iter().filter(|(_, _, arg)| constant(arg).is_none()).filter_map(|(caller, _, _)| relay(caller)).collect();
        arrivals.retain(|(caller, _, _)| relay(caller).is_none());
        for (module, name, call) in calls() {
            if relayed.iter().any(|source| written(&module.resolve(&call.callee)).ends_with(source)) {
                arrivals.push((name.as_str(), call.callee.as_str(), call.args.first().map(String::as_str)));
            }
        }
        for (caller, callee, arg) in arrivals {
            match constant(&arg) {
                Some(number) => {
                    reach.numbers.insert(number);
                }
                None => reach.open.push(format!("{caller} passes a number computed at run time to {callee}")),
            }
        }
        // A function that passes a number on can be called with any number
        // once its address is taken.
        for name in &found.escaped {
            reach.open.push(format!("the address of {name}, which passes a system call number on, is taken"));
        }
        if all.iter().all(|m| m.functions.is_empty()) {
            reach.open.push("the module still has inline syscall instructions".to_string());
        }
        reach.open.sort();
        reach.open.dedup();
        reach
    }
}

pub fn from_ir(ir: &str) -> Reach {
    let mut reader = Reader::default();
    reader.add(ir);
    reader.finish()
}

/// `llvm-objdump -d --no-show-raw-insn` output, AT&T syntax. The number is
/// followed in a straight line only, through constants loaded into a
/// register and copies between registers (GCC loads a number once and
/// copies it before each of several calls): a label, a jump target or an
/// instruction that is not one of a few plain ones forgets everything.
pub fn from_objdump(text: &str) -> Reach {
    fn address(word: &str) -> Option<u64> {
        u64::from_str_radix(word.trim().trim_end_matches(':'), 16).ok()
    }
    let mut targets: HashSet<u64> = HashSet::new();
    for line in text.lines() {
        let mut fields = line.trim().split('\t');
        let (Some(_), Some(mnemonic), Some(operands)) = (fields.next(), fields.next(), fields.next()) else { continue };
        if mnemonic.starts_with('j') || mnemonic.starts_with("loop") {
            if let Some(target) = operands.split_whitespace().next().and_then(|w| u64::from_str_radix(w.trim_start_matches("0x"), 16).ok()) {
                targets.insert(target);
            }
        }
    }
    // The general registers by number, whatever width an operand names.
    fn register(word: &str) -> Option<(usize, bool)> {
        const NAMES: [[&str; 5]; 16] = [
            ["rax", "eax", "ax", "al", "ah"],
            ["rcx", "ecx", "cx", "cl", "ch"],
            ["rdx", "edx", "dx", "dl", "dh"],
            ["rbx", "ebx", "bx", "bl", "bh"],
            ["rsp", "esp", "sp", "spl", ""],
            ["rbp", "ebp", "bp", "bpl", ""],
            ["rsi", "esi", "si", "sil", ""],
            ["rdi", "edi", "di", "dil", ""],
            ["r8", "r8d", "r8w", "r8b", ""],
            ["r9", "r9d", "r9w", "r9b", ""],
            ["r10", "r10d", "r10w", "r10b", ""],
            ["r11", "r11d", "r11w", "r11b", ""],
            ["r12", "r12d", "r12w", "r12b", ""],
            ["r13", "r13d", "r13w", "r13b", ""],
            ["r14", "r14d", "r14w", "r14b", ""],
            ["r15", "r15d", "r15w", "r15b", ""],
        ];
        let name = word.strip_prefix('%')?;
        NAMES.iter().enumerate().find_map(|(n, family)| {
            family.iter().position(|f| !f.is_empty() && *f == name).map(|width| (n, width < 2))
        })
    }
    // Instructions that write no general register but the one their last
    // operand names (or none). Anything else forgets every register: one
    // that is not listed may write several, or ones it does not name.
    let plain = |mnemonic: &str| -> bool {
        let m = mnemonic.trim_end_matches(['b', 'w', 'l', 'q']);
        ["mov", "movz", "movs", "movab", "lea", "add", "sub", "and", "or", "xor", "adc", "sbb", "inc", "dec", "neg", "not", "shl", "shr", "sar", "sal", "rol", "ror", "bswap", "endbr64", "nop", "bt", "cmp", "test", "push"]
            .contains(&m)
            || ["movzb", "movzw", "movsb", "movsw", "movsl", "cmov", "set", "nop"].iter().any(|p| mnemonic.starts_with(p))
            || (mnemonic.starts_with('j') && mnemonic != "jmp" && mnemonic != "jmpq")
    };
    let reads_only = |mnemonic: &str| -> bool {
        let m = mnemonic.trim_end_matches(['b', 'w', 'l', 'q']);
        ["cmp", "test", "push", "bt", "nop", "endbr64"].contains(&m) || mnemonic.starts_with('j') || mnemonic.starts_with("nop")
    };
    let mut reach = Reach::default();
    let mut symbol = String::new();
    // What each register holds, where that is a constant on every way to
    // this instruction that the straight line above it shows.
    let mut value: [Option<u64>; 16] = [None; 16];
    for line in text.lines() {
        if let Some(name) = line.strip_suffix(">:").and_then(|l| l.split_once(" <")).map(|(_, n)| n) {
            symbol = name.to_string();
            value = [None; 16];
            continue;
        }
        let mut fields = line.trim().split('\t');
        let (Some(at), Some(mnemonic)) = (fields.next(), fields.next()) else { continue };
        let Some(at) = address(at) else { continue };
        let operands = fields.next().unwrap_or("").split('#').next().unwrap_or("").trim();
        if targets.contains(&at) {
            value = [None; 16];
        }
        if mnemonic == "syscall" {
            match value[0] {
                Some(number) => {
                    reach.numbers.insert(number);
                }
                None => reach.open.push(format!("{symbol}: a syscall instruction whose number is not a constant")),
            }
            // The kernel returns in the accumulator; the instruction itself
            // uses %rcx and %r11.
            value[0] = None;
            value[1] = None;
            value[11] = None;
            continue;
        }
        let parts: Vec<&str> = operands.split(',').map(str::trim).collect();
        let immediate = |word: &str| -> Option<u64> {
            let digits = word.strip_prefix('$')?;
            match digits.strip_prefix("0x") {
                Some(hex) => u64::from_str_radix(hex, 16).ok(),
                None => digits.parse().ok(),
            }
        };
        // String instructions share the names of moves; their operands
        // name the segment.
        if !plain(mnemonic) || operands.contains("%es:") || operands.contains("%ds:") {
            value = [None; 16];
            continue;
        }
        if reads_only(mnemonic) {
            continue;
        }
        let Some(&last) = parts.last() else { continue };
        let Some((to, whole)) = register(last) else { continue };
        let is_mov = ["mov", "movl", "movq", "movabsq"].contains(&mnemonic);
        if is_mov && parts.len() == 2 && whole {
            value[to] = match register(parts[0]) {
                Some((from, true)) => value[from],
                Some(_) => None,
                None => immediate(parts[0]),
            };
        } else if mnemonic.starts_with("mov") && parts.len() == 2 && last == "%al" {
            value[0] = match (value[0], immediate(parts[0])) {
                (Some(old), Some(low)) => Some((old & !0xff) | (low & 0xff)),
                _ => None,
            };
        } else if mnemonic.starts_with("xor") && parts.len() == 2 && parts[0] == parts[1] && whole {
            value[to] = Some(0);
        } else {
            value[to] = None;
        }
    }
    reach.open.sort();
    reach.open.dedup();
    reach
}

fn print(reach: &Reach) {
    for reason in &reach.open {
        println!("open {reason}");
    }
    for number in &reach.numbers {
        println!("{number}");
    }
}

pub fn main(args: &[String]) -> Result<(), String> {
    let usage = "usage: nixamura source-syscalls ir [<module.bc>...] | native, < input, or image --projected <dir> --table <tsv> [--also <json> --objects <file>] --out <json>";
    match args {
        // Several modules, read together: the parts of one program set
        // that were not linked into one module.
        [mode, files @ ..] if mode == "ir" && !files.is_empty() => {
            let mut reader = Reader::default();
            for file in files {
                reader.add(&ir::disassemble(file)?);
            }
            print(&reader.finish());
            Ok(())
        }
        [mode] if mode == "ir" || mode == "native" => {
            let mut text = String::new();
            std::io::stdin().read_to_string(&mut text).map_err(|e| e.to_string())?;
            print(&if mode == "ir" { from_ir(&text) } else { from_objdump(&text) });
            Ok(())
        }
        [mode, rest @ ..] if mode == "image" => {
            let mut projected = None;
            let mut table = None;
            let mut out = None;
            let mut also = None;
            let mut objects = None;
            let mut it = rest.iter();
            while let Some(flag) = it.next() {
                let value = it.next().ok_or(usage)?;
                match flag.as_str() {
                    "--projected" => projected = Some(value),
                    "--table" => table = Some(value),
                    "--out" => out = Some(value),
                    "--also" => also = Some(value),
                    "--objects" => objects = Some(value),
                    _ => return Err(usage.into()),
                }
            }
            let (projected, table, out) = (projected.ok_or(usage)?, table.ok_or(usage)?, out.ok_or(usage)?);
            let table = crate::callsites::read_table(table)?;
            let names: HashMap<i64, &str> = table.rows.iter().map(|(nr, _, name, _)| (*nr, name.as_str())).collect();
            let index = std::fs::read_to_string(format!("{projected}/index.tsv")).map_err(|e| format!("{projected}/index.tsv: {e}"))?;
            let mut numbers: BTreeSet<u64> = BTreeSet::new();
            let mut dynamic = Vec::new();
            let programs = index.lines().filter(|l| l.contains('\t')).count() as u64;
            let file = format!("{projected}/syscalls");
            let text = std::fs::read_to_string(&file).map_err(|e| format!("{file}: {e}"))?;
            for entry in text.lines() {
                match entry.strip_prefix("open ") {
                    Some(reason) => dynamic.push(serde_json::json!({"object": "the programs linked into the image", "reason": reason})),
                    None => {
                        numbers.insert(entry.parse().map_err(|_| format!("{file}: '{entry}' is not a number"))?);
                    }
                }
            }
            // Files whose machine code the projection could not read the
            // calls off (a Go program's, which loads each number far from
            // the instruction that makes the call) and programs carried as
            // executables: the analysis of the closure's ELF files
            // (tools/src/analyze.rs) knows those compilers' conventions.
            // What it found at call sites inside those files is added;
            // every other file's calls are already here, read off bitcode.
            let mut source = "projected programs (tools/src/source_syscalls.rs)".to_string();
            if let (Some(also), Some(objects)) = (also, objects) {
                let real = |p: &str| std::fs::canonicalize(p).map(|p| p.to_string_lossy().into_owned()).unwrap_or_else(|_| p.to_string());
                let list = std::fs::read_to_string(objects).map_err(|e| format!("{objects}: {e}"))?;
                let wanted: BTreeSet<String> = list.lines().map(str::trim).filter(|l| !l.is_empty()).map(real).collect();
                let text = std::fs::read_to_string(also).map_err(|e| format!("{also}: {e}"))?;
                let elf: serde_json::Value = serde_json::from_str(&text).map_err(|e| format!("{also}: {e}"))?;
                let inside = |entry: &serde_json::Value| entry["object"].as_str().is_some_and(|o| wanted.contains(&real(o)));
                for site in elf["sites"].as_array().into_iter().flatten().filter(|s| inside(s)) {
                    for call in site["calls"].as_array().into_iter().flatten() {
                        numbers.insert(call["nr"].as_u64().ok_or_else(|| format!("{also}: a call without a number"))?);
                    }
                }
                dynamic.extend(elf["dynamic"].as_array().into_iter().flatten().filter(|d| inside(d)).cloned());
                source += " and, for machine code, the closure's ELF files (tools/src/analyze.rs)";
            }
            let unknown: Vec<&u64> = numbers.iter().filter(|n| !names.contains_key(&(**n as i64))).collect();
            if !unknown.is_empty() {
                return Err(format!("system call numbers that are not in the table: {unknown:?}"));
            }
            let json = serde_json::json!({
                "schema": "nixamura.syscalls/v1",
                "source": source,
                "open": !dynamic.is_empty(),
                "numbers": numbers,
                "names": numbers.iter().map(|n| names[&(*n as i64)]).collect::<Vec<_>>(),
                "dynamic": dynamic,
                "stats": {"objects": programs, "executables_reached": programs, "sites_reached": 0},
            });
            std::fs::write(out, serde_json::to_string_pretty(&json).map_err(|e| e.to_string())? + "\n").map_err(|e| format!("{out}: {e}"))
        }
        _ => Err(usage.into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_relay_is_followed_in_every_copy_of_the_library() {
        let ir = "define internal void @do_setxid.18761(ptr %0) {\n  %2 = load i64, ptr %0\n  %3 = call i64 (i64, ...) @nxm_sys(i64 %2)\n  ret void\n}\n\
                  define i32 @nxu7_setuid(i32 %0) {\n  %2 = call i32 @nxu7___setxid(i32 105, i32 %0, i32 0, i32 0)\n  ret i32 %2\n}\n\
                  define i32 @nxu7___setxid(i32 %0, i32 %1, i32 %2, i32 %3) {\n  ret i32 0\n}\n";
        let reach = from_ir(ir);
        assert_eq!(reach.open, Vec::<String>::new());
        assert!(reach.numbers.contains(&105));
    }

    #[test]
    fn assembly_left_in_the_module_is_read() {
        let ir = "define void @f() {\n  tail call void asm sideeffect \"\\0Arestorer:\\0A\\09mov $$15,%rax\\0A\\09syscall\\0A\", \"~{dirflag}\"()\n  %r = call i64 @nxm_sys(i64 1)\n}\n";
        let reach = from_ir(ir);
        assert!(reach.numbers.contains(&15), "{reach:?}");
        assert!(reach.open.is_empty(), "{reach:?}");
        let ir = "define void @f() {\n  %r = call i64 asm \"xchg %rax,%rdi\\0Asyscall\", \"={ax},{di}\"(i64 %n)\n  %s = call i64 @nxm_sys(i64 1)\n}\n";
        assert_eq!(from_ir(ir).open, ["inline assembly makes a system call with a number it does not load itself"]);
    }

    #[test]
    fn numbers_come_from_calls_and_through_forwarders() {
        let ir = "define i64 @tid() {\n  %1 = call i64 (i64, ...) @syscall(i64 noundef 186) #3\n  ret i64 %1\n}\ndefine i64 @syscall(i64 noundef %0, ...) {\n  %2 = call i64 @nxm_sys(i64 %0, i64 0, i64 0, i64 0, i64 0, i64 0, i64 0)\n  ret i64 %2\n}\ndefine internal void @p_do_setxid(ptr %0) {\n  %2 = load i64, ptr %0\n  %3 = call i64 @nxm_sys(i64 %2, i64 0, i64 0, i64 0, i64 0, i64 0, i64 0)\n  ret void\n}\ndefine i32 @setuid(i32 %0) {\n  %2 = tail call i32 @p___setxid(i32 noundef 105, i32 %0, i32 0, i32 0)\n  ret i32 %2\n}\n@cp_c = internal alias i64 (i64, i64), ptr @sccp\ndefine internal i64 @sccp(i64 noundef %0, i64 noundef %1) {\n  %3 = tail call i64 @nxm_sys(i64 noundef %0, i64 %1, i64 0, i64 0, i64 0, i64 0, i64 0)\n  ret i64 %3\n}\ndefine internal i64 @cp(i64 noundef %0, i64 noundef %1) {\n  %3 = tail call i64 @cp_c(i64 noundef %0, i64 noundef %1)\n  ret i64 %3\n}\ndefine i64 @read(i32 %0) {\n  %2 = sext i32 %0 to i64\n  %3 = tail call i64 @cp(i64 noundef 0, i64 noundef %2)\n  %4 = call i64 @nxm_sys(i64 39, i64 0, i64 0, i64 0, i64 0, i64 0, i64 0)\n  ret i64 %3\n}\n";
        let reach = from_ir(ir);
        assert_eq!(reach.numbers.iter().copied().collect::<Vec<_>>(), vec![0, 39, 105, 186]);
        assert!(reach.open.is_empty(), "{:?}", reach.open);
    }

    #[test]
    fn a_computed_number_or_an_escaping_forwarder_is_open() {
        let computed = "define i64 @f(ptr %0) {\n  %2 = load i64, ptr %0\n  %3 = call i64 @nxm_sys(i64 %2, i64 0, i64 0, i64 0, i64 0, i64 0, i64 0)\n  ret i64 %3\n}\n";
        assert_eq!(from_ir(computed).open.len(), 1);
        let escaping = "define i64 @fwd(i64 %0) {\n  %2 = call i64 @nxm_sys(i64 %0, i64 0, i64 0, i64 0, i64 0, i64 0, i64 0)\n  ret i64 %2\n}\ndefine void @g(ptr %0) {\n  store ptr @fwd, ptr %0\n  ret void\n}\n";
        assert_eq!(from_ir(escaping).open.len(), 1);
    }

    #[test]
    fn assembly_loads_the_number_before_syscall() {
        let text = "0000000000000000 <__clone>:\n       0:      \txorl\t%eax, %eax\n       2:\tmovb\t$0x38, %al\n       4:\tmovq\t%rdi, %r11\n       7:\tsyscall\n       9:\ttestl\t%eax, %eax\n       b:\tjne\t0x20 <__clone+0x20>\n       d:\tmovl\t%eax, %edi\n       f:\txorl\t%eax, %eax\n      11:\tmovb\t$0x3c, %al\n      13:\tsyscall\n      20:\tretq\n\n0000000000000030 <__syscall_cp_asm>:\n      30:\tmovq\t%rsi, %rax\n      33:\tsyscall\n\n0000000000000040 <jumped>:\n      40:\tmovl\t$0x1, %eax\n      45:\tjmp\t0x47 <jumped+0x7>\n      47:\tsyscall\n";
        let reach = from_objdump(text);
        assert_eq!(reach.numbers.iter().copied().collect::<Vec<_>>(), vec![56, 60]);
        assert_eq!(reach.open.len(), 2);
    }

    #[test]
    fn assembly_copies_the_number_from_another_register() {
        // GCC: the number once in %esi, copied before each call; the call
        // itself leaves %esi alone. Then a number that came through an
        // instruction this reader does not know.
        let text = "0000000000000000 <_dl_early_allocate>:\n       0:\tmovl\t$0xc, %esi\n       5:\txorl\t%edi, %edi\n       7:\tmovl\t%esi, %eax\n       9:\tsyscall\n       b:\tmovq\t%rax, %rdx\n       e:\tmovl\t%esi, %eax\n      10:\tsyscall\n      12:\tmovl\t$0x9, %esi\n      17:\tcpuid\n      19:\tmovl\t%esi, %eax\n      1b:\tsyscall\n";
        let reach = from_objdump(text);
        assert_eq!(reach.numbers.iter().copied().collect::<Vec<_>>(), vec![12]);
        assert_eq!(reach.open.len(), 1);
    }
}
