//! The evaluator.
//!
//! Values are one of three things: a constant (an LLVM constant that names
//! no global), a pointer into an object of the memory model, or a value
//! only the running program has (an instruction of the trace).
//!
//! Memory is a set of objects (globals, stack slots, heap blocks, the
//! argument strings), each a run of bytes that are known, part of a known
//! pointer, part of a run-time value, or unknown. A known byte the running
//! program has not been given yet is "dirty"; dirty bytes are written out
//! before anything the evaluator does not model can read them.

use crate::die;
use crate::ir;
use llvm_sys::core::*;
use llvm_sys::prelude::*;
use llvm_sys::target::*;
use llvm_sys::{LLVMIntPredicate, LLVMLinkage, LLVMOpcode, LLVMTypeKind};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::rc::Rc;

type ObjId = u32;

#[derive(Clone, Copy, PartialEq)]
enum V {
    /// A constant that names no global.
    C(LLVMValueRef),
    /// Object and byte offset. May stand for a pointer or for the integer
    /// a pointer was cast to.
    P(ObjId, i64),
    /// A value of the running program.
    R(LLVMValueRef),
    /// A value of the running program that points somewhere into the
    /// object named.
    Q(ObjId, LLVMValueRef),
}

#[derive(Clone, Copy, PartialEq)]
enum B {
    K(u8),
    /// Byte `2` of a pointer to object `0` at offset `1`.
    P(ObjId, i64, u8),
    /// Byte `1` of the run-time value `0`, which is `2` bytes long.
    R(LLVMValueRef, u8, u8),
    /// The running program's memory holds it; the evaluator does not know.
    U,
    Undef,
}

#[derive(Clone, Copy, PartialEq)]
#[derive(Debug)]
enum Kind {
    Global,
    Func,
    Alloca,
    Heap,
    Arg,
    /// The memory round the thread pointer.
    Thread,
}

#[derive(Clone)]
struct Obj {
    kind: Kind,
    bytes: Vec<B>,
    dirty: Vec<bool>,
    any_dirty: bool,
    /// Code the evaluator does not model may hold a pointer to it.
    escaped: bool,
    /// Where its unknown bytes hold an address, it is one in this object:
    /// what a loop left in the program carried round in it.
    points: Option<ObjId>,
    read_only: bool,
    all_unknown: bool,
    dead: bool,
    /// The object's address in the running program; null for a stack slot
    /// of an evaluated call that has not needed one.
    rt: LLVMValueRef,
    align: u32,
}

/// The memory model. Cloning it is cheap: objects are shared until written.
#[derive(Clone)]
struct State {
    objs: im_rc::HashMap<ObjId, Rc<Obj>>,
    /// Objects with an address that may hold dirty bytes.
    dirty: im_rc::OrdSet<ObjId>,
    escaped: im_rc::OrdSet<ObjId>,
    all_escaped: bool,
    /// Open descriptors of files whose content is given: the number, the
    /// file and the position.
    fds: im_rc::HashMap<u64, (usize, u64)>,
    /// The numbers of the open descriptors, where the evaluator can tell.
    /// It is only used to predict the number a call will give, and each
    /// prediction is checked where it is made.
    fdt: Option<im_rc::OrdSet<u64>>,
    /// Whether this is a process the program forked.
    is_child: bool,
    /// The status flags (as F_GETFL gives them) of such a descriptor.
    fd_fl: im_rc::HashMap<u64, u64>,
    /// A number such a descriptor was duplicated from and is still open
    /// under: the two share a position, so a call on the old number that
    /// is not followed ends what is known of the new one.
    fd_shared: im_rc::HashMap<u64, u64>,
    /// The descriptors that are an end of a pipe this program made: which
    /// pipe, and whether it is the end written to.
    pipes: im_rc::HashMap<u64, (u64, bool)>,
    /// How much of what a pipe was given (see `pipe_out`) has been read.
    pipe_pos: im_rc::HashMap<u64, usize>,
    /// The process ids (run-time values) of children forked and not yet
    /// waited for.
    children: im_rc::Vector<LLVMValueRef>,
    /// The action the program last set for a signal (None: not known).
    sig_set: im_rc::HashMap<u64, Option<V>>,
    /// In a child: the fork that made it (the call as emitted).
    forked_at: Option<LLVMValueRef>,
    /// In a parent: the fork of the one child outstanding, while nothing
    /// the child could notice has been done since (see `vfork_mark`).
    quiet: Option<LLVMValueRef>,
}

type Env = HashMap<LLVMValueRef, V>;

/// Emit a write of `text` to standard error (x86-64 Linux).
unsafe fn say(b: LLVMBuilderRef, i64t: LLVMTypeRef, text: &str) {
    let ctext = std::ffi::CString::new(text).unwrap();
    let msg = LLVMBuildGlobalString(b, ctext.as_ptr(), c"mix.say".as_ptr());
    let mut params = [i64t; 4];
    let fty = LLVMFunctionType(i64t, params.as_mut_ptr(), 4, 0);
    let code = "syscall";
    let cons = "={ax},{ax},{di},{si},{dx},~{rcx},~{r11},~{memory},~{dirflag},~{fpsr},~{flags}";
    let asm = LLVMGetInlineAsm(
        fty,
        code.as_ptr() as *mut _,
        code.len(),
        cons.as_ptr() as *mut _,
        cons.len(),
        1,
        0,
        llvm_sys::LLVMInlineAsmDialect::LLVMInlineAsmDialectATT,
        0,
    );
    let at = LLVMBuildPtrToInt(b, msg, i64t, c"".as_ptr());
    let mut a = [LLVMConstInt(i64t, 1, 0), LLVMConstInt(i64t, 2, 0), at, LLVMConstInt(i64t, text.len() as u64, 0)];
    LLVMBuildCall2(b, fty, asm, a.as_mut_ptr(), 4, c"".as_ptr());
}

/// Run a command as the program would start it, with nothing on its
/// standard input, and give what it wrote to its standard output. None if
/// it could not be started, did not end in ten seconds or was killed.
fn run_command(path: &[u8], argv: &[Vec<u8>], envp: &[Vec<u8>], cwd: Option<&[u8]>) -> Option<Vec<u8>> {
    use std::io::Read;
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::process::CommandExt;
    let os = |b: &[u8]| std::ffi::OsStr::from_bytes(b).to_os_string();
    let mut cmd = std::process::Command::new(os(path));
    if let Some(a0) = argv.first() {
        cmd.arg0(os(a0));
    }
    cmd.args(argv.iter().skip(1).map(|a| os(a)));
    cmd.env_clear();
    for e in envp {
        if let Some(k) = e.iter().position(|&b| b == b'=') {
            cmd.env(os(&e[..k]), os(&e[k + 1..]));
        }
    }
    cmd.current_dir(os(cwd.unwrap_or(b"/")));
    cmd.stdin(std::process::Stdio::null()).stderr(std::process::Stdio::null()).stdout(std::process::Stdio::piped());
    let mut child = cmd.spawn().ok()?;
    let mut pipe = child.stdout.take()?;
    let reader = std::thread::spawn(move || {
        let mut out = Vec::new();
        let _ = pipe.read_to_end(&mut out);
        out
    });
    let started = std::time::Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                let out = reader.join().ok()?;
                return status.code().map(|_| out);
            }
            Ok(None) if started.elapsed().as_secs() < 10 => std::thread::sleep(std::time::Duration::from_millis(20)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    }
}

/// For tests: write a run-time value to standard error, in hexadecimal
/// (a call to a function made for it on first use).
unsafe fn say_value(m: LLVMModuleRef, b: LLVMBuilderRef, i64t: LLVMTypeRef, v: LLVMValueRef) {
    let ctx = LLVMGetModuleContext(m);
    let mut params = [i64t];
    let hty = LLVMFunctionType(LLVMVoidTypeInContext(ctx), params.as_mut_ptr(), 1, 0);
    let mut h = LLVMGetNamedFunction(m, c"mix.say.value".as_ptr());
    if h.is_null() {
        h = LLVMAddFunction(m, c"mix.say.value".as_ptr(), hty);
        LLVMSetLinkage(h, llvm_sys::LLVMLinkage::LLVMInternalLinkage);
        let i8t = LLVMInt8TypeInContext(ctx);
        let aty = LLVMArrayType2(i8t, 17);
        let g = LLVMAddGlobal(m, aty, c"mix.hex".as_ptr());
        LLVMSetInitializer(g, LLVMConstNull(aty));
        LLVMSetLinkage(g, llvm_sys::LLVMLinkage::LLVMInternalLinkage);
        let hb = LLVMCreateBuilderInContext(ctx);
        LLVMPositionBuilderAtEnd(hb, LLVMAppendBasicBlockInContext(ctx, h, c"".as_ptr()));
        let v = LLVMGetParam(h, 0);
        let base = LLVMBuildPtrToInt(hb, g, i64t, c"".as_ptr());
        for k in 0..17u64 {
            let ch = if k == 16 {
                LLVMConstInt(i8t, 10, 0)
            } else {
                let sh = LLVMBuildLShr(hb, v, LLVMConstInt(i64t, 60 - 4 * k, 0), c"".as_ptr());
                let n = LLVMBuildAnd(hb, sh, LLVMConstInt(i64t, 15, 0), c"".as_ptr());
                let small = LLVMBuildICmp(hb, llvm_sys::LLVMIntPredicate::LLVMIntULT, n, LLVMConstInt(i64t, 10, 0), c"".as_ptr());
                let add = LLVMBuildSelect(hb, small, LLVMConstInt(i64t, 48, 0), LLVMConstInt(i64t, 87, 0), c"".as_ptr());
                LLVMBuildTrunc(hb, LLVMBuildAdd(hb, n, add, c"".as_ptr()), i8t, c"".as_ptr())
            };
            let at = LLVMBuildIntToPtr(hb, LLVMBuildAdd(hb, base, LLVMConstInt(i64t, k, 0), c"".as_ptr()), LLVMPointerTypeInContext(ctx, 0), c"".as_ptr());
            LLVMBuildStore(hb, ch, at);
        }
        let mut params = [i64t; 4];
        let fty = LLVMFunctionType(i64t, params.as_mut_ptr(), 4, 0);
        let code = "syscall";
        let cons = "={ax},{ax},{di},{si},{dx},~{rcx},~{r11},~{memory},~{dirflag},~{fpsr},~{flags}";
        let asm = LLVMGetInlineAsm(fty, code.as_ptr() as *mut _, code.len(), cons.as_ptr() as *mut _, cons.len(), 1, 0, llvm_sys::LLVMInlineAsmDialect::LLVMInlineAsmDialectATT, 0);
        let mut a = [LLVMConstInt(i64t, 1, 0), LLVMConstInt(i64t, 2, 0), base, LLVMConstInt(i64t, 17, 0)];
        LLVMBuildCall2(hb, fty, asm, a.as_mut_ptr(), 4, c"".as_ptr());
        LLVMBuildRetVoid(hb);
        LLVMDisposeBuilder(hb);
    }
    let v = if LLVMGetTypeKind(LLVMTypeOf(v)) == LLVMTypeKind::LLVMPointerTypeKind {
        LLVMBuildPtrToInt(b, v, i64t, c"".as_ptr())
    } else {
        LLVMBuildSExt(b, v, i64t, c"".as_ptr())
    };
    let mut a = [v];
    LLVMBuildCall2(b, hty, h, a.as_mut_ptr(), 1, c"".as_ptr());
}

/// Where one arm of a run-time branch ended.
struct PathEnd {
    block: LLVMBasicBlockRef,
    env: Env,
    slots: Vec<ObjId>,
    state: State,
    /// The objects the arm changed.
    touched: HashSet<ObjId>,
    ret: Option<Option<V>>,
    /// On the child's side of a fork.
    child: bool,
}

/// One side of a fork (or what became of it), at the end of a function:
/// the two are different processes and are not brought together again.
struct Out {
    state: State,
    block: LLVMBasicBlockRef,
    ret: Option<V>,
    child: bool,
    touched: HashSet<ObjId>,
}

/// How the arms of a branch came back together.
enum Joined {
    At(LLVMBasicBlockRef),
    Ret(Option<V>),
}

enum End {
    /// Arrived at the block asked for, its phis applied.
    Reached,
    Ret(Option<V>),
}

enum Stop {
    /// Evaluation of the current function cannot go on.
    Abort(String),
    /// The trace has ended (a call that does not return, or the entry's
    /// own return or hand-over).
    Halt,
    /// The branch (of the activation named) was reached again from one of
    /// its own arms: a loop that cannot be unrolled.
    Loop(u64, LLVMValueRef),
    /// The call (of the frame named) is not worth evaluating further.
    GiveUp(u64),
    /// The function ended on both sides of a fork: its caller goes on
    /// once for each.
    Split(Vec<Out>),
    /// A longjmp to a setjmp whose call is still being evaluated: the
    /// stretch of blocks named goes on after that call, which gives the
    /// value.
    Jump(u64, LLVMValueRef, u64),
}
type Res<T> = Result<T, Stop>;

fn abort<T>(why: &str) -> Res<T> {
    Err(Stop::Abort(why.to_string()))
}

enum Flow {
    Next,
    Jump(LLVMBasicBlockRef),
    /// A branch on a run-time value.
    Fork,
    /// A branch of a loop that has gone round too often to unroll.
    Long,
    Ret(Option<V>),
}

struct Reach {
    globals: Vec<LLVMValueRef>,
    all: bool,
}

struct Ev {
    m: LLVMModuleRef,
    ctx: LLVMContextRef,
    td: LLVMTargetDataRef,
    /// Emits the trace.
    b: LLVMBuilderRef,
    /// Emits stack slots into the entry block.
    ab: LLVMBuilderRef,
    i8t: LLVMTypeRef,
    i64t: LLVMTypeRef,
    ptrt: LLVMTypeRef,
    /// The entry function, and the blocks of the trace in it.
    f: LLVMValueRef,
    cur: LLVMBasicBlockRef,
    blocks: Vec<LLVMBasicBlockRef>,
    /// The run-time branches being explored: activation and instruction.
    active: Vec<(u64, LLVMValueRef)>,
    next_act: u64,
    ipdoms: HashMap<LLVMValueRef, Rc<HashMap<LLVMBasicBlockRef, LLVMBasicBlockRef>>>,
    /// For each block of a function, the loops it is in, innermost first.
    loops: HashMap<LLVMValueRef, Rc<HashMap<LLVMBasicBlockRef, Vec<Rc<HashSet<LLVMBasicBlockRef>>>>>>,
    /// Addresses of objects as one arm of a branch has them, while that
    /// arm's memory is written out.
    rt_override: HashMap<ObjId, LLVMValueRef>,

    gid: HashMap<LLVMValueRef, ObjId>,
    gval: HashMap<ObjId, LLVMValueRef>,
    next_id: ObjId,
    /// The functions a call through a pointer may reach.
    indirect: Vec<LLVMValueRef>,

    st: State,
    /// One set per arm being explored: the objects changed in it.
    touched: Vec<HashSet<ObjId>>,
    /// Functions made to finish a call from the middle, by where.
    conts: HashMap<LLVMValueRef, (LLVMValueRef, Vec<LLVMValueRef>)>,
    visits: HashMap<(u64, LLVMValueRef), u32>,
    progress: u64,
    slot_of: HashMap<ObjId, LLVMValueRef>,
    fork_sites: HashMap<String, u64>,
    why: Vec<String>,
    /// Results the outside world is taken to give: a system call's number,
    /// its first argument if that matters, and what it returns.
    facts: Vec<(u64, Option<u64>, i64)>,
    files: Option<HashSet<Vec<u8>>>,
    cwd: Option<Vec<u8>>,
    /// The directories the files given are in.
    dirs: HashSet<Vec<u8>>,
    execs: Vec<Exec>,
    cold_arms: bool,
    tracked: Option<ObjId>,
    tame: bool,
    carried: Vec<(ObjId, ObjId)>,
    xor_of: HashMap<LLVMValueRef, (ObjId, i64, ObjId, i64)>,
    guard_volatile: bool,
    signals_default: bool,
    /// Files whose content is given: path and bytes.
    sealed: Vec<(Vec<u8>, Vec<u8>)>,
    /// A value that is such a file's descriptor: the call that opened it.
    /// A value that is another (one that fits in 31 bits), widened or
    /// narrowed to no less than 32 bits.
    root_of: HashMap<LLVMValueRef, LLVMValueRef>,
    /// A child waited for is expected to have exited.
    exits_expected: bool,
    /// How many branches may be open where arms are still kept apart to
    /// the function's end, and how often that was done.
    apart_depth: usize,
    kept_apart: u64,
    /// Which frame `finish` is finishing, when not the innermost.
    finish_frame: Option<usize>,
    /// The bits of a run-time value that can be set, where some cannot.
    maybe: HashMap<LLVMValueRef, u64>,
    /// The bits of a run-time value that are certainly set.
    surely: HashMap<LLVMValueRef, u64>,
    /// A run-time value that is another plus a constant.
    plus: HashMap<LLVMValueRef, (LLVMValueRef, u64)>,
    path_results: Vec<(Vec<u8>, i64)>,
    /// --run-commands: a command whose output the program reads from a
    /// pipe is run while specializing, and what it wrote is what the
    /// program is expected to read (checked when it does).
    run_commands: bool,
    /// --exec-dir: a program started with a known file, arguments and
    /// environment is started from this directory instead, under a name
    /// made of the three, where a form of it specialized to them is put.
    exec_dir: Option<String>,
    /// --exec-call: and before it is started there, it is entered as a
    /// call, by a function the build provides.
    exec_call: bool,
    /// Hold SIGCHLD from a fork to the wait for that child (src/hold.c).
    hold: bool,
    next_pipe: u64,
    /// What the command writing to a pipe wrote when it was run here.
    pipe_out: HashMap<u64, Vec<u8>>,
    /// The path of the last call on one, with what was expected (for MIX_GUARDS).
    last_path: Vec<u8>,
    /// The functions from which a call that starts a process or a program
    /// can be reached by direct calls (found when first asked for).
    starters: Option<HashSet<LLVMValueRef>>,
    /// Calls left in the output as written (outside the code that a failed
    /// check falls back to) to such a function, by its name.
    unfollowed: BTreeMap<String, u64>,
    /// How often the program's own end (its exit, or its replacement by
    /// another program) was reached by evaluation, outside any child.
    own_ends: u64,
    /// (number, first argument, second argument, result, what it writes
    /// through the third)
    sys_out: Vec<(u64, u64, u64, i64, Vec<u8>)>,
    /// Results known to lie in [0, 2^31).
    small: HashSet<LLVMValueRef>,
    mask_set: bool,
    announce: bool,
    announced: usize,
    /// (resource, soft limit, hard limit)
    rlimits: Vec<(u64, u64, u64)>,
    log_execs: bool,
    /// The handler the program last set for a signal: None where that is
    /// not known (set under a run-time branch, or not a known value).
    inv_of: HashMap<LLVMValueRef, (ObjId, i64, i64)>,
    note: &'static str,
    last_left: String,
    in_deopt: u32,
    private: HashSet<LLVMValueRef>,
    mods: HashMap<LLVMValueRef, Rc<Vec<LLVMValueRef>>>,
    mods_any: Rc<Vec<LLVMValueRef>>,
    all_private: Option<Rc<Vec<LLVMValueRef>>>,
    /// The instructions being evaluated, outermost first: the function,
    /// its block's instructions, the position, and the values in scope.
    dframes: Vec<(LLVMValueRef, Rc<Vec<LLVMValueRef>>, usize, *const Env, u64)>,
    /// Counts the instructions begun, to tell one being evaluated from
    /// the same one evaluated again.
    dserial: u64,
    /// Where the rest of an outer call in progress, as written, has been
    /// put already: every failed check inside that call goes there, with
    /// what the call inside gave back in the slot. By the frame's serial;
    /// the block, its place among the blocks, the slot.
    shared: HashMap<(u64, bool), (LLVMBasicBlockRef, usize, LLVMValueRef)>,
    share: bool,
    wasted: u64,
    hforks: u64,
    frame_id: u64,
    frames: Vec<(u64, u64, u64, u64)>,
    /// The calls being evaluated: function, what is known of each
    /// argument, and the count of run-time forks when it was entered.
    running: Vec<(LLVMValueRef, Vec<(u8, usize, i64)>, u64)>,
    same_again: u64,
    worth_min: u64,
    worth: u64,
    not_worth: HashSet<(LLVMValueRef, Vec<usize>)>,
    fork_depth: usize,
    async_fn: HashMap<LLVMValueRef, bool>,
    /// Whether code may by now run between two instructions: a signal
    /// handler or a second thread. Until the program can have set one up,
    /// a volatile place holds what was last put there.
    asynch: bool,
    /// Run-time values learnt to be an exact address, and the thread
    /// pointer where the program set it to a known one.
    exact_of: HashMap<LLVMValueRef, (ObjId, i64)>,
    tp_exact: Option<(ObjId, i64)>,
    tp_said: &'static str,
    /// The initial stack's pointers, their length, and what follows them.
    tail: Option<(ObjId, i64, ObjId)>,
    /// Run-time values known to point into an object.
    q_of: HashMap<LLVMValueRef, ObjId>,
    log_havoc: u32,
    why_seen: HashSet<LLVMValueRef>,
    /// The object for the thread pointer's surroundings, and an
    /// instruction that reads the thread pointer.
    tp_id: ObjId,
    tp_asm: LLVMValueRef,
    /// The frames being evaluated: the function, its variable arguments,
    /// and the objects made for its argument lists.
    va_stack: Vec<(LLVMValueRef, Rc<Vec<(V, LLVMTypeRef)>>, Vec<ObjId>)>,
    loop_sites: HashMap<String, u64>,
    loop_limit: u32,

    reach: HashMap<LLVMValueRef, Rc<Reach>>,
    insts: HashMap<LLVMBasicBlockRef, Rc<Vec<LLVMValueRef>>>,
    k_noreturn: u32,
    k_returns_twice: u32,

    steps: u64,
    budget: u64,
    residual: BTreeMap<String, u64>,
    aborted: BTreeMap<String, u64>,
    endings: BTreeMap<String, u64>,
    forks: u64,
    merges: u64,
    rloops: u64,
    /// Calls of the functions watched, with what is known of their arguments.
    calls: Vec<String>,
    watch: Vec<String>,
    /// A fork was just made: its result, to go on from once as the child
    /// and once as the parent.
    pending_split: Option<LLVMValueRef>,
    /// Where in its block `run_blocks` starts, when not at the top.
    resume_at: Option<usize>,
    /// The stretches of blocks being evaluated, innermost last.
    stretches: Vec<u64>,
    next_stretch: u64,
    /// How many run-time branches and forks evaluation is inside.
    nest: u64,
    /// The setjmp calls evaluated: by the value read back from the buffer
    /// they filled, the stretch that evaluated the call, the nesting
    /// there, and the call.
    jumps: HashMap<LLVMValueRef, (u64, u64, LLVMValueRef)>,
    /// Values greater than zero wherever they are used.
    positive: HashSet<LLVMValueRef>,
}

const MAX_DEPTH: u32 = 400;
/// Where the thread pointer points inside its object: thread-local
/// variables lie below it.
const TP_BASE: i64 = 1 << 16;

/// A program started with `execve`, as far as it is known where the
/// call is made.
pub struct Exec {
    pub path: Vec<u8>,
    pub argv: Option<Vec<Vec<u8>>>,
    pub envp: Option<Vec<Vec<u8>>>,
    /// Whether the file is among those given; None where none were.
    pub exists: Option<bool>,
    /// Run-time branches the call is under.
    pub under: usize,
    /// The file the specialized program starts in its place (--exec-dir).
    pub started_as: Option<Vec<u8>>,
}

pub unsafe fn specialize(
    m: LLVMModuleRef,
    entry: &str,
    argv: &[Vec<u8>],
    envp: Option<&[Vec<u8>]>,
    facts: &[(u64, Option<u64>, i64)],
    files: Option<&HashSet<Vec<u8>>>,
) -> (String, Vec<Exec>) {
    let ctx = LLVMGetModuleContext(m);
    let centry = std::ffi::CString::new(entry).unwrap();
    let f = LLVMGetNamedFunction(m, centry.as_ptr());
    if f.is_null() || LLVMCountBasicBlocks(f) == 0 {
        die(&format!("no definition of {entry} in the module"));
    }
    // The C library's own entry takes the initial stack; anything else is
    // taken to have main's arguments.
    let from_start = LLVMCountParams(f) == 1;
    if !from_start && LLVMCountParams(f) < 2 {
        die(&format!("{entry} takes no argument vector"));
    }
    demote(m);

    // The guard: the real arguments are the ones evaluated here.
    let mut text = format!(
        "target datalayout = \"{}\"\ntarget triple = \"{}\"\n",
        std::ffi::CStr::from_ptr(LLVMGetDataLayoutStr(m)).to_string_lossy(),
        std::ffi::CStr::from_ptr(LLVMGetTarget(m)).to_string_lossy()
    );
    text.push_str(
        "define i1 @mix.streq(ptr %a, ptr %b) {\ne:\n  %an = icmp eq ptr %a, null\n  br i1 %an, label %no, label %l\nl:\n  %i = phi i64 [ 0, %e ], [ %n, %c ]\n  %pa = getelementptr i8, ptr %a, i64 %i\n  %pb = getelementptr i8, ptr %b, i64 %i\n  %ca = load i8, ptr %pa\n  %cb = load i8, ptr %pb\n  %eq = icmp eq i8 %ca, %cb\n  br i1 %eq, label %c, label %no\nc:\n  %z = icmp eq i8 %ca, 0\n  %n = add i64 %i, 1\n  br i1 %z, label %yes, label %l\nyes:\n  ret i1 true\nno:\n  ret i1 false\n}\n",
    );
    let mut strings: Vec<&Vec<u8>> = argv.iter().collect();
    if let Some(e) = envp {
        strings.extend(e.iter());
    }
    for (i, a) in strings.iter().enumerate() {
        text.push_str(&format!(
            "@mix.arg{i} = private unnamed_addr constant [{} x i8] c\"{}\\00\"\n",
            a.len() + 1,
            ir::c_literal(a)
        ));
    }
    // The vector checked is argv, its null, and (when the environment is
    // given) the environment and its null, as they lie on the stack.
    text.push_str(&format!(
        "define i1 @mix.guard(i64 %argc, ptr %argv) {{\n  %c = icmp eq i64 %argc, {}\n  br i1 %c, label %a0, label %no\n",
        argv.len()
    ));
    let mut label = 0;
    let mut slot = 0;
    for i in 0..strings.len() {
        if i == argv.len() {
            slot += 1;
        }
        text.push_str(&format!(
            "a{label}:\n  %p{label} = getelementptr ptr, ptr %argv, i64 {slot}\n  %s{label} = load ptr, ptr %p{label}\n  %e{label} = call i1 @mix.streq(ptr %s{label}, ptr @mix.arg{i})\n  br i1 %e{label}, label %a{}, label %no\n",
            label + 1
        ));
        label += 1;
        slot += 1;
    }
    if envp.is_some() {
        if strings.len() == argv.len() {
            slot += 1;
        }
        text.push_str(&format!(
            "a{label}:\n  %p{label} = getelementptr ptr, ptr %argv, i64 {slot}\n  %s{label} = load ptr, ptr %p{label}\n  %e{label} = icmp eq ptr %s{label}, null\n  br i1 %e{label}, label %a{}, label %no\n",
            label + 1
        ));
        label += 1;
    }
    text.push_str(&format!("a{label}:\n  ret i1 true\nno:\n  ret i1 false\n}}\n"));
    ir::link_text(m, &text);
    let guard = LLVMGetNamedFunction(m, c"mix.guard".as_ptr());
    LLVMSetLinkage(guard, LLVMLinkage::LLVMInternalLinkage);
    LLVMSetLinkage(LLVMGetNamedFunction(m, c"mix.streq".as_ptr()), LLVMLinkage::LLVMInternalLinkage);

    let b = LLVMCreateBuilderInContext(ctx);
    let ab = LLVMCreateBuilderInContext(ctx);
    let i64t = LLVMInt64TypeInContext(ctx);
    let ptrt = LLVMPointerTypeInContext(ctx, 0);
    let old_entry = LLVMGetEntryBasicBlock(f);
    let entry0 = LLVMInsertBasicBlockInContext(ctx, old_entry, c"mix.entry".as_ptr());
    let trace = LLVMAppendBasicBlockInContext(ctx, f, c"mix.trace".as_ptr());
    LLVMPositionBuilderAtEnd(ab, entry0);
    let mut slots = Vec::new();
    for i in ir::instructions(old_entry) {
        if LLVMGetInstructionOpcode(i) == LLVMOpcode::LLVMAlloca
            && !LLVMIsAConstantInt(LLVMGetOperand(i, 0)).is_null()
        {
            LLVMInstructionRemoveFromParent(i);
            LLVMInsertIntoBuilder(ab, i);
            slots.push(i);
        }
    }
    // Where the argument count and vector are, as run-time values.
    let (rt_argc, rt_argv) = if from_start {
        let p = LLVMGetParam(f, 0);
        let argc = LLVMBuildLoad2(ab, i64t, p, c"".as_ptr());
        let mut one = [LLVMConstInt(i64t, 1, 0)];
        (argc, LLVMBuildGEP2(ab, ptrt, p, one.as_mut_ptr(), 1, c"".as_ptr()))
    } else {
        let argc = LLVMGetParam(f, 0);
        let wide = if LLVMGetIntTypeWidth(LLVMTypeOf(argc)) < 64 { LLVMBuildSExt(ab, argc, i64t, c"".as_ptr()) } else { argc };
        (wide, LLVMGetParam(f, 1))
    };
    let mut gargs = [rt_argc, rt_argv];
    let ok = LLVMBuildCall2(ab, LLVMGlobalGetValueType(guard), guard, gargs.as_mut_ptr(), 2, c"".as_ptr());
    if std::env::var("MIX_ANNOUNCE").is_ok() {
        // For tests: say that the arguments or environment are others.
        let other = LLVMAppendBasicBlockInContext(ctx, f, c"mix.other".as_ptr());
        LLVMBuildCondBr(ab, ok, trace, other);
        LLVMPositionBuilderAtEnd(ab, other);
        say(ab, i64t, "mix: as written from the start (other arguments or environment)\n");
        LLVMBuildBr(ab, old_entry);
    } else {
        LLVMBuildCondBr(ab, ok, trace, old_entry);
    }
    LLVMPositionBuilderBefore(ab, ok);
    LLVMPositionBuilderAtEnd(b, trace);

    let mut ev = Ev {
        m,
        ctx,
        td: LLVMGetModuleDataLayout(m),
        b,
        ab,
        i8t: LLVMInt8TypeInContext(ctx),
        i64t,
        ptrt,
        f,
        cur: trace,
        blocks: vec![trace],
        active: Vec::new(),
        next_act: 0,
        ipdoms: HashMap::new(),
        loops: HashMap::new(),
        rt_override: HashMap::new(),
        gid: HashMap::new(),
        gval: HashMap::new(),
        next_id: 1,
        indirect: Vec::new(),
        st: State { objs: im_rc::HashMap::new(), dirty: im_rc::OrdSet::new(), escaped: im_rc::OrdSet::new(), all_escaped: false, is_child: false, pipes: im_rc::HashMap::new(), pipe_pos: im_rc::HashMap::new(), fd_fl: im_rc::HashMap::new(), fd_shared: im_rc::HashMap::new(), fdt: Some(im_rc::OrdSet::from(vec![0u64, 1, 2])), sig_set: im_rc::HashMap::new(), forked_at: None, quiet: None, children: im_rc::Vector::new(), fds: im_rc::HashMap::new() },
        touched: Vec::new(),
        conts: HashMap::new(),
        visits: HashMap::new(),
        loop_limit: std::env::var("MIX_LOOP_LIMIT").ok().and_then(|s| s.parse().ok()).unwrap_or(1_000_000),
        slot_of: HashMap::new(),
        fork_sites: HashMap::new(),
        why: std::env::var("MIX_WHY").map(|s| s.split(',').map(|x| x.to_string()).collect()).unwrap_or_default(),
        why_seen: HashSet::new(),
        facts: facts.to_vec(),
        // A name in the listing that ends in a slash is a directory.
        files: files.map(|fs| fs.iter().map(|f| if f.len() > 1 && f.ends_with(b"/") { f[..f.len() - 1].to_vec() } else { f.clone() }).collect()),
        dirs: {
            let mut dirs: HashSet<Vec<u8>> = HashSet::new();
            dirs.insert(b"/".to_vec());
            for f in files.into_iter().flatten() {
                if f.len() > 1 && f.ends_with(b"/") {
                    dirs.insert(f[..f.len() - 1].to_vec());
                }
                for k in 1..f.len() {
                    if f[k] == b'/' {
                        dirs.insert(f[..k].to_vec());
                    }
                }
            }
            dirs
        },
        cwd: std::env::var("MIX_CWD").ok().map(|s| s.into_bytes()),
        execs: Vec::new(),
        cold_arms: std::env::var("MIX_COLD").map(|v| v != "0").unwrap_or(true),
        tracked: None,
        tame: false,
        carried: Vec::new(),
        xor_of: HashMap::new(),
        guard_volatile: std::env::var("MIX_VOLATILE").map(|v| v != "0").unwrap_or(true),
        signals_default: std::env::var("MIX_SIGNALS_DEFAULT").is_ok(),
        sealed: std::env::var("MIX_SEALED")
            .map(|s| {
                s.split('\n')
                    .filter(|p| !p.is_empty())
                    .filter_map(|p| {
                        let (run, local) = p.split_once('=').unwrap_or((p, p));
                        std::fs::read(local).ok().map(|c| (run.as_bytes().to_vec(), c))
                    })
                    .collect()
            })
            .unwrap_or_default(),
        root_of: HashMap::new(),
        exits_expected: std::env::var("MIX_CHILD_STATUS_ANY").is_err(),
        finish_frame: None,
        apart_depth: std::env::var("MIX_APART").ok().and_then(|s| s.parse().ok()).unwrap_or(6),
        kept_apart: 0,
        maybe: HashMap::new(),
        surely: HashMap::new(),
        plus: HashMap::new(),
        path_results: std::env::var("MIX_PATH_RESULTS")
            .map(|s| s.split('\n').filter_map(|r| r.rsplit_once('=').and_then(|(p, v)| Some((p.as_bytes().to_vec(), v.parse().ok()?)))).collect())
            .unwrap_or_default(),
        last_path: Vec::new(),
        run_commands: std::env::var("MIX_RUN_COMMANDS").is_ok(),
        exec_dir: std::env::var("MIX_EXEC_DIR").ok(),
        exec_call: std::env::var("MIX_EXEC_CALL").is_ok(),
        hold: std::env::var("MIX_HOLD_SIGCHLD").is_ok(),
        next_pipe: 0,
        pipe_out: HashMap::new(),
        sys_out: std::env::var("MIX_SYS_OUT")
            .map(|s| {
                s.split(',')
                    .filter_map(|f| {
                        let (call, out) = f.split_once('=')?;
                        let mut c = call.split(':');
                        let (nr, a1, a2) = (c.next()?.parse().ok()?, c.next()?.parse().ok()?, c.next()?.parse().ok()?);
                        let (r, hex) = out.split_once(':')?;
                        let bytes = (0..hex.len() / 2).map(|k| u8::from_str_radix(&hex[2 * k..2 * k + 2], 16).ok()).collect::<Option<Vec<u8>>>()?;
                        Some((nr, a1, a2, r.parse().ok()?, bytes))
                    })
                    .collect()
            })
            .unwrap_or_default(),
        starters: None,
        unfollowed: BTreeMap::new(),
        own_ends: 0,
        small: HashSet::new(),
        mask_set: false,
        announce: std::env::var("MIX_ANNOUNCE").is_ok(),
        announced: 0,
        rlimits: std::env::var("MIX_RLIMITS")
            .map(|s| {
                s.split(',')
                    .filter_map(|r| {
                        let (res, lim) = r.split_once('=')?;
                        let (cur, max) = lim.split_once(':').unwrap_or((lim, lim));
                        let n = |x: &str| if x == "inf" { Some(u64::MAX) } else { x.parse().ok() };
                        Some((res.parse().ok()?, n(cur)?, n(max)?))
                    })
                    .collect()
            })
            .unwrap_or_default(),
        log_execs: std::env::var("MIX_EXECS").is_ok(),
        inv_of: HashMap::new(),
        note: "",
        last_left: String::new(),
        in_deopt: 0,
        private: HashSet::new(),
        mods: HashMap::new(),
        mods_any: Rc::new(Vec::new()),
        all_private: None,
        dframes: Vec::new(),
        dserial: 0,
        shared: HashMap::new(),
        share: std::env::var("MIX_NO_SHARE").is_err(),
        wasted: 0,
        hforks: 0,
        frame_id: 0,
        frames: Vec::new(),
        running: Vec::new(),
        same_again: std::env::var("MIX_SAME_AGAIN").ok().and_then(|s| s.parse().ok()).unwrap_or(2),
        worth_min: std::env::var("MIX_WORTH_MIN").ok().and_then(|s| s.parse().ok()).unwrap_or(48),
        worth: std::env::var("MIX_WORTH").ok().and_then(|s| s.parse().ok()).unwrap_or(120),
        not_worth: HashSet::new(),
        fork_depth: std::env::var("MIX_FORK_DEPTH").ok().and_then(|s| s.parse().ok()).unwrap_or(24),
        async_fn: HashMap::new(),
        asynch: false,
        exact_of: HashMap::new(),
        tp_exact: None,
        tp_said: "",
        tail: None,
        q_of: HashMap::new(),
        log_havoc: std::env::var("MIX_HAVOC").ok().and_then(|s| s.parse().ok()).unwrap_or(0),
        tp_id: 1,
        tp_asm: std::ptr::null_mut(),
        va_stack: Vec::new(),
        loop_sites: HashMap::new(),
        progress: std::env::var("MIX_PROGRESS").ok().and_then(|s| s.parse().ok()).unwrap_or(0),
        reach: HashMap::new(),
        insts: HashMap::new(),
        k_noreturn: ir::attr_kind("noreturn"),
        k_returns_twice: ir::attr_kind("returns_twice"),
        steps: 0,
        budget: std::env::var("MIX_BUDGET").ok().and_then(|s| s.parse().ok()).unwrap_or(200_000_000),
        residual: BTreeMap::new(),
        aborted: BTreeMap::new(),
        endings: BTreeMap::new(),
        forks: 0,
        merges: 0,
        rloops: 0,
        calls: Vec::new(),
        pending_split: None,
        resume_at: None,
        stretches: Vec::new(),
        next_stretch: 0,
        nest: 0,
        jumps: HashMap::new(),
        positive: HashSet::new(),
        watch: std::env::var("MIX_WATCH").map(|s| s.split(',').map(|x| x.to_string()).collect()).unwrap_or_default(),
    };
    ev.find_indirect();
    if let Ok(name) = std::env::var("MIX_TRACK") {
        // A global by name, or any object by its number: #N.
        if let Some(n) = name.strip_prefix('#').and_then(|n| n.parse().ok()) {
            ev.tracked = Some(n);
        }
        let c = std::ffi::CString::new(if name == "tp" { "".to_string() } else { name }).unwrap();
        let g = LLVMGetNamedGlobal(m, c.as_ptr());
        if !g.is_null() {
            ev.tracked = Some(ev.global_id(g));
        }
    }
    ev.analyse_writes();
    if !from_start {
        ev.before_entry(f);
    }

    // The argument vector and its strings, as the guard found them.
    let mut env: Env = HashMap::new();
    let mut vec_bytes = Vec::new();
    if from_start {
        vec_bytes.extend((argv.len() as u64).to_le_bytes().map(B::K));
    }
    let mut slot = 0u64;
    let add_string = |ev: &mut Ev, bytes: &[u8], slot: u64, escaped: bool, vec_bytes: &mut Vec<B>| {
        let mut idx = [LLVMConstInt(ev.i64t, slot, 0)];
        let at = LLVMBuildGEP2(b, ev.ptrt, rt_argv, idx.as_mut_ptr(), 1, c"".as_ptr());
        let s = LLVMBuildLoad2(b, ev.ptrt, at, c"".as_ptr());
        let id = ev.fresh();
        let mut obj: Vec<B> = bytes.iter().map(|&c| B::K(c)).collect();
        obj.push(B::K(0));
        ev.insert(id, Obj::new(Kind::Arg, obj, s, 1, escaped));
        for k in 0..8 {
            vec_bytes.push(B::P(id, 0, k));
        }
    };
    for a in argv {
        add_string(&mut ev, a, slot, false, &mut vec_bytes);
        slot += 1;
    }
    vec_bytes.extend([B::K(0); 8]);
    slot += 1;
    match envp {
        Some(e) => {
            for a in e {
                add_string(&mut ev, a, slot, false, &mut vec_bytes);
                slot += 1;
            }
            vec_bytes.extend([B::K(0); 8]);
        }
        None => {}
    }
    let vec_id = ev.fresh();
    if from_start && envp.is_some() {
        // What follows the environment (the auxiliary vector) is the
        // running machine's, and is kept apart from the pointers before
        // it: nothing in it points at the arguments.
        let mut idx = [LLVMConstInt(ev.i64t, vec_bytes.len() as u64, 0)];
        let at = LLVMBuildGEP2(b, ev.i8t, LLVMGetParam(f, 0), idx.as_mut_ptr(), 1, c"".as_ptr());
        let id = ev.fresh();
        let mut o = Obj::new(Kind::Arg, vec![B::U; 4096], at, 8, false);
        o.all_unknown = true;
        ev.insert(id, o);
        ev.tail = Some((vec_id, vec_bytes.len() as i64, id));
    } else if from_start {
        vec_bytes.extend([B::U; 4096]);
    }
    if from_start {
        let p = LLVMGetParam(f, 0);
        ev.insert(vec_id, Obj::new(Kind::Arg, vec_bytes, p, 8, false));
        env.insert(p, V::P(vec_id, 0));
    } else {
        ev.insert(vec_id, Obj::new(Kind::Arg, vec_bytes, LLVMGetParam(f, 1), 8, false));
        let argc_ty = LLVMTypeOf(LLVMGetParam(f, 0));
        env.insert(LLVMGetParam(f, 0), V::C(LLVMConstInt(argc_ty, argv.len() as u64, 0)));
        env.insert(LLVMGetParam(f, 1), V::P(vec_id, 0));
        for i in 2..LLVMCountParams(f) {
            env.insert(LLVMGetParam(f, i), V::R(LLVMGetParam(f, i)));
        }
    }
    for s in slots {
        let size = LLVMABISizeOfType(ev.td, LLVMGetAllocatedType(s))
            * LLVMConstIntGetZExtValue(LLVMGetOperand(s, 0));
        let id = ev.fresh();
        ev.insert(id, Obj::new(Kind::Alloca, vec![B::Undef; size as usize], s, LLVMGetAlignment(s), false));
        env.insert(s, V::P(id, 0));
    }

    match ev.run(f, env, 0, Vec::new()) {
        Ok(_) | Err(Stop::Halt) => {}
        Err(Stop::Abort(why)) => die(&format!("internal: abort left the entry: {why}")),
        Err(Stop::Loop(..)) => die("internal: a loop left the entry"),
        Err(Stop::GiveUp(_)) => die("internal: a call given up left the entry"),
        Err(Stop::Split(_)) => die("internal: the sides of a fork left the entry"),
        Err(Stop::Jump(..)) => die("internal: a jump left the entry"),
    }
    LLVMDisposeBuilder(b);
    LLVMDisposeBuilder(ab);

    let left: usize = ev.blocks.iter().map(|&b| ir::instructions(b).len()).sum();
    let mut report = format!(
        "mix: {} instructions evaluated, {} left in the trace ({} blocks, {} run-time branches, {} merges, {} loops left as loops)\n",
        ev.steps,
        left,
        ev.blocks.len(),
        ev.forks,
        ev.merges,
        ev.rloops
    );
    for (how, n) in &ev.endings {
        report.push_str(&format!("mix: a path ends: {how} ({n})\n"));
    }
    // What --complete asks for: evaluation reached the program's own end,
    // and no call that could start a process or a program was left as
    // written on the way.
    if ev.own_ends == 0 {
        report.push_str("mix: incomplete: evaluation did not reach the program's own exit or its replacement by another program\n");
    }
    for (name, n) in &ev.unfollowed {
        report.push_str(&format!("mix: incomplete: left as written, and can start a program: {name} ({n})\n"));
    }
    for (name, n) in &ev.residual {
        report.push_str(&format!("mix: call left in place: {name} ({n})\n"));
    }
    for (why, n) in &ev.aborted {
        report.push_str(&format!("mix: not evaluated: {why} ({n})\n"));
    }
    if std::env::var("MIX_SITES").is_ok() {
        for (what, sites) in [("run-time branches", &ev.fork_sites), ("loops left", &ev.loop_sites)] {
            let mut v: Vec<(&String, &u64)> = sites.iter().collect();
            v.sort_by(|a, b| b.1.cmp(a.1).then(a.0.cmp(b.0)));
            for (name, n) in v.into_iter().take(25) {
                report.push_str(&format!("mix: {what} in {name}: {n}\n"));
            }
        }
    }
    for c in &ev.calls {
        report.push_str(&format!("mix: call: {c}\n"));
    }
    (report, std::mem::take(&mut ev.execs))
}

/// Give every value that lives across blocks a stack slot, in every
/// function. Blocks can then be entered from the trace, and loops copied
/// into it, with nothing but memory to hand over.
unsafe fn demote(m: LLVMModuleRef) {
    let optnone = ir::attr_kind("optnone");
    for g in ir::functions(m) {
        if ir::has_fn_attr(g, optnone) {
            LLVMRemoveEnumAttributeAtIndex(g, llvm_sys::LLVMAttributeFunctionIndex, optnone);
        }
    }
    // Vector code is evaluated as the scalar code it stands for.
    ir::run_passes(m, "function(scalarizer<load-store>)");
    ir::run_passes(m, "function(reg2mem)");
}

impl Obj {
    fn new(kind: Kind, bytes: Vec<B>, rt: LLVMValueRef, align: u32, escaped: bool) -> Obj {
        let n = bytes.len();
        Obj {
            kind,
            bytes,
            dirty: vec![false; n],
            any_dirty: false,
            escaped,
            read_only: false,
            all_unknown: false,
            points: None,
            dead: false,
            rt,
            align: align.max(1),
        }
    }
    fn visible(&self) -> bool {
        self.kind != Kind::Func && (self.kind == Kind::Global || self.kind == Kind::Thread || !self.rt.is_null())
    }
}

/// A constant vector of integers as the integer its bits make, element 0
/// lowest: at most 64 bits.
unsafe fn vector_bits(c: LLVMValueRef) -> Option<u64> {
    let ty = LLVMTypeOf(c);
    if LLVMGetTypeKind(ty) != LLVMTypeKind::LLVMVectorTypeKind {
        return None;
    }
    let et = LLVMGetElementType(ty);
    if LLVMGetTypeKind(et) != LLVMTypeKind::LLVMIntegerTypeKind {
        return None;
    }
    let (w, n) = (LLVMGetIntTypeWidth(et), LLVMGetVectorSize(ty));
    if w * n > 64 {
        return None;
    }
    let mut out = 0u64;
    for k in 0..n {
        let x = LLVMGetAggregateElement(c, k);
        if x.is_null() {
            return None;
        }
        if !LLVMIsAConstantInt(x).is_null() {
            out |= LLVMConstIntGetZExtValue(x) << (k * w);
        } else if LLVMIsUndef(x) == 0 && LLVMIsPoison(x) == 0 {
            return None;
        }
    }
    Some(out)
}

unsafe fn const_int(v: V) -> Option<u64> {
    match v {
        V::C(c) if !LLVMIsAConstantInt(c).is_null() && LLVMGetIntTypeWidth(LLVMTypeOf(c)) <= 64 => {
            Some(LLVMConstIntGetZExtValue(c))
        }
        _ => None,
    }
}

unsafe fn const_sint(v: V) -> Option<i64> {
    match v {
        V::C(c) if !LLVMIsAConstantInt(c).is_null() && LLVMGetIntTypeWidth(LLVMTypeOf(c)) <= 64 => {
            Some(LLVMConstIntGetSExtValue(c))
        }
        _ => None,
    }
}

unsafe fn names_global(c: LLVMValueRef) -> bool {
    if !LLVMIsAGlobalValue(c).is_null() || !LLVMIsABlockAddress(c).is_null() {
        return true;
    }
    if LLVMIsAConstantExpr(c).is_null()
        && LLVMIsAConstantStruct(c).is_null()
        && LLVMIsAConstantArray(c).is_null()
        && LLVMIsAConstantVector(c).is_null()
    {
        return false;
    }
    (0..LLVMGetNumOperands(c)).any(|i| names_global(LLVMGetOperand(c, i as u32)))
}

impl Ev {
    fn fresh(&mut self) -> ObjId {
        self.next_id += 1;
        self.next_id
    }

    // ---- the state -----------------------------------------------------

    fn touch(&mut self, id: ObjId) {
        if let Some(t) = self.touched.last_mut() {
            t.insert(id);
        }
    }

    fn insert(&mut self, id: ObjId, o: Obj) {
        if o.escaped {
            self.st.escaped.insert(id);
        }
        if o.any_dirty {
            self.st.dirty.insert(id);
        }
        self.st.objs.insert(id, Rc::new(o));
        self.touch(id);
    }

    fn remove(&mut self, id: ObjId) {
        self.st.objs.remove(&id);
        self.st.dirty.remove(&id);
        self.st.escaped.remove(&id);
        self.touch(id);
    }

    /// MIX_TRACK=GLOBAL: say where the global is written or forgotten.
    fn track(&self, id: ObjId, what: &str) {
        if self.tracked == Some(id) {
            let stack: Vec<String> = self.va_stack.iter().map(|f| unsafe { ir::name(f.0) }).collect();
            eprintln!("mix: track: {what} ({}{}; last left {}); in {}", self.note, if self.in_deopt > 0 { ", on a path as written" } else { "" }, self.last_left, stack.join(" > "));
        }
    }

    fn obj_mut(&mut self, id: ObjId) -> &mut Obj {
        if self.tracked == Some(id) {
            self.track(id, "changed");
        }
        self.touch(id);
        let o = Rc::make_mut(self.st.objs.get_mut(&id).unwrap());
        o.points = None;
        o
    }

    fn write(&mut self, id: ObjId, off: usize, new: &[B], dirty: bool) {
        let o = self.obj_mut(id);
        o.bytes[off..off + new.len()].copy_from_slice(new);
        for d in &mut o.dirty[off..off + new.len()] {
            *d = dirty;
        }
        o.all_unknown = false;
        if dirty {
            o.any_dirty = true;
            self.st.dirty.insert(id);
        }
    }

    // ---- globals -----------------------------------------------------

    fn global_id(&mut self, g: LLVMValueRef) -> ObjId {
        if let Some(&id) = self.gid.get(&g) {
            return id;
        }
        let id = self.fresh();
        self.gid.insert(g, id);
        self.gval.insert(id, g);
        id
    }

    /// Make sure the object exists; a global is built from its initializer
    /// the first time it is touched.
    unsafe fn ensure(&mut self, id: ObjId) -> Res<()> {
        if let Some(o) = self.st.objs.get(&id) {
            return if o.dead { abort("use of an object after its end") } else { Ok(()) };
        }
        if id == self.tp_id {
            // Not known, and reachable by any pointer the program holds.
            let mut o = Obj::new(Kind::Thread, vec![B::U; (TP_BASE + 4096) as usize], std::ptr::null_mut(), 16, true);
            o.all_unknown = true;
            self.insert(id, o);
            return Ok(());
        }
        let Some(&g) = self.gval.get(&id) else {
            return abort("use of an object after its end");
        };
        if !LLVMIsAFunction(g).is_null() {
            self.insert(id, Obj::new(Kind::Func, Vec::new(), g, 1, false));
            return Ok(());
        }
        let size = LLVMABISizeOfType(self.td, LLVMGlobalGetValueType(g)) as usize;
        let init = LLVMGetInitializer(g);
        let mut o = Obj::new(Kind::Global, vec![B::K(0); size], g, LLVMGetAlignment(g), false);
        if init.is_null() || LLVMIsThreadLocal(g) != 0 {
            o.bytes = vec![B::U; size];
            o.all_unknown = true;
            o.escaped = true;
        } else {
            self.init_bytes(init, &mut o.bytes, 0);
            o.read_only = LLVMIsGlobalConstant(g) != 0;
        }
        self.insert(id, o);
        Ok(())
    }

    unsafe fn init_bytes(&mut self, c: LLVMValueRef, out: &mut [B], at: usize) {
        let ty = LLVMTypeOf(c);
        let size = LLVMStoreSizeOfType(self.td, ty) as usize;
        if !LLVMIsAConstantAggregateZero(c).is_null() || !LLVMIsAConstantPointerNull(c).is_null() {
            return;
        }
        if !LLVMIsAUndefValue(c).is_null() {
            for b in &mut out[at..at + size] {
                *b = B::Undef;
            }
            return;
        }
        match LLVMGetTypeKind(ty) {
            LLVMTypeKind::LLVMStructTypeKind => {
                for i in 0..LLVMCountStructElementTypes(ty) {
                    let off = LLVMOffsetOfElement(self.td, ty, i) as usize;
                    self.init_bytes(LLVMGetAggregateElement(c, i), out, at + off);
                }
            }
            LLVMTypeKind::LLVMArrayTypeKind => {
                let step = LLVMABISizeOfType(self.td, LLVMGetElementType(ty)) as usize;
                for i in 0..LLVMGetArrayLength2(ty) as usize {
                    self.init_bytes(LLVMGetAggregateElement(c, i as u32), out, at + i * step);
                }
            }
            _ => match self.eval_const(c) {
                V::P(id, off) if size == 8 => {
                    for k in 0..8 {
                        out[at + k] = B::P(id, off, k as u8);
                    }
                }
                V::C(k) => match self.const_bytes(k, size) {
                    Some(bytes) => {
                        for (i, b) in bytes.into_iter().enumerate() {
                            out[at + i] = B::K(b);
                        }
                    }
                    None => out[at..at + size].fill(B::U),
                },
                _ => out[at..at + size].fill(B::U),
            },
        }
    }

    /// The bytes of a constant scalar, least significant first.
    unsafe fn const_bytes(&mut self, c: LLVMValueRef, size: usize) -> Option<Vec<u8>> {
        let ty = LLVMTypeOf(c);
        let c = match LLVMGetTypeKind(ty) {
            LLVMTypeKind::LLVMIntegerTypeKind => c,
            LLVMTypeKind::LLVMPointerTypeKind if !LLVMIsAConstantPointerNull(c).is_null() => {
                return Some(vec![0; size]);
            }
            // An address written as a number, such as (void *)-1.
            LLVMTypeKind::LLVMPointerTypeKind
                if !LLVMIsAConstantExpr(c).is_null()
                    && LLVMGetConstOpcode(c) == LLVMOpcode::LLVMIntToPtr
                    && !LLVMIsAConstantInt(LLVMGetOperand(c, 0)).is_null()
                    && LLVMGetIntTypeWidth(LLVMTypeOf(LLVMGetOperand(c, 0))) == 64 =>
            {
                LLVMGetOperand(c, 0)
            }
            LLVMTypeKind::LLVMFloatTypeKind | LLVMTypeKind::LLVMDoubleTypeKind => {
                let bits = LLVMSizeOfTypeInBits(self.td, ty) as u32;
                LLVMBuildBitCast(self.b, c, LLVMIntTypeInContext(self.ctx, bits), c"".as_ptr())
            }
            // A vector of numbers is its bits, the first element lowest.
            LLVMTypeKind::LLVMVectorTypeKind
                if LLVMGetTypeKind(LLVMGetElementType(ty)) == LLVMTypeKind::LLVMIntegerTypeKind && LLVMSizeOfTypeInBits(self.td, ty) <= 128 =>
            {
                let bits = LLVMSizeOfTypeInBits(self.td, ty) as u32;
                LLVMBuildBitCast(self.b, c, LLVMIntTypeInContext(self.ctx, bits), c"".as_ptr())
            }
            _ => return None,
        };
        if LLVMIsAConstantInt(c).is_null() {
            return None;
        }
        let bits = LLVMGetIntTypeWidth(LLVMTypeOf(c));
        let mut out = Vec::with_capacity(size);
        if bits <= 64 {
            out.extend_from_slice(&LLVMConstIntGetZExtValue(c).to_le_bytes()[..size.min(8)]);
        } else if bits <= 128 {
            let wide = LLVMTypeOf(c);
            let lo = LLVMBuildTrunc(self.b, c, self.i64t, c"".as_ptr());
            let sh = LLVMBuildLShr(self.b, c, LLVMConstInt(wide, 64, 0), c"".as_ptr());
            let hi = LLVMBuildTrunc(self.b, sh, self.i64t, c"".as_ptr());
            if LLVMIsAConstantInt(lo).is_null() || LLVMIsAConstantInt(hi).is_null() {
                return None;
            }
            out.extend_from_slice(&LLVMConstIntGetZExtValue(lo).to_le_bytes());
            out.extend_from_slice(&LLVMConstIntGetZExtValue(hi).to_le_bytes());
            out.truncate(size);
        } else {
            return None;
        }
        out.resize(size, 0);
        Some(out)
    }

    unsafe fn eval_const(&mut self, c: LLVMValueRef) -> V {
        if !LLVMIsAGlobalAlias(c).is_null() {
            return self.eval_const(LLVMAliasGetAliasee(c));
        }
        if !LLVMIsAGlobalVariable(c).is_null() {
            return V::P(self.global_id(c), 0);
        }
        if !LLVMIsAFunction(c).is_null() {
            if LLVMGetLinkage(c) == LLVMLinkage::LLVMExternalWeakLinkage {
                return V::R(c);
            }
            return V::P(self.global_id(c), 0);
        }
        if !LLVMIsAConstantExpr(c).is_null() {
            use LLVMOpcode::*;
            let op = LLVMGetConstOpcode(c);
            let a = self.eval_const(LLVMGetOperand(c, 0));
            match (op, a) {
                (LLVMPtrToInt | LLVMIntToPtr | LLVMBitCast, V::P(..)) => return a,
                (LLVMGetElementPtr, V::P(id, off)) => {
                    let n = LLVMGetNumOperands(c) as u32;
                    let idx: Vec<V> = (1..n).map(|i| V::C(LLVMGetOperand(c, i))).collect();
                    if let Some(d) = self.gep_offset(LLVMGetGEPSourceElementType(c), &idx) {
                        return V::P(id, off + d);
                    }
                }
                (LLVMAdd | LLVMSub, V::P(id, off)) => {
                    if let Some(k) = const_sint(V::C(LLVMGetOperand(c, 1))) {
                        return V::P(id, if op == LLVMAdd { off + k } else { off - k });
                    }
                }
                _ => {}
            }
        }
        if names_global(c) {
            V::R(c)
        } else {
            V::C(c)
        }
    }

    unsafe fn gep_offset(&mut self, source: LLVMTypeRef, idx: &[V]) -> Option<i64> {
        let mut ty = source;
        let mut off = 0i64;
        for (n, &i) in idx.iter().enumerate() {
            let k = const_sint(i)?;
            if n == 0 {
                off += k * LLVMABISizeOfType(self.td, ty) as i64;
                continue;
            }
            match LLVMGetTypeKind(ty) {
                LLVMTypeKind::LLVMStructTypeKind => {
                    off += LLVMOffsetOfElement(self.td, ty, k as u32) as i64;
                    ty = LLVMStructGetTypeAtIndex(ty, k as u32);
                }
                LLVMTypeKind::LLVMArrayTypeKind | LLVMTypeKind::LLVMVectorTypeKind => {
                    ty = LLVMGetElementType(ty);
                    off += k * LLVMABISizeOfType(self.td, ty) as i64;
                }
                _ => return None,
            }
        }
        Some(off)
    }

    // ---- what code that is not evaluated can reach ---------------------

    unsafe fn collect(&mut self, c: LLVMValueRef, globals: &mut HashSet<LLVMValueRef>, funcs: &mut Vec<LLVMValueRef>) {
        if !LLVMIsAGlobalAlias(c).is_null() {
            return self.collect(LLVMAliasGetAliasee(c), globals, funcs);
        }
        if !LLVMIsAFunction(c).is_null() {
            funcs.push(c);
        } else if !LLVMIsAGlobalVariable(c).is_null() {
            if globals.insert(c) {
                let init = LLVMGetInitializer(c);
                if !init.is_null() {
                    self.collect(init, globals, funcs);
                }
            }
        } else if !LLVMIsAConstantExpr(c).is_null()
            || !LLVMIsAConstantStruct(c).is_null()
            || !LLVMIsAConstantArray(c).is_null()
            || !LLVMIsAConstantVector(c).is_null()
        {
            for i in 0..LLVMGetNumOperands(c) {
                self.collect(LLVMGetOperand(c, i as u32), globals, funcs);
            }
        }
    }

    /// A call through a pointer may reach any function whose address is
    /// taken somewhere.
    /// Which globals only ever have their own memory read and written
    /// (their address is never a value), and for each function the ones
    /// of those that running it can store to. Code that is not evaluated
    /// can change such a global in no other way.
    unsafe fn analyse_writes(&mut self) {
        unsafe fn uses_ok(v: LLVMValueRef, depth: u32) -> bool {
            if depth > 8 {
                return false;
            }
            let mut u = LLVMGetFirstUse(v);
            while !u.is_null() {
                let user = LLVMGetUser(u);
                let ok = if !LLVMIsALoadInst(user).is_null() {
                    true
                } else if !LLVMIsAStoreInst(user).is_null() {
                    LLVMGetOperand(user, 1) == v && LLVMGetOperand(user, 0) != v
                } else if !LLVMIsAGetElementPtrInst(user).is_null() {
                    LLVMGetOperand(user, 0) == v && (1..LLVMGetNumOperands(user) as u32).all(|k| LLVMGetOperand(user, k) != v) && uses_ok(user, depth + 1)
                } else if !LLVMIsAConstantExpr(user).is_null() {
                    LLVMGetConstOpcode(user) == LLVMOpcode::LLVMGetElementPtr && LLVMGetOperand(user, 0) == v && uses_ok(user, depth + 1)
                } else {
                    false
                };
                if !ok {
                    return false;
                }
                u = LLVMGetNextUse(u);
            }
            true
        }
        let mut index: HashMap<LLVMValueRef, usize> = HashMap::new();
        let mut list = Vec::new();
        for g in ir::globals(self.m) {
            if LLVMIsGlobalConstant(g) == 0 && LLVMIsThreadLocal(g) == 0 && uses_ok(g, 0) {
                index.insert(g, list.len());
                list.push(g);
                self.private.insert(g);
            }
        }
        let words = list.len().div_ceil(64).max(1);
        let funcs: Vec<LLVMValueRef> = ir::functions(self.m).into_iter().filter(|&f| LLVMCountBasicBlocks(f) > 0).collect();
        let fidx: HashMap<LLVMValueRef, usize> = funcs.iter().enumerate().map(|(k, &f)| (f, k)).collect();
        let mut sets: Vec<Vec<u64>> = vec![vec![0u64; words]; funcs.len()];
        let mut edges: Vec<Vec<usize>> = vec![Vec::new(); funcs.len()];
        let mut through: Vec<bool> = vec![false; funcs.len()];
        for (k, &f) in funcs.iter().enumerate() {
            for b in ir::blocks(f) {
                for x in ir::instructions(b) {
                    match LLVMGetInstructionOpcode(x) {
                        LLVMOpcode::LLVMStore => {
                            let mut p = LLVMGetOperand(x, 1);
                            for _ in 0..16 {
                                if !LLVMIsAGetElementPtrInst(p).is_null() || (!LLVMIsAConstantExpr(p).is_null() && LLVMGetConstOpcode(p) == LLVMOpcode::LLVMGetElementPtr) {
                                    p = LLVMGetOperand(p, 0);
                                } else {
                                    break;
                                }
                            }
                            if let Some(&g) = index.get(&p) {
                                sets[k][g / 64] |= 1 << (g % 64);
                            }
                        }
                        LLVMOpcode::LLVMCall | LLVMOpcode::LLVMInvoke => {
                            let callee = LLVMGetCalledValue(x);
                            if !LLVMIsAInlineAsm(callee).is_null() {
                                continue;
                            }
                            let callee = if LLVMIsAGlobalAlias(callee).is_null() { callee } else { LLVMAliasGetAliasee(callee) };
                            if LLVMIsAFunction(callee).is_null() {
                                through[k] = true;
                            } else if let Some(&c) = fidx.get(&callee) {
                                edges[k].push(c);
                            }
                            // A function handed on may be called.
                            for a in 0..LLVMGetNumArgOperands(x) {
                                let v = LLVMGetOperand(x, a);
                                if !LLVMIsAFunction(v).is_null() {
                                    if let Some(&c) = fidx.get(&v) {
                                        edges[k].push(c);
                                    }
                                }
                            }
                        }
                        _ => {}
                    }
                }
            }
        }
        let taken: Vec<usize> = self.indirect.iter().filter_map(|f| fidx.get(f).copied()).collect();
        let mut any = vec![0u64; words];
        loop {
            let mut changed = false;
            for &t in &taken {
                for w in 0..words {
                    let n = any[w] | sets[t][w];
                    if n != any[w] {
                        any[w] = n;
                        changed = true;
                    }
                }
            }
            for k in 0..funcs.len() {
                for e in 0..edges[k].len() {
                    let c = edges[k][e];
                    if c == k {
                        continue;
                    }
                    for w in 0..words {
                        let n = sets[k][w] | sets[c][w];
                        if n != sets[k][w] {
                            sets[k][w] = n;
                            changed = true;
                        }
                    }
                }
                if through[k] {
                    for w in 0..words {
                        let n = sets[k][w] | any[w];
                        if n != sets[k][w] {
                            sets[k][w] = n;
                            changed = true;
                        }
                    }
                }
            }
            if !changed {
                break;
            }
        }
        let unpack = |bits: &Vec<u64>| -> Rc<Vec<LLVMValueRef>> { Rc::new(list.iter().enumerate().filter(|(g, _)| bits[g / 64] >> (g % 64) & 1 == 1).map(|(_, &v)| v).collect()) };
        for (k, &f) in funcs.iter().enumerate() {
            self.mods.insert(f, unpack(&sets[k]));
        }
        self.mods_any = unpack(&any);
    }

    /// The globals of the kind above that running the callee can store to.
    unsafe fn mods_of(&mut self, callee: LLVMValueRef) -> Rc<Vec<LLVMValueRef>> {
        let callee = if !callee.is_null() && !LLVMIsAGlobalAlias(callee).is_null() { LLVMAliasGetAliasee(callee) } else { callee };
        if callee.is_null() || LLVMIsAFunction(callee).is_null() {
            return self.mods_any.clone();
        }
        match self.mods.get(&callee) {
            Some(m) => m.clone(),
            None => Rc::new(Vec::new()),
        }
    }

    /// They hold what the code left in the program put there.
    unsafe fn wipe_mods(&mut self, mods: &[LLVMValueRef]) {
        for &g in mods {
            let id = self.global_id(g);
            if self.ensure(id).is_ok() {
                self.wipe(id, None);
            }
        }
    }

    unsafe fn find_indirect(&mut self) {
        for f in ir::functions(self.m) {
            let mut u = LLVMGetFirstUse(f);
            let mut taken = false;
            while !u.is_null() {
                let user = LLVMGetUser(u);
                let direct = !LLVMIsACallInst(user).is_null()
                    && LLVMGetCalledValue(user) == f
                    && (0..LLVMGetNumArgOperands(user)).all(|k| LLVMGetOperand(user, k) != f);
                if !direct {
                    taken = true;
                    break;
                }
                u = LLVMGetNextUse(u);
            }
            if taken && LLVMCountBasicBlocks(f) > 0 {
                self.indirect.push(f);
            }
        }
    }

    /// The globals a function and everything it calls directly can name,
    /// and whether it calls through a pointer. Code outside the module
    /// (assembly) is taken to write only what its arguments point to.
    unsafe fn closure(&mut self, roots: &[LLVMValueRef], skip: LLVMValueRef) -> Reach {
        let mut globals = HashSet::new();
        let mut seen = HashSet::new();
        let mut work: Vec<LLVMValueRef> = roots.to_vec();
        let mut all = false;
        while let Some(f) = work.pop() {
            if f == skip || !seen.insert(f) {
                continue;
            }
            for bb in ir::blocks(f) {
                for i in ir::instructions(bb) {
                    if LLVMGetInstructionOpcode(i) == LLVMOpcode::LLVMCall {
                        let callee = LLVMGetCalledValue(i);
                        if LLVMIsAFunction(callee).is_null()
                            && LLVMIsAInlineAsm(callee).is_null()
                            && LLVMIsAGlobalAlias(callee).is_null()
                        {
                            all = true;
                        }
                    }
                    for k in 0..LLVMGetNumOperands(i) {
                        let op = LLVMGetOperand(i, k as u32);
                        if !LLVMIsAConstant(op).is_null() {
                            self.collect(op, &mut globals, &mut work);
                        }
                    }
                }
            }
        }
        Reach { globals: globals.into_iter().collect(), all }
    }

    unsafe fn reach_of(&mut self, f: LLVMValueRef) -> Rc<Reach> {
        if let Some(r) = self.reach.get(&f) {
            return r.clone();
        }
        let r = Rc::new(self.closure(&[f], std::ptr::null_mut()));
        self.reach.insert(f, r.clone());
        r
    }

    /// What the C library's start-up and the constructors may have written
    /// before the entry runs is unknown. Their calls through pointers are
    /// taken to reach the constructors and the entry only.
    unsafe fn before_entry(&mut self, entry: LLVMValueRef) {
        let mut roots = Vec::new();
        for f in ir::functions(self.m) {
            let n = ir::name(f);
            let n = n.rsplit_once("___").map(|(_, b)| b.to_string()).unwrap_or(n);
            if ["_start", "_start_c", "__libc_start_main", "libc_start_main_stage2", "__init_libc", "__libc_start_init"]
                .iter()
                .any(|s| n == *s || n.ends_with(&format!("_{s}")))
            {
                roots.push(f);
            }
        }
        let ctors = LLVMGetNamedGlobal(self.m, c"llvm.global_ctors".as_ptr());
        if !ctors.is_null() {
            let mut g = HashSet::new();
            self.collect(LLVMGetInitializer(ctors), &mut g, &mut roots);
        }
        let r = self.closure(&roots, entry);
        for g in r.globals {
            if LLVMIsGlobalConstant(g) != 0 || LLVMIsThreadLocal(g) != 0 {
                continue;
            }
            let id = self.global_id(g);
            let size = LLVMABISizeOfType(self.td, LLVMGlobalGetValueType(g)) as usize;
            let mut o = Obj::new(Kind::Global, vec![B::U; size], g, LLVMGetAlignment(g), true);
            o.all_unknown = true;
            self.insert(id, o);
        }
    }

    // ---- escape, flush, havoc ------------------------------------------

    /// Code that is not evaluated may now hold a pointer to the object, and
    /// through it to everything the object points to.
    unsafe fn escape(&mut self, id: ObjId) -> Res<()> {
        self.note = "escape";
        let mut work = vec![id];
        while let Some(id) = work.pop() {
            self.ensure(id)?;
            let o = &self.st.objs[&id];
            if o.escaped || o.read_only && o.kind == Kind::Global && false {
                continue;
            }
            if o.kind == Kind::Func {
                continue;
            }
            for b in &o.bytes {
                match b {
                    B::P(t, _, 0) => work.push(*t),
                    B::R(v, 0, _) => {
                        if let Some(&t) = self.q_of.get(v) {
                            work.push(t);
                        }
                    }
                    _ => {}
                }
            }
            if self.log_havoc > 0 && o.kind == Kind::Arg {
                let at = LLVMGetLastInstruction(self.cur);
                let frame = self.va_stack.last().map(|f| ir::name(f.0)).unwrap_or_default();
                if let Some((_, insts, n, _, _)) = self.dframes.last() {
                    eprintln!("mix: argument object {} leaves the model at: {}", id, ir::text(insts[*n]).trim().chars().take(200).collect::<String>());
                }
                eprintln!("mix: argument object {} leaves the model{} ({}, last left {}) in {} after: {}", id, if self.in_deopt > 0 { " on a path as written" } else { "" }, self.note, self.last_left, frame, if at.is_null() { String::new() } else { ir::text(at).trim().chars().take(150).collect() });
            }
            if o.rt.is_null() {
                self.materialize(id);
            }
            self.obj_mut(id).escaped = true;
            self.st.escaped.insert(id);
        }
        Ok(())
    }

    unsafe fn materialize(&mut self, id: ObjId) {
        let size = self.st.objs[&id].bytes.len();
        let align = self.st.objs[&id].align;
        // One slot per object, whichever arm of a branch asks first.
        let a = match self.slot_of.get(&id) {
            Some(&a) => a,
            None => {
                let a = self.new_slot(size, align);
                self.slot_of.insert(id, a);
                a
            }
        };
        let o = self.obj_mut(id);
        o.rt = a;
        if o.any_dirty {
            self.st.dirty.insert(id);
        }
    }

    /// The object's address in the running program.
    unsafe fn address(&mut self, id: ObjId, off: i64) -> LLVMValueRef {
        if id == self.tp_id {
            let fty = LLVMFunctionType(self.i64t, std::ptr::null_mut(), 0, 0);
            let text = "mov %fs:0,$0";
            let cons = "=r,~{dirflag},~{fpsr},~{flags}";
            let asm = LLVMGetInlineAsm(
                fty,
                text.as_ptr() as *const _,
                text.len(),
                cons.as_ptr() as *const _,
                cons.len(),
                0,
                0,
                llvm_sys::LLVMInlineAsmDialect::LLVMInlineAsmDialectATT,
                0,
            );
            let tp = LLVMBuildCall2(self.b, fty, asm, std::ptr::null_mut(), 0, c"".as_ptr());
            let p = LLVMBuildIntToPtr(self.b, tp, self.ptrt, c"".as_ptr());
            let mut idx = [LLVMConstInt(self.i64t, (off - TP_BASE) as u64, 1)];
            return LLVMBuildGEP2(self.b, self.i8t, p, idx.as_mut_ptr(), 1, c"".as_ptr());
        }
        let base = if let Some(&rt) = self.rt_override.get(&id) {
            rt
        } else {
            match self.st.objs.get(&id) {
                None => return LLVMGetUndef(self.ptrt),
                Some(o) if o.rt.is_null() => self.materialize(id),
                _ => {}
            }
            self.st.objs[&id].rt
        };
        if off == 0 {
            return base;
        }
        let mut idx = [LLVMConstInt(self.i64t, off as u64, 1)];
        LLVMBuildGEP2(self.b, self.i8t, base, idx.as_mut_ptr(), 1, c"".as_ptr())
    }

    /// Write the object's dirty bytes into the running program's memory.
    unsafe fn flush(&mut self, id: ObjId) {
        let Some(o) = self.st.objs.get(&id) else { return };
        if !o.any_dirty || !o.visible() || o.dead {
            return;
        }
        let bytes = o.bytes.clone();
        let dirty = o.dirty.clone();
        let exposes = o.escaped;
        self.emit_bytes(id, &bytes, &dirty, exposes);
        let o = self.obj_mut(id);
        o.dirty.fill(false);
        o.any_dirty = false;
        self.st.dirty.remove(&id);
    }

    /// Emit stores for the bytes marked.
    unsafe fn emit_bytes(&mut self, id: ObjId, bytes: &[B], dirty: &[bool], exposes: bool) {
        let n = bytes.len();
        let mut i = 0;
        while i < n {
            if !dirty[i] {
                i += 1;
                continue;
            }
            match bytes[i] {
                B::K(_) => {
                    let mut len = 1;
                    while len < 8 && i + len < n && dirty[i + len] && matches!(bytes[i + len], B::K(_)) {
                        len += 1;
                    }
                    let len = [8, 4, 2, 1].into_iter().find(|&w| w <= len).unwrap();
                    let mut v = 0u64;
                    for k in 0..len {
                        if let B::K(x) = bytes[i + k] {
                            v |= (x as u64) << (8 * k);
                        }
                    }
                    let ty = LLVMIntTypeInContext(self.ctx, 8 * len as u32);
                    let a = self.address(id, i as i64);
                    let s = LLVMBuildStore(self.b, LLVMConstInt(ty, v, 0), a);
                    LLVMSetAlignment(s, 1);
                    i += len;
                }
                B::P(t, off, 0) if i + 8 <= n && (1..8).all(|k| bytes[i + k] == B::P(t, off, k as u8) && dirty[i + k]) => {
                    if exposes {
                        let _ = self.escape(t);
                    }
                    let p = self.pointer(t, off);
                    let a = self.address(id, i as i64);
                    let s = LLVMBuildStore(self.b, p, a);
                    LLVMSetAlignment(s, 1);
                    i += 8;
                }
                B::R(v, 0, len) if i + len as usize <= n && (1..len).all(|k| bytes[i + k as usize] == B::R(v, k, len) && dirty[i + k as usize]) => {
                    let a = self.address(id, i as i64);
                    let s = LLVMBuildStore(self.b, v, a);
                    LLVMSetAlignment(s, 1);
                    i += len as usize;
                }
                B::P(t, off, k) => {
                    if exposes {
                        let _ = self.escape(t);
                    }
                    let p = self.pointer(t, off);
                    let w = LLVMBuildPtrToInt(self.b, p, self.i64t, c"".as_ptr());
                    self.store_byte_of(w, k, id, i);
                    i += 1;
                }
                B::R(v, k, _) => {
                    let ty = LLVMTypeOf(v);
                    let w = match LLVMGetTypeKind(ty) {
                        LLVMTypeKind::LLVMPointerTypeKind => LLVMBuildPtrToInt(self.b, v, self.i64t, c"".as_ptr()),
                        LLVMTypeKind::LLVMIntegerTypeKind => v,
                        _ => {
                            let bits = LLVMSizeOfTypeInBits(self.td, ty) as u32;
                            LLVMBuildBitCast(self.b, v, LLVMIntTypeInContext(self.ctx, bits), c"".as_ptr())
                        }
                    };
                    self.store_byte_of(w, k, id, i);
                    i += 1;
                }
                B::U | B::Undef => i += 1,
            }
        }
    }

    unsafe fn store_byte_of(&mut self, wide: LLVMValueRef, k: u8, id: ObjId, at: usize) {
        let ty = LLVMTypeOf(wide);
        let sh = LLVMBuildLShr(self.b, wide, LLVMConstInt(ty, 8 * k as u64, 0), c"".as_ptr());
        let byte = if LLVMGetIntTypeWidth(ty) > 8 { LLVMBuildTrunc(self.b, sh, self.i8t, c"".as_ptr()) } else { sh };
        let a = self.address(id, at as i64);
        LLVMBuildStore(self.b, byte, a);
    }

    unsafe fn flush_all(&mut self) {
        // Writing a pointer out can give a stack slot its address, and
        // with it new dirty bytes: go round until nothing is left.
        while let Some(id) = self.st.dirty.get_min().copied() {
            self.st.dirty.remove(&id);
            self.flush(id);
        }
    }

    /// What code that is not evaluated could have written, given what it
    /// starts from, is unknown from here on. It can follow the pointers it
    /// finds; where it finds bytes the model does not know, they may point
    /// to anything whose address has left the model.
    unsafe fn havoc_from(&mut self, roots: Vec<ObjId>) {
        self.note = "havoc_from";
        let mut seen: HashSet<ObjId> = HashSet::new();
        let mut work = roots;
        while let Some(id) = work.pop() {
            if !seen.insert(id) {
                continue;
            }
            let Some(o) = self.st.objs.get(&id) else { continue };
            if o.kind == Kind::Func || o.dead {
                continue;
            }
            if o.all_unknown {
                return self.havoc();
            }
            for b in &o.bytes {
                match b {
                    B::P(t, _, 0) => work.push(*t),
                    B::R(v, _, _) if self.q_of.contains_key(v) => work.push(self.q_of[v]),
                    B::U | B::R(..) => return self.havoc(),
                    _ => {}
                }
            }
        }
        for id in seen {
            let Some(o) = self.st.objs.get(&id) else { continue };
            if o.read_only || o.dead || o.kind == Kind::Func || o.bytes.is_empty() {
                continue;
            }
            if self.gval.get(&id).map(|g| self.private.contains(g)).unwrap_or(false) {
                // Stored to only by name: see wipe_mods.
                continue;
            }
            let o = self.obj_mut(id);
            o.bytes.fill(B::U);
            o.dirty.fill(false);
            o.any_dirty = false;
            o.all_unknown = true;
            self.st.dirty.remove(&id);
        }
    }

    /// A pointer the model knows is about to be somewhere it cannot see:
    /// what it points to has left the model.
    unsafe fn leak_pointees(&mut self, id: ObjId, range: Option<(usize, usize)>) {
        let Some(o) = self.st.objs.get(&id) else { return };
        let (a, b) = range.unwrap_or((0, o.bytes.len()));
        let b = b.min(o.bytes.len());
        if a >= b {
            return;
        }
        let mut targets: Vec<ObjId> = o.bytes[a..b]
            .iter()
            .filter_map(|x| match x {
                B::P(t, _, _) => Some(*t),
                B::R(v, _, _) => self.q_of.get(v).copied(),
                _ => None,
            })
            .collect();
        targets.sort_unstable();
        targets.dedup();
        for t in targets {
            if self.ensure(t).is_ok() {
                let _ = self.escape(t);
            }
        }
    }

    /// The object (or a range of it) is unknown from here on.
    unsafe fn wipe(&mut self, id: ObjId, range: Option<(usize, usize)>) {
        self.note = "wipe";
        let Some(o) = self.st.objs.get(&id) else { return };
        if o.points.is_some() {
            self.obj_mut(id);
        }
        let o = &self.st.objs[&id];
        if o.read_only || o.dead || o.kind == Kind::Func || o.all_unknown || o.bytes.is_empty() {
            return;
        }
        self.leak_pointees(id, range);
        let o = self.obj_mut(id);
        let (a, b) = range.unwrap_or((0, o.bytes.len()));
        let b = b.min(o.bytes.len());
        if a >= b {
            return;
        }
        o.bytes[a..b].fill(B::U);
        o.dirty[a..b].fill(false);
        o.any_dirty = o.dirty.iter().any(|&d| d);
        o.all_unknown = o.bytes.iter().all(|x| *x == B::U);
        if !o.any_dirty {
            self.st.dirty.remove(&id);
        }
    }

    /// Everything whose address has left the model is unknown from here on.
    unsafe fn havoc(&mut self) {
        self.note = "havoc";
        let ids: Vec<ObjId> = self.st.escaped.iter().copied().collect();
        if self.log_havoc > 0 {
            self.log_havoc -= 1;
            let live = ids.iter().filter(|id| self.st.objs.get(id).map(|o| !o.all_unknown && !o.read_only).unwrap_or(false)).count();
            let at = LLVMGetLastInstruction(self.cur);
            let frame = self.va_stack.last().map(|f| ir::name(f.0)).unwrap_or_default();
            eprintln!("mix: all {} objects that left the model ({} still known) are unknown after, in {}: {}", ids.len(), live, frame, if at.is_null() { String::new() } else { ir::text(at).trim().chars().take(150).collect() });
            let names: Vec<String> = ids
                .iter()
                .filter(|id| self.st.objs.get(id).map(|o| !o.all_unknown && !o.read_only).unwrap_or(false))
                .map(|id| match self.gval.get(id) {
                    Some(g) => ir::name(*g),
                    None => format!("{:?} {}", self.st.objs[id].kind, id),
                })
                .collect();
            eprintln!("mix:   known until now: {}", names.join(" "));
            if !at.is_null() && LLVMGetInstructionOpcode(at) == LLVMOpcode::LLVMStore {
                let mut work = vec![(LLVMGetOperand(at, 1), 0)];
                let mut shown = 0;
                while let Some((x, d)) = work.pop() {
                    if shown > 10 || d > 5 || LLVMIsAInstruction(x).is_null() {
                        continue;
                    }
                    shown += 1;
                    eprintln!("mix:   {}{}", "  ".repeat(d), ir::text(x).trim());
                    for k in (0..LLVMGetNumOperands(x) as u32).rev() {
                        work.push((LLVMGetOperand(x, k), d + 1));
                    }
                }
            }
        }
        for id in ids {
            let Some(o) = self.st.objs.get(&id) else {
                self.st.escaped.remove(&id);
                continue;
            };
            if !o.escaped || o.all_unknown || o.read_only || o.dead || o.kind == Kind::Func {
                continue;
            }
            let o = self.obj_mut(id);
            o.bytes.fill(B::U);
            o.dirty.fill(false);
            o.any_dirty = false;
            o.all_unknown = true;
        }
    }

    unsafe fn escape_reach(&mut self, r: Option<Rc<Reach>>) -> Res<()> {
        let all = r.as_ref().map(|r| r.all).unwrap_or(true);
        if let Some(r) = r {
            for &g in &r.globals {
                if LLVMIsGlobalConstant(g) == 0 && LLVMIsThreadLocal(g) == 0 {
                    let id = self.global_id(g);
                    if self.private.contains(&g) {
                        // Only what it points to can be got at through it.
                        self.ensure(id)?;
                        self.leak_pointees(id, None);
                    } else {
                        self.escape(id)?;
                    }
                }
            }
        }
        if all {
            if self.all_private.is_none() {
                let roots = self.indirect.clone();
                let r = self.closure(&roots, std::ptr::null_mut());
                let mut private = Vec::new();
                for g in r.globals {
                    if LLVMIsGlobalConstant(g) == 0 && LLVMIsThreadLocal(g) == 0 {
                        if self.private.contains(&g) {
                            private.push(g);
                        } else {
                            let id = self.global_id(g);
                            self.escape(id)?;
                        }
                    }
                }
                self.all_private = Some(Rc::new(private));
                self.st.all_escaped = true;
            }
            let private = self.all_private.clone().unwrap();
            for &g in private.iter() {
                if let Some(&id) = self.gid.get(&g) {
                    if self.st.objs.contains_key(&id) {
                        self.leak_pointees(id, None);
                    }
                }
            }
        }
        Ok(())
    }

    // ---- values ----------------------------------------------------------

    unsafe fn pointer(&mut self, id: ObjId, off: i64) -> LLVMValueRef {
        if let Some(&g) = self.gval.get(&id) {
            if off == 0 {
                return g;
            }
            let mut idx = [LLVMConstInt(self.i64t, off as u64, 1)];
            return LLVMBuildGEP2(self.b, self.i8t, g, idx.as_mut_ptr(), 1, c"".as_ptr());
        }
        self.address(id, off)
    }

    /// The value as an operand of an emitted instruction.
    unsafe fn mat(&mut self, v: V, ty: LLVMTypeRef) -> LLVMValueRef {
        match v {
            V::C(c) | V::R(c) => c,
            V::Q(_, c) => {
                let have = LLVMGetTypeKind(LLVMTypeOf(c));
                let want = LLVMGetTypeKind(ty);
                if have == LLVMTypeKind::LLVMPointerTypeKind && want == LLVMTypeKind::LLVMIntegerTypeKind {
                    LLVMBuildPtrToInt(self.b, c, ty, c"".as_ptr())
                } else if have == LLVMTypeKind::LLVMIntegerTypeKind && want == LLVMTypeKind::LLVMPointerTypeKind {
                    LLVMBuildIntToPtr(self.b, c, ty, c"".as_ptr())
                } else {
                    c
                }
            }
            V::P(id, off) => {
                let p = self.pointer(id, off);
                if LLVMGetTypeKind(ty) == LLVMTypeKind::LLVMIntegerTypeKind {
                    LLVMBuildPtrToInt(self.b, p, ty, c"".as_ptr())
                } else {
                    p
                }
            }
        }
    }

    unsafe fn wrap(&self, v: LLVMValueRef) -> V {
        if LLVMIsAConstant(v).is_null() {
            V::R(v)
        } else {
            V::C(v)
        }
    }

    unsafe fn opnd(&mut self, env: &HashMap<LLVMValueRef, V>, v: LLVMValueRef) -> V {
        if let Some(&x) = env.get(&v) {
            if let (V::R(r) | V::Q(_, r), false) = (x, self.exact_of.is_empty()) {
                if let Some((id, off)) = self.exact(r, 0) {
                    return V::P(id, off);
                }
            }
            return x;
        }
        if !LLVMIsAConstant(v).is_null() {
            return self.eval_const(v);
        }
        V::R(v)
    }

    /// Whether running the function can install a signal handler or start
    /// a thread: a system call that does, one whose number is not fixed,
    /// or a call through a pointer.
    unsafe fn may_async(&mut self, f: LLVMValueRef) -> bool {
        if let Some(&r) = self.async_fn.get(&f) {
            return r;
        }
        self.async_fn.insert(f, false);
        let mut r = false;
        'all: for b in ir::blocks(f) {
            for x in ir::instructions(b) {
                if LLVMGetInstructionOpcode(x) != LLVMOpcode::LLVMCall && LLVMGetInstructionOpcode(x) != LLVMOpcode::LLVMInvoke {
                    continue;
                }
                let callee = LLVMGetCalledValue(x);
                if !LLVMIsAInlineAsm(callee).is_null() {
                    let mut len = 0usize;
                    let text = LLVMGetInlineAsmAsmString(callee, &mut len);
                    let text = std::slice::from_raw_parts(text as *const u8, len);
                    if text == b"syscall" {
                        let n = LLVMGetOperand(x, 0);
                        let fixed = !LLVMIsAConstantInt(n).is_null() && !matches!(LLVMConstIntGetZExtValue(n), 13 | 56 | 435);
                        if !fixed {
                            r = true;
                            break 'all;
                        }
                    }
                    continue;
                }
                let callee = if LLVMIsAGlobalAlias(callee).is_null() { callee } else { LLVMAliasGetAliasee(callee) };
                if LLVMIsAFunction(callee).is_null() || self.may_async(callee) {
                    r = true;
                    break 'all;
                }
            }
        }
        self.async_fn.insert(f, r);
        r
    }

    /// With --hold-sigchld: a call of mix.hold.begin or mix.hold.end, both
    /// of which do nothing where there is nothing for them to do.
    /// Note on a fork (the call as emitted) what evaluation found of its
    /// two sides, for src/vfork.rs: "mix.vfork.exec", the child came to
    /// start a program holding no pipe of this program; "mix.vfork.wait",
    /// the parent did nothing the child could notice before it waited for
    /// it; "mix.vfork.bad", one of the two did otherwise on some way.
    unsafe fn vfork_mark(&mut self, at: LLVMValueRef, kind: &str) {
        let id = LLVMGetMDKindIDInContext(self.ctx, kind.as_ptr() as *const _, kind.len() as u32);
        let node = LLVMMDNodeInContext2(self.ctx, std::ptr::null_mut(), 0);
        LLVMSetMetadata(at, id, LLVMMetadataAsValue(self.ctx, node));
        if std::env::var("MIX_VFORK_WHY").is_ok() {
            eprintln!("mix: vfork: {kind} on {:?}", at);
        }
    }

    /// The parent did something its child could notice.
    unsafe fn loud(&mut self, what: &str) {
        // (The allocator changes this process's memory and no more.)
        if ["malloc", "calloc", "realloc", "free"].iter().any(|a| what.strip_prefix("a call left in place: ") == Some(*a)) {
            return;
        }
        if let Some(at) = self.st.quiet.take() {
            if std::env::var("MIX_VFORK_WHY").is_ok() {
                eprintln!("mix: vfork: the parent is not quiet: {what}");
            }
            self.vfork_mark(at, "mix.vfork.bad");
        }
    }

    unsafe fn hold_call(&mut self, begin: bool) {
        if !self.hold {
            return;
        }
        let name = if begin { c"mix.hold.begin" } else { c"mix.hold.end" };
        let fty = LLVMFunctionType(LLVMVoidTypeInContext(self.ctx), std::ptr::null_mut(), 0, 0);
        let mut f = LLVMGetNamedFunction(self.m, name.as_ptr());
        if f.is_null() {
            f = LLVMAddFunction(self.m, name.as_ptr(), fty);
        }
        LLVMBuildCall2(self.b, fty, f, std::ptr::null_mut(), 0, c"".as_ptr());
    }

    unsafe fn set_asynch(&mut self) {
        if !self.asynch && self.log_havoc > 0 {
            let at = LLVMGetLastInstruction(self.cur);
            let frame = self.va_stack.last().map(|f| ir::name(f.0)).unwrap_or_default();
            eprintln!("mix: a handler or thread may exist from here, in {} after: {}", frame, if at.is_null() { String::new() } else { ir::text(at).trim().chars().take(200).collect() });
        }
        self.asynch = true;
    }

    /// A run-time value that is an exact address after all: one learnt to
    /// be, or a fixed distance from one.
    unsafe fn exact(&mut self, r: LLVMValueRef, depth: u32) -> Option<(ObjId, i64)> {
        if let Some(&e) = self.exact_of.get(&r) {
            return Some(e);
        }
        if depth > 4 || LLVMIsAInstruction(r).is_null() {
            return None;
        }
        match LLVMGetInstructionOpcode(r) {
            LLVMOpcode::LLVMGetElementPtr => {
                let n = LLVMGetNumOperands(r) as u32;
                let idx: Vec<V> = (1..n).map(|k| V::C(LLVMGetOperand(r, k))).collect();
                if idx.iter().any(|v| const_sint(*v).is_none()) {
                    return None;
                }
                let d = self.gep_offset(LLVMGetGEPSourceElementType(r), &idx)?;
                let (id, off) = self.exact(LLVMGetOperand(r, 0), depth + 1)?;
                Some((id, off + d))
            }
            LLVMOpcode::LLVMIntToPtr | LLVMOpcode::LLVMPtrToInt | LLVMOpcode::LLVMBitCast => self.exact(LLVMGetOperand(r, 0), depth + 1),
            _ => None,
        }
    }

    /// Emit a copy of the instruction with its operands as they are now.
    unsafe fn emit(&mut self, i: LLVMValueRef, env: &HashMap<LLVMValueRef, V>, escape: bool) -> Res<LLVMValueRef> {
        let n = LLVMGetNumOperands(i) as u32;
        let mut ops = Vec::with_capacity(n as usize);
        for k in 0..n {
            let op = LLVMGetOperand(i, k);
            if LLVMValueIsBasicBlock(op) != 0 || LLVMGetTypeKind(LLVMTypeOf(op)) == LLVMTypeKind::LLVMMetadataTypeKind || !LLVMIsAInlineAsm(op).is_null() {
                ops.push(op);
                continue;
            }
            let v = self.opnd(env, op);
            if let (V::P(id, _) | V::Q(id, _), true) = (v, escape) {
                self.ensure(id)?;
                self.escape(id)?;
            }
            ops.push(self.mat(v, LLVMTypeOf(op)));
        }
        let c = LLVMInstructionClone(i);
        for (k, op) in ops.into_iter().enumerate() {
            LLVMSetOperand(c, k as u32, op);
        }
        if !LLVMIsACallInst(c).is_null() {
            // `tail` promises the call does not use its caller's stack
            // slots. Here its caller is the trace, whose slots are those
            // of every function evaluated into it.
            LLVMSetTailCallKind(c, llvm_sys::LLVMTailCallKind::LLVMTailCallKindNone);
            self.note_as_written(c);
        }
        LLVMInsertIntoBuilder(self.b, c);
        Ok(c)
    }

    /// The functions that can reach, by direct calls, a system call that
    /// makes a process or starts a program.
    unsafe fn find_starters(&mut self) {
        let fs = ir::functions(self.m);
        let mut set: HashSet<LLVMValueRef> = HashSet::new();
        let mut callers: HashMap<LLVMValueRef, Vec<LLVMValueRef>> = HashMap::new();
        for &f in &fs {
            for b in ir::blocks(f) {
                for x in ir::instructions(b) {
                    if LLVMIsACallInst(x).is_null() {
                        continue;
                    }
                    let callee = LLVMGetCalledValue(x);
                    if !LLVMIsAFunction(callee).is_null() {
                        callers.entry(callee).or_default().push(f);
                    } else if !LLVMIsAInlineAsm(callee).is_null() {
                        let mut len = 0usize;
                        let text = LLVMGetInlineAsmAsmString(callee, &mut len);
                        let text = std::slice::from_raw_parts(text as *const u8, len);
                        if text == b"syscall" {
                            let nr = LLVMGetOperand(x, 0);
                            let known = if LLVMIsAConstantInt(nr).is_null() { None } else { Some(LLVMConstIntGetZExtValue(nr)) };
                            if matches!(known, None | Some(56 | 57 | 58 | 59 | 322 | 435)) {
                                set.insert(f);
                            }
                        }
                    }
                }
            }
        }
        let mut work: Vec<LLVMValueRef> = set.iter().copied().collect();
        while let Some(f) = work.pop() {
            for &c in callers.get(&f).map(|v| v.as_slice()).unwrap_or(&[]) {
                if set.insert(c) {
                    work.push(c);
                }
            }
        }
        self.starters = Some(set);
    }

    /// A call goes into the output as it was written.
    unsafe fn note_as_written(&mut self, c: LLVMValueRef) {
        if self.in_deopt > 0 {
            return;
        }
        let callee = LLVMGetCalledValue(c);
        if LLVMIsAFunction(callee).is_null() {
            return;
        }
        if self.starters.is_none() {
            self.find_starters();
        }
        if self.starters.as_ref().unwrap().contains(&callee) {
            *self.unfollowed.entry(ir::name(callee)).or_default() += 1;
        }
    }

    // ---- memory ----------------------------------------------------------

    unsafe fn check(&mut self, id: ObjId, off: i64, size: usize) -> Res<()> {
        self.ensure(id)?;
        let o = &self.st.objs[&id];
        if o.kind == Kind::Func || off < 0 || (off as usize).checked_add(size).map_or(true, |end| end > o.bytes.len()) {
            return abort("access outside an object");
        }
        Ok(())
    }

    unsafe fn load(&mut self, id: ObjId, off: i64, ty: LLVMTypeRef) -> Res<V> {
        let size = LLVMStoreSizeOfType(self.td, ty) as usize;
        self.check(id, off, size)?;
        let at = off as usize;
        let bytes = &self.st.objs[&id].bytes[at..at + size];
        let kind = LLVMGetTypeKind(ty);
        if bytes.iter().all(|b| matches!(b, B::K(_) | B::Undef)) && size <= 16 {
            if bytes.iter().all(|b| *b == B::Undef) {
                return Ok(V::C(LLVMGetUndef(ty)));
            }
            let mut v = 0u128;
            for (k, b) in bytes.iter().enumerate() {
                if let B::K(x) = b {
                    v |= (*x as u128) << (8 * k);
                }
            }
            let bits = LLVMSizeOfTypeInBits(self.td, ty) as u32;
            let ity = LLVMIntTypeInContext(self.ctx, bits);
            let words = [v as u64, (v >> 64) as u64];
            let c = LLVMConstIntOfArbitraryPrecision(LLVMIntTypeInContext(self.ctx, 8 * size as u32), 2, words.as_ptr());
            let c = if bits < 8 * size as u32 { LLVMBuildTrunc(self.b, c, ity, c"".as_ptr()) } else { c };
            let c = match kind {
                LLVMTypeKind::LLVMIntegerTypeKind => Some(c),
                LLVMTypeKind::LLVMPointerTypeKind => Some(if v == 0 { LLVMConstNull(ty) } else { LLVMConstIntToPtr(c, ty) }),
                LLVMTypeKind::LLVMFloatTypeKind | LLVMTypeKind::LLVMDoubleTypeKind => {
                    Some(LLVMBuildBitCast(self.b, c, ty, c"".as_ptr()))
                }
                LLVMTypeKind::LLVMVectorTypeKind if LLVMGetTypeKind(LLVMGetElementType(ty)) == LLVMTypeKind::LLVMIntegerTypeKind => {
                    Some(LLVMBuildBitCast(self.b, c, ty, c"".as_ptr()))
                }
                _ => None,
            };
            if let Some(c) = c {
                if !LLVMIsAConstant(c).is_null() {
                    return Ok(V::C(c));
                }
            }
        }
        if size == 8 && matches!(kind, LLVMTypeKind::LLVMPointerTypeKind | LLVMTypeKind::LLVMIntegerTypeKind) {
            if let B::P(t, o, 0) = bytes[0] {
                if (1..8).all(|k| bytes[k] == B::P(t, o, k as u8)) {
                    return Ok(V::P(t, o));
                }
            }
        }
        if let B::R(v, 0, n) = bytes[0] {
            if n as usize == size && LLVMTypeOf(v) == ty && (1..size).all(|k| bytes[k] == B::R(v, k as u8, n)) {
                if !self.exact_of.is_empty() {
                    if let Some((id, off)) = self.exact(v, 0) {
                        return Ok(V::P(id, off));
                    }
                }
                return Ok(match self.q_of.get(&v) {
                    Some(&t) if self.st.objs.contains_key(&t) => V::Q(t, v),
                    _ => V::R(v),
                });
            }
        }
        // The running program has to be asked.
        let into = match self.st.objs[&id].points {
            Some(x) if size == 8
                && matches!(kind, LLVMTypeKind::LLVMPointerTypeKind | LLVMTypeKind::LLVMIntegerTypeKind)
                && self.st.objs[&id].bytes[at..at + size].iter().all(|b| *b == B::U)
                && self.st.objs.get(&x).map(|o| !o.dead).unwrap_or(false) =>
            {
                Some(x)
            }
            _ => None,
        };
        let mut can: Option<(u64, u64)> = None;
        if size <= 8 && (kind == LLVMTypeKind::LLVMIntegerTypeKind && LLVMGetIntTypeWidth(ty) as usize == 8 * size || kind == LLVMTypeKind::LLVMPointerTypeKind) {
            let o = &self.st.objs[&id];
            let (mut m, mut sure) = (0u64, 0u64);
            for k in 0..size {
                let (a, b) = match o.bytes[at + k] {
                    B::K(x) => (x as u64, x as u64),
                    // A byte of a run-time value some of whose bits are known.
                    B::R(v, j, _) if j < 8 => (
                        (self.maybe.get(&v).copied().unwrap_or(u64::MAX) >> (8 * j as u32)) & 0xff,
                        (self.surely.get(&v).copied().unwrap_or(0) >> (8 * j as u32)) & 0xff,
                    ),
                    _ => (0xff, 0),
                };
                m |= a << (8 * k);
                sure |= b << (8 * k);
            }
            if m == sure && kind == LLVMTypeKind::LLVMIntegerTypeKind {
                // Every bit is known.
                return Ok(V::C(LLVMConstInt(ty, m, 0)));
            }
            if size < 8 && m != (1u64 << (8 * size)) - 1 || size == 8 && m != u64::MAX || sure != 0 {
                can = Some((m, sure));
            }
        }
        self.flush(id);
        let a = self.address(id, off);
        let l = LLVMBuildLoad2(self.b, ty, a, c"".as_ptr());
        LLVMSetAlignment(l, 1);
        if let Some((m, sure)) = can {
            if std::env::var("MIX_BITS").is_ok() {
                eprintln!("mix: bits: load {} of object {id}+{off}: maybe {m:x} surely {sure:x}", ir::text(l));
            }
            self.maybe.insert(l, m);
            if sure != 0 {
                self.surely.insert(l, sure);
            }
        }
        if let Some(x) = into {
            self.q_of.insert(l, x);
        }
        if self.log_havoc > 0 && into.is_none() && kind == LLVMTypeKind::LLVMPointerTypeKind {
            let o = &self.st.objs[&id];
            eprintln!("mix: an address read from object {id} ({:?}, {} bytes, points {:?}) has no known target", o.kind, o.bytes.len(), o.points);
        }
        if size <= 255 && self.st.objs[&id].visible() {
            let new: Vec<B> = (0..size).map(|k| B::R(l, k as u8, size as u8)).collect();
            self.write(id, at, &new, false);
        }
        Ok(match into {
            Some(x) => V::Q(x, l),
            None => V::R(l),
        })
    }

    unsafe fn store(&mut self, id: ObjId, off: i64, v: V, ty: LLVMTypeRef) -> Res<()> {
        self.note = "store";
        let size = LLVMStoreSizeOfType(self.td, ty) as usize;
        self.check(id, off, size)?;
        if self.st.objs[&id].read_only {
            return abort("write to a constant");
        }
        let at = off as usize;
        match v {
            V::P(t, o) if size == 8 => {
                let new: Vec<B> = (0..8).map(|k| B::P(t, o, k)).collect();
                self.write(id, at, &new, true);
                let target = &self.st.objs[&id];
                if target.escaped {
                    self.escape(t)?;
                }
            }
            V::C(c) if !LLVMIsAUndefValue(c).is_null() => {
                self.write(id, at, &vec![B::Undef; size], false);
            }
            V::C(c) => match self.const_bytes(c, size) {
                Some(bytes) => {
                    let new: Vec<B> = bytes.into_iter().map(B::K).collect();
                    self.write(id, at, &new, true);
                }
                None => self.store_rt(id, off, c, size),
            },
            V::P(..) | V::R(_) | V::Q(..) => {
                let val = self.mat(v, ty);
                match v {
                    V::Q(t, c) if size == 8 && val == c && !self.st.objs[&id].escaped => {
                        // The place remembers what the value points into.
                        self.q_of.insert(val, t);
                    }
                    V::P(t, _) | V::Q(t, _) => self.escape(t)?,
                    _ => {}
                }
                if size <= 255 {
                    let new: Vec<B> = (0..size).map(|k| B::R(val, k as u8, size as u8)).collect();
                    if self.st.objs[&id].visible() {
                        let a = self.address(id, off);
                        let s = LLVMBuildStore(self.b, val, a);
                        LLVMSetAlignment(s, 1);
                        self.write(id, at, &new, false);
                    } else {
                        self.write(id, at, &new, true);
                    }
                } else {
                    self.store_rt(id, off, val, size);
                }
            }
        }
        Ok(())
    }

    unsafe fn store_rt(&mut self, id: ObjId, off: i64, val: LLVMValueRef, size: usize) {
        let a = self.address(id, off);
        let s = LLVMBuildStore(self.b, val, a);
        LLVMSetAlignment(s, 1);
        self.write(id, off as usize, &vec![B::U; size], false);
    }

    // ---- instructions ----------------------------------------------------

    unsafe fn insts_of(&mut self, bb: LLVMBasicBlockRef) -> Rc<Vec<LLVMValueRef>> {
        if let Some(v) = self.insts.get(&bb) {
            return v.clone();
        }
        let v = Rc::new(ir::instructions(bb));
        self.insts.insert(bb, v.clone());
        v
    }

    unsafe fn run(&mut self, f: LLVMValueRef, env: Env, depth: u32, va: Vec<(V, LLVMTypeRef)>) -> Res<Option<V>> {
        self.va_stack.push((f, Rc::new(va), Vec::new()));
        let r = self.run_frame(f, env, depth);
        let (_, _, made) = self.va_stack.pop().unwrap();
        for id in made {
            if self.st.objs.get(&id).map(|o| o.rt.is_null()).unwrap_or(false) {
                self.remove(id);
            }
        }
        r
    }

    unsafe fn run_frame(&mut self, f: LLVMValueRef, mut env: Env, depth: u32) -> Res<Option<V>> {
        let mut bb = LLVMGetEntryBasicBlock(f);
        if depth == 0 {
            // The entry block is the guard now; the body starts after it.
            bb = LLVMGetNextBasicBlock(bb);
        }
        let mut slots: Vec<ObjId> = Vec::new();
        self.next_act += 1;
        let act = self.next_act;
        match self.run_blocks(f, &mut env, bb, std::ptr::null_mut(), None, depth, &mut slots, act)? {
            End::Ret(v) => {
                for id in slots {
                    if self.st.objs.get(&id).map(|o| o.rt.is_null()).unwrap_or(false) {
                        self.remove(id);
                    }
                }
                Ok(v)
            }
            End::Reached => unreachable!(),
        }
    }

    unsafe fn apply_phis(&mut self, bb: LLVMBasicBlockRef, prev: LLVMBasicBlockRef, env: &mut Env) -> Res<usize> {
        let insts = self.insts_of(bb);
        let mut phis = Vec::new();
        for &i in insts.iter() {
            if LLVMGetInstructionOpcode(i) != LLVMOpcode::LLVMPHI {
                break;
            }
            let k = (0..LLVMCountIncoming(i)).find(|&k| LLVMGetIncomingBlock(i, k) == prev);
            let Some(k) = k else { return abort("phi without the edge taken") };
            phis.push((i, self.opnd(env, LLVMGetIncomingValue(i, k))));
        }
        let n = phis.len();
        env.extend(phis);
        Ok(n)
    }

    /// Evaluate from `bb` until the function returns or `stop` is entered.
    #[allow(clippy::too_many_arguments)]
    unsafe fn run_blocks(
        &mut self,
        f: LLVMValueRef,
        env: &mut Env,
        bb: LLVMBasicBlockRef,
        prev: LLVMBasicBlockRef,
        stop: Option<LLVMBasicBlockRef>,
        depth: u32,
        slots: &mut Vec<ObjId>,
        act: u64,
    ) -> Res<End> {
        self.next_stretch += 1;
        let stretch = self.next_stretch;
        self.stretches.push(stretch);
        let r = self.run_stretch(f, env, bb, prev, stop, depth, slots, act, stretch);
        self.stretches.pop();
        r
    }

    #[allow(clippy::too_many_arguments)]
    unsafe fn run_stretch(
        &mut self,
        f: LLVMValueRef,
        env: &mut Env,
        mut bb: LLVMBasicBlockRef,
        mut prev: LLVMBasicBlockRef,
        stop: Option<LLVMBasicBlockRef>,
        depth: u32,
        slots: &mut Vec<ObjId>,
        act: u64,
        stretch: u64,
    ) -> Res<End> {
        let mut phis_done = false;
        loop {
            let insts = self.insts_of(bb);
            let first = if let Some(k) = self.resume_at.take() {
                k
            } else if phis_done {
                insts.iter().take_while(|&&i| LLVMGetInstructionOpcode(i) == LLVMOpcode::LLVMPHI).count()
            } else {
                self.apply_phis(bb, prev, env)?
            };
            phis_done = false;
            let mut next = None;
            for (n, &i) in insts.iter().enumerate().skip(first) {
                self.steps += 1;
                if self.progress > 0 && self.steps % self.progress == 0 {
                    eprintln!(
                        "mix: {} steps, in {} at depth {}, {} branches open, {} trace blocks, {} objects, {} forks, {} loops, {} rests",
                        self.steps,
                        ir::name(f),
                        depth,
                        self.active.len(),
                        self.blocks.len(),
                        self.st.objs.len(),
                        self.forks,
                        self.rloops,
                        self.conts.len()
                    );
                    let stack: Vec<String> = self.va_stack.iter().map(|f| ir::name(f.0)).collect();
                    eprintln!("mix:   in {}", stack.join(" > "));
                }
                let r = if self.steps > self.budget {
                    abort("the evaluation budget is spent")
                } else {
                    self.dserial += 1;
                    self.dframes.push((f, insts.clone(), n, env as *const Env, self.dserial));
                    let mut flow = self.step(i, env, depth, slots);
                    self.dframes.pop();
                    if let Ok(Flow::Jump(_)) = flow {
                        // A loop that goes round this often stays a loop.
                        let seen = self.visits.entry((act, i)).or_default();
                        *seen += 1;
                        if *seen > self.loop_limit && !self.loops_of(f, bb).is_empty() {
                            flow = Ok(Flow::Long);
                        }
                    }
                    let long = matches!(flow, Ok(Flow::Long));
                    match flow {
                        Ok(Flow::Fork) | Ok(Flow::Long) => match {
                            self.nest += 1;
                            let r = self.fork(f, i, env, bb, depth, slots, act, long);
                            self.nest -= 1;
                            r
                        } {
                            Ok(Joined::At(j)) => {
                                // The arms met again; go on from there.
                                if Some(j) == stop {
                                    return Ok(End::Reached);
                                }
                                phis_done = true;
                                Ok(Flow::Jump(j))
                            }
                            Ok(Joined::Ret(v)) => Ok(Flow::Ret(v)),
                            Err(e) => Err(e),
                        },
                        other => other,
                    }
                };
                match r {
                    Ok(Flow::Next) => {
                        if let Some(c) = self.pending_split.take() {
                            // Child and parent, each to the function's end.
                            let zero = LLVMConstInt(LLVMTypeOf(c), 0, 0);
                            let is_child = LLVMBuildICmp(self.b, llvm_sys::LLVMIntPredicate::LLVMIntEQ, c, zero, c"".as_ptr());
                            let (cb, pb) = (self.new_block(), self.new_block());
                            LLVMBuildCondBr(self.b, is_child, cb, pb);
                            self.set_block(pb);
                            let pid = LLVMBuildFreeze(self.b, c, c"".as_ptr());
                            self.small.insert(pid);
                            self.positive.insert(pid);
                            self.forks += 1;
                            let mut in_child = self.st.clone();
                            in_child.children.clear();
                            in_child.is_child = true;
                            in_child.forked_at = Some(c);
                            in_child.quiet = None;
                            // One child outstanding: its end is noticed at
                            // the wait for it. With more, as written.
                            let alone = self.st.children.is_empty();
                            self.hold_call(alone);
                            self.loud("another fork");
                            if alone {
                                self.st.quiet = Some(c);
                            }
                            self.st.children.push_back(pid);
                            let outs = vec![
                                Out { state: in_child, block: cb, ret: Some(V::C(zero)), child: true, touched: HashSet::new() },
                                Out { state: self.st.clone(), block: pb, ret: Some(V::R(pid)), child: false, touched: HashSet::new() },
                            ];
                            self.nest += 1;
                            let r = self.continue_split(f, i, bb, n, outs, env, depth, slots, act);
                            self.nest -= 1;
                            return r;
                        }
                    }
                    Err(Stop::Split(outs)) => {
                        self.nest += 1;
                        let r = self.continue_split(f, i, bb, n, outs, env, depth, slots, act);
                        self.nest -= 1;
                        return r;
                    }
                    Err(Stop::Jump(to, site, value)) if to == stretch => {
                        // Back after the setjmp call, which now gives the
                        // value jumped with.
                        let at = LLVMGetInstructionParent(site);
                        let k = self.insts_of(at).iter().position(|&x| x == site).unwrap();
                        env.insert(site, V::C(LLVMConstInt(LLVMTypeOf(site), value, 0)));
                        self.resume_at = Some(k + 1);
                        *self.endings.entry("a jump back to a setjmp, followed".to_string()).or_default() += 1;
                        next = Some(at);
                        phis_done = true;
                        break;
                    }
                    Ok(Flow::Fork) => unreachable!(),
                    Ok(Flow::Jump(b)) => {
                        next = Some(b);
                        break;
                    }
                    Ok(Flow::Long) => unreachable!(),
                    Ok(Flow::Ret(v)) => {
                        if depth == 0 {
                            self.flush_all();
                            match v {
                                Some(v) => LLVMBuildRet(self.b, self.mat(v, LLVMGetReturnType(LLVMGlobalGetValueType(f)))),
                                None => LLVMBuildRetVoid(self.b),
                            };
                            *self.endings.entry("the entry returns".to_string()).or_default() += 1;
                            return Err(Stop::Halt);
                        }
                        return Ok(End::Ret(v));
                    }
                    Err(Stop::Abort(why)) if depth == 0 => {
                        self.hand_over(&insts[n..], env)?;
                        *self.endings.entry(format!("hands over to the original code: {why}")).or_default() += 1;
                        return Err(Stop::Halt);
                    }
                    Err(Stop::Abort(why)) => {
                        // The rest of this call runs as it was written.
                        *self.aborted.entry(format!("{}: {why}", ir::name(f))).or_default() += 1;
                        let v = self.finish(f, &insts, n, env);
                        return Ok(End::Ret(v));
                    }
                    Err(e) => return Err(e),
                }
            }
            let next = next.expect("block without a terminator");
            if phis_done {
                // Arrived by a merge: the phis are in `env` already.
                prev = std::ptr::null_mut();
                bb = next;
                continue;
            }
            if Some(next) == stop {
                self.apply_phis(next, bb, env)?;
                return Ok(End::Reached);
            }
            prev = bb;
            bb = next;
        }
    }

    /// The bits of `v` that can be set, within `full`.
    unsafe fn can_be(&self, v: V, full: u64) -> u64 {
        match v {
            V::C(_) => const_int(v).map(|k| k & full).unwrap_or(full),
            V::R(r) => self.maybe.get(&r).copied().unwrap_or(full) & full,
            _ => full,
        }
    }

    /// A comparison with a constant decided by which bits of the value
    /// can be set.
    unsafe fn compare_bits(&self, pred: llvm_sys::LLVMIntPredicate, a: LLVMValueRef, k: LLVMValueRef) -> Option<bool> {
        use llvm_sys::LLVMIntPredicate::*;
        let w = LLVMGetIntTypeWidth(LLVMTypeOf(k));
        let full = if w == 64 { u64::MAX } else { (1u64 << w) - 1 };
        let kz = LLVMConstIntGetZExtValue(k) & full;
        if let (Some(&(x, c)), LLVMIntULT, true) = (self.plus.get(&a), pred, kz <= 4096) {
            // x + c < k: x lies in a short run of values; none may fit.
            let px = self.maybe.get(&x).copied().unwrap_or(full) & full;
            let start = 0u64.wrapping_sub(c) & full;
            if px != full && (0..kz).all(|d| (start.wrapping_add(d) & full) & !px != 0) {
                return Some(false);
            }
        }
        if let (Some(&(x, c)), LLVMIntULT, true) = (self.plus.get(&a), pred, full - kz < 4096) {
            // x + c >= k: likewise.
            let px = self.maybe.get(&x).copied().unwrap_or(full) & full;
            let start = kz.wrapping_sub(c) & full;
            if px != full && (0..=full - kz).all(|d| (start.wrapping_add(d) & full) & !px != 0) {
                return Some(true);
            }
        }
        let p = self.maybe.get(&a).copied().unwrap_or(full) & full;
        if p == full {
            return None;
        }
        let sign = 1u64 << (w - 1);
        let unsigned = |pred| match pred {
            LLVMIntEQ if kz & !p != 0 => Some(false),
            LLVMIntNE if kz & !p != 0 => Some(true),
            LLVMIntULT if kz == 0 => Some(false),
            LLVMIntUGE if kz == 0 => Some(true),
            LLVMIntULT if p < kz => Some(true),
            LLVMIntULE if p <= kz => Some(true),
            LLVMIntUGT if p <= kz => Some(false),
            LLVMIntUGE if p < kz => Some(false),
            _ => None,
        };
        match pred {
            LLVMIntEQ | LLVMIntNE | LLVMIntULT | LLVMIntULE | LLVMIntUGT | LLVMIntUGE => unsigned(pred),
            _ if p & sign != 0 => None,
            LLVMIntSGT | LLVMIntSGE if kz & sign != 0 => Some(true),
            LLVMIntSLT | LLVMIntSLE if kz & sign != 0 => Some(false),
            LLVMIntSGT => unsigned(LLVMIntUGT),
            LLVMIntSGE => unsigned(LLVMIntUGE),
            LLVMIntSLT => unsigned(LLVMIntULT),
            LLVMIntSLE => unsigned(LLVMIntULE),
        }
    }

    /// Descriptor `new` now names what `old` names.
    fn fd_dup(&mut self, old: u64, new: u64) {
        self.st.fds.remove(&new);
        self.st.fd_fl.remove(&new);
        self.st.fd_shared.remove(&new);
        if old == new {
            return;
        }
        match self.st.pipes.get(&old).copied() {
            Some(e) => self.st.pipes.insert(new, e),
            None => self.st.pipes.remove(&new),
        };
        if let Some(e) = self.st.fds.remove(&old) {
            self.st.fds.insert(new, e);
            if let Some(fl) = self.st.fd_fl.remove(&old) {
                self.st.fd_fl.insert(new, fl);
            }
            self.st.fd_shared.insert(old, new);
        }
    }

    /// Whether the arms of a branch hold different known addresses (or one
    /// an address and another none) in the same register or stack slot.
    unsafe fn addresses_part(&self, ends: &[PathEnd]) -> bool {
        let differ = |targets: &[Option<Option<(ObjId, i64)>>]| {
            targets.iter().all(|t| t.is_some()) && targets.iter().any(|t| matches!(t, Some(Some(_)))) && targets.iter().any(|t| *t != targets[0])
        };
        for (k, _) in &ends[0].env {
            let targets: Vec<Option<Option<(ObjId, i64)>>> = ends
                .iter()
                .map(|e| match e.env.get(k) {
                    Some(V::P(id, off)) => Some(Some((*id, *off))),
                    Some(V::C(c)) if LLVMGetTypeKind(LLVMTypeOf(*c)) == LLVMTypeKind::LLVMPointerTypeKind && LLVMIsNull(*c) != 0 => Some(None),
                    _ => None,
                })
                .collect();
            if differ(&targets) {
                return true;
            }
        }
        let mut ids: Vec<ObjId> = ends.iter().flat_map(|e| e.touched.iter().copied()).collect();
        ids.sort_unstable();
        ids.dedup();
        for id in ids {
            let objs: Option<Vec<&Rc<Obj>>> = ends.iter().map(|e| e.state.objs.get(&id)).collect();
            let Some(objs) = objs else { continue };
            if objs[0].kind != Kind::Alloca || objs[0].bytes.len() > 64 || objs.iter().any(|o| o.bytes.len() != objs[0].bytes.len() || o.dead) {
                continue;
            }
            for at in (0..objs[0].bytes.len().saturating_sub(7)).step_by(8) {
                let targets: Vec<Option<Option<(ObjId, i64)>>> = objs
                    .iter()
                    .map(|o| match o.bytes[at] {
                        B::P(t, off, 0) if (1..8).all(|j| o.bytes[at + j] == B::P(t, off, j as u8)) => Some(Some((t, off))),
                        B::K(0) if (1..8).all(|j| o.bytes[at + j] == B::K(0)) => Some(None),
                        _ => None,
                    })
                    .collect();
                if differ(&targets) {
                    return true;
                }
            }
        }
        false
    }

    /// Go on after instruction `n` of `bb` once for each side of a fork, to
    /// the function's end.
    #[allow(clippy::too_many_arguments)]
    unsafe fn continue_split(
        &mut self,
        f: LLVMValueRef,
        i: LLVMValueRef,
        bb: LLVMBasicBlockRef,
        n: usize,
        outs: Vec<Out>,
        env: &mut Env,
        depth: u32,
        slots: &mut Vec<ObjId>,
        act: u64,
    ) -> Res<End> {
        let mut done: Vec<Out> = Vec::new();
        let mut kept: Option<Vec<ObjId>> = None;
        for o in outs {
            self.st = o.state;
            self.set_block(o.block);
            self.touched.push(o.touched);
            let mut penv = env.clone();
            if let Some(v) = o.ret {
                penv.insert(i, v);
            }
            let mut pslots = slots.clone();
            self.resume_at = Some(n + 1);
            let r = self.run_blocks(f, &mut penv, bb, std::ptr::null_mut(), None, depth, &mut pslots, act);
            self.resume_at = None;
            let touched = self.touched.pop().unwrap();
            match r {
                Ok(End::Ret(v)) => {
                    done.push(Out { state: self.st.clone(), block: self.cur, ret: v, child: o.child, touched });
                    kept = Some(pslots);
                }
                Ok(End::Reached) => unreachable!(),
                Err(Stop::Halt) => {}
                Err(Stop::Split(sub)) => {
                    for mut s in sub {
                        s.touched.extend(touched.iter().copied());
                        s.child |= o.child;
                        done.push(s);
                    }
                }
                Err(e) => return Err(e),
            }
        }
        match done.len() {
            0 => Err(Stop::Halt),
            1 => {
                let o = done.pop().unwrap();
                self.st = o.state;
                self.set_block(o.block);
                if let Some(t) = self.touched.last_mut() {
                    t.extend(o.touched);
                }
                if let Some(s) = kept {
                    *slots = s;
                }
                Ok(End::Ret(o.ret))
            }
            _ => Err(Stop::Split(done)),
        }
    }

    /// Leave the trace: write memory out, emit the rest of the block as it
    /// stands, and let its terminator enter the original blocks.
    unsafe fn hand_over(&mut self, rest: &[LLVMValueRef], env: &mut Env) -> Res<()> {
        self.flush_all();
        for &i in rest {
            let c = self.emit(i, env, true)?;
            self.flush_all();
            env.insert(i, V::R(c));
        }
        Ok(())
    }

    unsafe fn step(&mut self, i: LLVMValueRef, env: &mut HashMap<LLVMValueRef, V>, depth: u32, slots: &mut Vec<ObjId>) -> Res<Flow> {
        use LLVMOpcode::*;
        let op = LLVMGetInstructionOpcode(i);
        let val = match op {
            LLVMBr => {
                if LLVMIsConditional(i) == 0 {
                    return Ok(Flow::Jump(LLVMValueAsBasicBlock(LLVMGetOperand(i, 0))));
                }
                let c = self.opnd(env, LLVMGetCondition(i));
                if LLVMGetSuccessor(i, 0) == LLVMGetSuccessor(i, 1) {
                    return Ok(Flow::Jump(LLVMGetSuccessor(i, 0)));
                }
                return match const_int(c) {
                    Some(c) => Ok(Flow::Jump(LLVMGetSuccessor(i, if c != 0 { 0 } else { 1 }))),
                    None if matches!(c, V::C(_)) => abort("a branch on an undefined value"),
                    None => Ok(Flow::Fork),
                };
            }
            LLVMSwitch => {
                let c = self.opnd(env, LLVMGetOperand(i, 0));
                let Some(c) = const_int(c) else {
                    if matches!(c, V::C(_)) {
                        return abort("a switch on an undefined value");
                    }
                    return Ok(Flow::Fork);
                };
                let mut dest = LLVMGetSwitchDefaultDest(i);
                let n = LLVMGetNumOperands(i) as u32;
                let mut k = 2;
                while k + 1 < n {
                    if LLVMConstIntGetZExtValue(LLVMGetOperand(i, k)) == c {
                        dest = LLVMValueAsBasicBlock(LLVMGetOperand(i, k + 1));
                        break;
                    }
                    k += 2;
                }
                return Ok(Flow::Jump(dest));
            }
            LLVMRet => {
                return Ok(Flow::Ret(if LLVMGetNumOperands(i) == 0 {
                    None
                } else {
                    Some(self.opnd(env, LLVMGetOperand(i, 0)))
                }));
            }
            LLVMUnreachable => {
                LLVMBuildUnreachable(self.b);
                *self.endings.entry("reaches code marked unreachable".to_string()).or_default() += 1;
                return Err(Stop::Halt);
            }
            LLVMAlloca => {
                if depth == 0 {
                    return abort("a stack slot of run-time size in the entry");
                }
                let n = self.opnd(env, LLVMGetOperand(i, 0));
                let Some(n) = const_int(n) else { return abort("a stack slot of unknown size") };
                let size = LLVMABISizeOfType(self.td, LLVMGetAllocatedType(i)) * n;
                let id = self.fresh();
                self.insert(id, Obj::new(Kind::Alloca, vec![B::Undef; size as usize], std::ptr::null_mut(), LLVMGetAlignment(i), false));
                slots.push(id);
                V::P(id, 0)
            }
            LLVMLoad => {
                let a = self.opnd(env, LLVMGetOperand(i, 0));
                match a {
                    V::P(id, off) if LLVMGetVolatile(i) == 0 || !self.asynch || self.own_local(id) => self.load(id, off, LLVMTypeOf(i))?,
                    V::P(id, off) if self.guard_volatile && LLVMGetTypeKind(LLVMTypeOf(i)) == LLVMTypeKind::LLVMIntegerTypeKind => {
                        // A handler may have written here. What the program
                        // itself last stored is expected; where memory holds
                        // something else, the program goes on as written.
                        let expected = match self.load(id, off, LLVMTypeOf(i))? {
                            V::C(k) => const_int(V::C(k)),
                            _ => None,
                        };
                        if self.st.objs[&id].rt.is_null() && self.st.objs[&id].kind != Kind::Global {
                            self.materialize(id);
                        }
                        self.flush(id);
                        let held = match self.load(id, off, LLVMTypeOf(i))? {
                            V::R(r) if LLVMTypeOf(r) == LLVMTypeOf(i) => Some(r),
                            _ => None,
                        };
                        let c = self.emit(i, env, false)?;
                        match (expected, held) {
                            (Some(k), _) => self.assume(c, k),
                            (None, Some(r)) => {
                                self.settle();
                                let differs = LLVMBuildICmp(self.b, llvm_sys::LLVMIntPredicate::LLVMIntNE, c, r, c"".as_ptr());
                                self.unless(differs, Some(V::R(c)));
                                V::R(r)
                            }
                            (None, None) => V::R(c),
                        }
                    }
                    V::Q(id, _) => {
                        // Somewhere in one object: only it has to be current,
                        // and a pointer read from it may be any it holds.
                        self.ensure(id)?;
                        self.flush(id);
                        if LLVMStoreSizeOfType(self.td, LLVMTypeOf(i)) >= 8 {
                            self.leak_pointees(id, None);
                        }
                        V::R(self.emit(i, env, false)?)
                    }
                    _ => {
                        self.flush_all();
                        V::R(self.emit(i, env, true)?)
                    }
                }
            }
            LLVMStore => {
                let v = self.opnd(env, LLVMGetOperand(i, 0));
                let a = self.opnd(env, LLVMGetOperand(i, 1));
                match a {
                    V::P(id, off) if LLVMGetVolatile(i) == 0 || !self.asynch || self.own_local(id) || self.guard_volatile => {
                        self.store(id, off, v, LLVMTypeOf(LLVMGetOperand(i, 0)))?;
                        if LLVMGetVolatile(i) != 0 {
                            // Memory has it at once, for code that comes
                            // back by a jump.
                            if self.st.objs[&id].rt.is_null() {
                                self.materialize(id);
                            }
                            self.flush(id);
                            // And as a volatile store, which the compiler
                            // keeps where a jump back can see it.
                            let ty = LLVMTypeOf(LLVMGetOperand(i, 0));
                            let val = self.mat(v, ty);
                            let a = self.address(id, off);
                            let st = LLVMBuildStore(self.b, val, a);
                            LLVMSetVolatile(st, 1);
                            LLVMSetAlignment(st, 1);
                        }
                    }
                    V::Q(id, _) => {
                        // Somewhere in one object: that object is unknown after.
                        self.ensure(id)?;
                        if let V::P(t, _) | V::Q(t, _) = v {
                            self.ensure(t)?;
                            self.escape(t)?;
                        }
                        self.flush(id);
                        self.emit(i, env, false)?;
                        self.wipe(id, None);
                    }
                    _ => {
                        self.flush_all();
                        self.emit(i, env, true)?;
                        self.havoc();
                    }
                }
                return Ok(Flow::Next);
            }
            LLVMAtomicRMW | LLVMAtomicCmpXchg => {
                // It reads and writes the one place it is given.
                let place = match self.opnd(env, LLVMGetOperand(i, 0)) {
                    V::P(id, _) | V::Q(id, _) => Some(id),
                    _ => None,
                };
                for k in 1..LLVMGetNumOperands(i) as u32 {
                    if let V::P(t, _) | V::Q(t, _) = self.opnd(env, LLVMGetOperand(i, k)) {
                        self.ensure(t)?;
                        self.escape(t)?;
                    }
                }
                match place {
                    Some(id) => {
                        self.ensure(id)?;
                        self.flush(id);
                        let c = self.emit(i, env, false)?;
                        self.wipe(id, None);
                        V::R(c)
                    }
                    None => {
                        self.flush_all();
                        let c = self.emit(i, env, true)?;
                        self.havoc();
                        V::R(c)
                    }
                }
            }
            LLVMCall => match self.call(i, env, depth)? {
                Some(v) => v,
                None => return Ok(Flow::Next),
            },
            LLVMInvoke | LLVMIndirectBr | LLVMResume | LLVMLandingPad | LLVMVAArg | LLVMCallBr => {
                return abort("an instruction the evaluator does not model");
            }
            _ => {
                let mut v = self.compute(i, op, env)?;
                // Which bits of the result can be set.
                if let (V::R(r), true) = (v, LLVMGetTypeKind(LLVMTypeOf(i)) == LLVMTypeKind::LLVMIntegerTypeKind && LLVMGetIntTypeWidth(LLVMTypeOf(i)) <= 64) {
                    if matches!(op, LLVMAnd | LLVMOr | LLVMXor | LLVMShl | LLVMLShr | LLVMAShr | LLVMTrunc | LLVMZExt | LLVMSExt | LLVMMul | LLVMAdd | LLVMFreeze | LLVMPtrToInt) {
                        let w = LLVMGetIntTypeWidth(LLVMTypeOf(i));
                        let full = if w == 64 { u64::MAX } else { (1u64 << w) - 1 };
                        let x = LLVMGetOperand(i, 0);
                        let a = self.opnd(env, x);
                        let aw = if LLVMGetTypeKind(LLVMTypeOf(x)) == LLVMTypeKind::LLVMIntegerTypeKind { LLVMGetIntTypeWidth(LLVMTypeOf(x)).min(64) } else { 64 };
                        let afull = if aw == 64 { u64::MAX } else { (1u64 << aw) - 1 };
                        let pa = self.can_be(a, afull);
                        let b = if LLVMGetNumOperands(i) > 1 { Some(self.opnd(env, LLVMGetOperand(i, 1))) } else { None };
                        let kb = b.and_then(|b| const_int(b));
                        let pb = b.map(|b| self.can_be(b, full)).unwrap_or(full);
                        let p = match op {
                            LLVMAnd => Some(pa & pb),
                            LLVMOr | LLVMXor => Some(pa | pb),
                            LLVMShl => kb.filter(|k| *k < 64).map(|k| (pa << k) & full),
                            LLVMLShr => kb.filter(|k| *k < 64).map(|k| pa >> k),
                            LLVMAShr if pa >> (w - 1) == 0 => kb.filter(|k| *k < 64).map(|k| pa >> k),
                            LLVMTrunc => Some(pa & full),
                            LLVMZExt | LLVMFreeze | LLVMPtrToInt => Some(pa),
                            LLVMSExt if pa >> (aw - 1) == 0 => Some(pa),
                            LLVMMul => kb.and_then(|k| {
                                // A sum of shifted copies that do not overlap.
                                let mut all = 0u64;
                                for bit in 0..w {
                                    if (k >> bit) & 1 == 1 {
                                        let part = (pa << bit) & full;
                                        if pa.leading_zeros() < bit && (pa << bit) >> bit != pa && w == 64 || all & part != 0 {
                                            return None;
                                        }
                                        all |= part;
                                    }
                                }
                                Some(all)
                            }),
                            _ => None,
                        };
                        // Which are certainly set.
                        let sa = match a {
                            V::C(_) => const_int(a).unwrap_or(0),
                            V::R(x) => self.surely.get(&x).copied().unwrap_or(0),
                            _ => 0,
                        } & afull;
                        let sb = match b {
                            Some(V::C(k)) => const_int(V::C(k)).unwrap_or(0),
                            Some(V::R(x)) => self.surely.get(&x).copied().unwrap_or(0),
                            _ => 0,
                        } & full;
                        let sure = match op {
                            LLVMAnd => sa & sb,
                            LLVMOr => sa | sb,
                            LLVMShl => kb.filter(|k| *k < 64).map(|k| (sa << k) & full).unwrap_or(0),
                            LLVMLShr => kb.filter(|k| *k < 64).map(|k| sa >> k).unwrap_or(0),
                            LLVMTrunc => sa & full,
                            LLVMZExt | LLVMFreeze | LLVMPtrToInt => sa,
                            _ => 0,
                        };
                        if let Some(p) = p {
                            if p == 0 {
                                v = V::C(LLVMConstInt(LLVMTypeOf(i), 0, 0));
                            } else if p == sure {
                                // Every bit that can be set is set.
                                v = V::C(LLVMConstInt(LLVMTypeOf(i), sure, 0));
                            } else {
                                if p != full {
                                    self.maybe.insert(r, p);
                                }
                                if sure != 0 {
                                    self.surely.insert(r, sure);
                                }
                            }
                        }
                        if let (LLVMAnd, V::R(x), Some(k)) = (op, a, kb) {
                            // Masking off only bits that cannot be set.
                            if pa & !k == 0 && pa != afull {
                                v = V::R(x);
                            }
                        }
                        if let (LLVMAdd, V::R(x), Some(k)) = (op, a, kb) {
                            self.plus.insert(r, (x, k & full));
                        }
                    }
                }
                // (int)x written as a shift up and back: x itself, where
                // x is known to fit.
                if op == LLVMAShr && LLVMGetTypeKind(LLVMTypeOf(i)) == LLVMTypeKind::LLVMIntegerTypeKind {
                    let sh = match (v, self.opnd(env, LLVMGetOperand(i, 0)), const_int(self.opnd(env, LLVMGetOperand(i, 1)))) {
                        (V::R(_), V::R(sh), Some(32)) => sh,
                        _ => std::ptr::null_mut(),
                    };
                    if !sh.is_null()
                        && !LLVMIsAInstruction(sh).is_null()
                        && LLVMGetInstructionOpcode(sh) == LLVMShl
                        && LLVMGetIntTypeWidth(LLVMTypeOf(sh)) == 64
                        && !LLVMIsAConstantInt(LLVMGetOperand(sh, 1)).is_null()
                        && LLVMConstIntGetZExtValue(LLVMGetOperand(sh, 1)) == 32
                        && self.small.contains(&LLVMGetOperand(sh, 0))
                    {
                        v = V::R(LLVMGetOperand(sh, 0));
                    }
                }
                // The low 32 bits of a value that fits in them.
                if op == LLVMAnd && LLVMGetTypeKind(LLVMTypeOf(i)) == LLVMTypeKind::LLVMIntegerTypeKind {
                    if let (V::R(_), V::R(a), Some(0xffff_ffff)) = (v, self.opnd(env, LLVMGetOperand(i, 0)), const_int(self.opnd(env, LLVMGetOperand(i, 1)))) {
                        if self.small.contains(&a) {
                            v = V::R(a);
                        }
                    }
                }
                if let (LLVMTrunc | LLVMZExt | LLVMSExt, V::R(r)) = (op, v) {
                    if let V::R(a) = self.opnd(env, LLVMGetOperand(i, 0)) {
                        if self.small.contains(&a) && LLVMGetIntTypeWidth(LLVMTypeOf(i)) >= 32 {
                            self.small.insert(r);
                            let root = self.root_of.get(&a).copied().unwrap_or(a);
                            self.root_of.insert(r, root);
                            if self.positive.contains(&a) {
                                self.positive.insert(r);
                            }
                        }
                    }
                }
                v
            }
        };
        let val = match (val, self.tail) {
            (V::P(id, off), Some((v, len, aux))) if id == v && off >= len => V::P(aux, off - len),
            _ => val,
        };
        env.insert(i, val);
        Ok(Flow::Next)
    }

    unsafe fn compute(&mut self, i: LLVMValueRef, op: LLVMOpcode, env: &HashMap<LLVMValueRef, V>) -> Res<V> {
        use LLVMOpcode::*;
        let n = LLVMGetNumOperands(i) as u32;
        let vs: Vec<V> = (0..n).map(|k| self.opnd(env, LLVMGetOperand(i, k))).collect();
        let ty = LLVMTypeOf(i);
        let e = c"".as_ptr();
        let bit = |x: bool| V::C(LLVMConstInt(LLVMInt1TypeInContext(self.ctx), x as u64, 0));
        match op {
            LLVMAdd | LLVMFAdd | LLVMSub | LLVMFSub | LLVMMul | LLVMFMul | LLVMUDiv | LLVMSDiv | LLVMFDiv | LLVMURem
            | LLVMSRem | LLVMFRem | LLVMShl | LLVMLShr | LLVMAShr | LLVMAnd | LLVMOr | LLVMXor => match (vs[0], vs[1]) {
                (V::C(a), V::C(b)) => return Ok(self.wrap(LLVMBuildBinOp(self.b, op, a, b, e))),
                (V::P(id, off), k @ V::C(_)) | (k @ V::C(_), V::P(id, off)) if op == LLVMAdd => {
                    if let Some(k) = const_sint(k) {
                        return Ok(V::P(id, off + k));
                    }
                }
                (V::P(id, off), k @ V::C(_)) if op == LLVMSub => {
                    if let Some(k) = const_sint(k) {
                        return Ok(V::P(id, off - k));
                    }
                }
                (V::P(a, x), V::P(b, y)) if op == LLVMSub && a == b => {
                    return Ok(V::C(LLVMConstInt(ty, (x - y) as u64, 1)));
                }
                // One operand settles it, whatever the other is.
                (V::C(k), _) | (_, V::C(k))
                    if LLVMGetTypeKind(ty) == LLVMTypeKind::LLVMIntegerTypeKind
                        && ((matches!(op, LLVMAnd | LLVMMul) && LLVMIsNull(k) != 0 && LLVMIsAConstantInt(k) == k)
                            || (op == LLVMOr && k == LLVMConstAllOnes(ty))) =>
                {
                    return Ok(V::C(k));
                }
                (V::P(id, _) | V::Q(id, _), k @ V::C(_)) if op == LLVMAnd && matches!(const_int(k), Some(m) if m < 4096) => {
                    // The low bits of an address: how it is aligned.
                    self.ensure(id)?;
                    if let (V::P(_, off), Some(mask)) = (vs[0], const_int(k)) {
                        let align = self.st.objs[&id].align as u64;
                        if mask < align {
                            return Ok(V::C(LLVMConstInt(ty, off as u64 & mask, 0)));
                        }
                    }
                    return Ok(V::R(self.emit(i, env, false)?));
                }
                (V::P(id, off), k @ V::C(_)) if op == LLVMXor && const_int(k) == Some(u64::MAX) && LLVMGetIntTypeWidth(ty) == 64 => {
                    // -address - 1: half of a difference of two addresses,
                    // as the compiler writes x - y - 1.
                    self.ensure(id)?;
                    let r = self.emit(i, env, false)?;
                    self.inv_of.insert(r, (id, off, -1));
                    return Ok(V::R(r));
                }
                (V::C(z), V::P(id, off)) if op == LLVMSub && LLVMIsNull(z) != 0 => {
                    self.ensure(id)?;
                    let r = self.emit(i, env, false)?;
                    self.inv_of.insert(r, (id, off, 0));
                    return Ok(V::R(r));
                }
                (V::P(a, x), V::R(r)) | (V::R(r), V::P(a, x)) if op == LLVMAdd && matches!(self.inv_of.get(&r), Some(&(b, _, _)) if b == a) => {
                    let (_, y, k) = self.inv_of[&r];
                    return Ok(V::C(LLVMConstInt(ty, (x - y + k) as u64, 1)));
                }
                (V::P(a, x), V::P(b, y)) if op == LLVMXor && a != b => {
                    // Two addresses compared bit by bit, as for how they
                    // are aligned: a number, not an address.
                    self.ensure(a)?;
                    self.ensure(b)?;
                    let r = self.emit(i, env, false)?;
                    self.xor_of.insert(r, (a, x, b, y));
                    return Ok(V::R(r));
                }
                (V::R(r), k @ V::C(_)) if op == LLVMAnd && self.xor_of.contains_key(&r) => {
                    let (a, x, b, y) = self.xor_of[&r];
                    if let (Some(mask), Some(oa), Some(ob)) = (const_int(k), self.st.objs.get(&a), self.st.objs.get(&b)) {
                        if mask < (oa.align as u64).min(ob.align as u64) {
                            return Ok(V::C(LLVMConstInt(ty, (x ^ y) as u64 & mask, 0)));
                        }
                    }
                }
                (V::P(id, off), k @ V::C(_)) if op == LLVMAnd => {
                    self.ensure(id)?;
                    let align = self.st.objs[&id].align as u64;
                    if let Some(mask) = const_int(k) {
                        if mask < align {
                            return Ok(V::C(LLVMConstInt(ty, off as u64 & mask, 0)));
                        }
                        if (!mask).wrapping_add(1) <= align && (!mask).wrapping_add(1).is_power_of_two() {
                            return Ok(V::P(id, off & mask as i64));
                        }
                    }
                }
                _ => {}
            },
            LLVMICmp => {
                use LLVMIntPredicate::*;
                let pred = LLVMGetICmpPredicate(i);
                let by = |a: i64, b: i64| match pred {
                    LLVMIntEQ => a == b,
                    LLVMIntNE => a != b,
                    LLVMIntUGT | LLVMIntSGT => a > b,
                    LLVMIntUGE | LLVMIntSGE => a >= b,
                    LLVMIntULT | LLVMIntSLT => a < b,
                    LLVMIntULE | LLVMIntSLE => a <= b,
                };
                // An address written as a number: null, or a marker such
                // as (void *)-1, which is where no object is.
                unsafe fn marker(v: V) -> Option<u64> {
                    let V::C(c) = v else { return None };
                    if LLVMGetTypeKind(LLVMTypeOf(c)) != LLVMTypeKind::LLVMPointerTypeKind {
                        return None;
                    }
                    if LLVMIsNull(c) != 0 {
                        return Some(0);
                    }
                    if !LLVMIsAConstantExpr(c).is_null() && LLVMGetConstOpcode(c) == LLVMOpcode::LLVMIntToPtr {
                        let n = LLVMGetOperand(c, 0);
                        if !LLVMIsAConstantInt(n).is_null() {
                            return Some(LLVMConstIntGetZExtValue(n));
                        }
                    }
                    None
                }
                unsafe fn object(v: V) -> bool {
                    match v {
                        V::P(..) | V::Q(..) => true,
                        V::C(c) => !LLVMIsAGlobalValue(c).is_null(),
                        V::R(_) => false,
                    }
                }
                let nowhere = |n: u64| n < 4096 || n >= u64::MAX - 4095;
                match (marker(vs[0]), marker(vs[1])) {
                    (Some(a), Some(b)) => match pred {
                        LLVMIntEQ => return Ok(bit(a == b)),
                        LLVMIntNE => return Ok(bit(a != b)),
                        LLVMIntUGT => return Ok(bit(a > b)),
                        LLVMIntUGE => return Ok(bit(a >= b)),
                        LLVMIntULT => return Ok(bit(a < b)),
                        LLVMIntULE => return Ok(bit(a <= b)),
                        _ => {}
                    },
                    (Some(n), None) | (None, Some(n)) if nowhere(n) && (object(vs[0]) || object(vs[1])) => {
                        // An object lies above null and below the markers.
                        let marker_first = marker(vs[0]).is_some();
                        let object_less = n >= 4096;
                        let less = object_less != marker_first;
                        match pred {
                            LLVMIntEQ => return Ok(bit(false)),
                            LLVMIntNE => return Ok(bit(true)),
                            LLVMIntULT | LLVMIntULE => return Ok(bit(less)),
                            LLVMIntUGT | LLVMIntUGE => return Ok(bit(!less)),
                            _ => {}
                        }
                    }
                    _ => {}
                }
                // A value some of whose bits cannot be set.
                if let (V::R(a), V::C(k)) = (vs[0], vs[1]) {
                    if !LLVMIsAConstantInt(k).is_null() && LLVMGetIntTypeWidth(LLVMTypeOf(k)) <= 64 {
                        if let Some(b) = self.compare_bits(pred, a, k) {
                            return Ok(bit(b));
                        }
                    }
                }
                // A process id or the like lies in [0, 2^31).
                if let (V::R(a), V::C(k)) = (vs[0], vs[1]) {
                    if self.small.contains(&a) && !LLVMIsAConstantInt(k).is_null() {
                        let k = LLVMConstIntGetSExtValue(k);
                        let out = if k < 0 {
                            match pred {
                                LLVMIntEQ | LLVMIntSLT | LLVMIntSLE | LLVMIntUGT | LLVMIntUGE => Some(false),
                                LLVMIntNE | LLVMIntSGT | LLVMIntSGE | LLVMIntULT | LLVMIntULE => Some(true),
                            }
                        } else if k == 0 {
                            match pred {
                                LLVMIntSLT | LLVMIntULT => Some(false),
                                LLVMIntSGE | LLVMIntUGE => Some(true),
                                LLVMIntEQ | LLVMIntSLE | LLVMIntULE if self.positive.contains(&a) => Some(false),
                                LLVMIntNE | LLVMIntSGT | LLVMIntUGT if self.positive.contains(&a) => Some(true),
                                _ => None,
                            }
                        } else {
                            None
                        };
                        if let Some(b) = out {
                            return Ok(bit(b));
                        }
                    }
                }
                match (vs[0], vs[1]) {
                    (V::C(a), V::C(b)) => return Ok(self.wrap(LLVMBuildICmp(self.b, pred, a, b, e))),
                    (V::R(a), V::R(b)) if a == b => return Ok(bit(by(0, 0))),
                    (V::R(a), V::R(b)) if self.root_of.get(&a).unwrap_or(&a) == self.root_of.get(&b).unwrap_or(&b) && self.small.contains(&a) && self.small.contains(&b) => {
                        return Ok(bit(by(0, 0)))
                    }
                    (V::P(a, x), V::P(b, y)) if a == b => return Ok(bit(by(x, y))),
                    (V::P(..), V::P(..)) if pred == LLVMIntEQ => return Ok(bit(false)),
                    (V::P(..), V::P(..)) if pred == LLVMIntNE => return Ok(bit(true)),
                    (V::P(..) | V::Q(..), V::C(c)) if LLVMIsNull(c) != 0 => match pred {
                        LLVMIntEQ | LLVMIntULE | LLVMIntULT => return Ok(bit(false)),
                        LLVMIntNE | LLVMIntUGT | LLVMIntUGE => return Ok(bit(true)),
                        _ => {}
                    },
                    (V::C(c), V::P(..) | V::Q(..)) if LLVMIsNull(c) != 0 => match pred {
                        LLVMIntEQ | LLVMIntUGE | LLVMIntUGT => return Ok(bit(false)),
                        LLVMIntNE | LLVMIntULT | LLVMIntULE => return Ok(bit(true)),
                        _ => {}
                    },
                    _ => {}
                }
            }
            LLVMFCmp => {
                if let (V::C(a), V::C(b)) = (vs[0], vs[1]) {
                    return Ok(self.wrap(LLVMBuildFCmp(self.b, LLVMGetFCmpPredicate(i), a, b, e)));
                }
            }
            LLVMInsertElement => {
                if let (V::C(a), V::C(b), V::C(c)) = (vs[0], vs[1], vs[2]) {
                    return Ok(self.wrap(LLVMBuildInsertElement(self.b, a, b, c, e)));
                }
            }
            LLVMExtractElement => {
                if let (V::C(a), V::C(b)) = (vs[0], vs[1]) {
                    return Ok(self.wrap(LLVMBuildExtractElement(self.b, a, b, e)));
                }
            }
            LLVMTrunc | LLVMZExt | LLVMSExt | LLVMFPToUI | LLVMFPToSI | LLVMUIToFP | LLVMSIToFP | LLVMFPTrunc
            | LLVMFPExt | LLVMPtrToInt | LLVMIntToPtr | LLVMBitCast | LLVMAddrSpaceCast => match vs[0] {
                V::C(a) if op == LLVMBitCast && vector_bits(a).is_some() && LLVMGetTypeKind(ty) == LLVMTypeKind::LLVMIntegerTypeKind => {
                    return Ok(V::C(LLVMConstInt(ty, vector_bits(a).unwrap(), 0)));
                }
                V::C(a) => return Ok(self.wrap(LLVMBuildCast(self.b, op, a, ty, e))),
                V::P(..) if matches!(op, LLVMIntToPtr | LLVMBitCast) => return Ok(vs[0]),
                V::P(..) if op == LLVMPtrToInt && LLVMGetIntTypeWidth(ty) == 64 => return Ok(vs[0]),
                _ => {}
            },
            LLVMGetElementPtr => {
                let source = LLVMGetGEPSourceElementType(i);
                match vs[0] {
                    V::P(id, off) => {
                        if let Some(d) = self.gep_offset(source, &vs[1..]) {
                            return Ok(V::P(id, off + d));
                        }
                    }
                    V::C(base) if vs[1..].iter().all(|v| matches!(v, V::C(_))) => {
                        let mut idx: Vec<LLVMValueRef> = vs[1..].iter().map(|v| if let V::C(c) = v { *c } else { unreachable!() }).collect();
                        return Ok(self.wrap(LLVMBuildGEP2(self.b, source, base, idx.as_mut_ptr(), idx.len() as u32, e)));
                    }
                    _ => {}
                }
            }
            LLVMSelect => {
                if let Some(c) = const_int(vs[0]) {
                    return Ok(if c != 0 { vs[1] } else { vs[2] });
                }
            }
            LLVMFreeze => {
                if !matches!(vs[0], V::R(_)) && !matches!(vs[0], V::C(c) if !LLVMIsAUndefValue(c).is_null()) {
                    return Ok(vs[0]);
                }
            }
            LLVMExtractValue => {
                if let V::C(a) = vs[0] {
                    let k = *LLVMGetIndices(i);
                    if LLVMGetNumIndices(i) == 1 {
                        return Ok(self.wrap(LLVMBuildExtractValue(self.b, a, k, e)));
                    }
                }
            }
            _ => {}
        }
        // A pointer into an object stays one through address arithmetic.
        let base = |v: V| match v {
            V::P(id, _) | V::Q(id, _) => Some(id),
            _ => None,
        };
        let bases: Vec<ObjId> = vs.iter().filter_map(|v| base(*v)).collect();
        if bases.len() == 1 || (bases.len() == 2 && bases[0] == bases[1]) {
            let id = bases[0];
            let keeps = match op {
                LLVMGetElementPtr | LLVMPtrToInt | LLVMIntToPtr | LLVMBitCast | LLVMFreeze => base(vs[0]).is_some(),
                LLVMAdd | LLVMOr | LLVMAnd => bases.len() == 1,
                LLVMSub => base(vs[0]).is_some() && bases.len() == 1,
                LLVMSelect => base(vs[0]).is_none() && bases.len() == 2,
                _ => false,
            };
            let plain = matches!(op, LLVMICmp) || (op == LLVMSub && bases.len() == 2);
            if keeps && (op != LLVMPtrToInt || LLVMGetIntTypeWidth(ty) == 64) {
                self.ensure(id)?;
                return Ok(V::Q(id, self.emit(i, env, false)?));
            }
            if plain {
                // Comparing or subtracting addresses in one object tells
                // nothing about where the object is.
                self.ensure(id)?;
                return Ok(V::R(self.emit(i, env, false)?));
            }
        }
        Ok(V::R(self.emit(i, env, true)?))
    }

    // ---- calls -----------------------------------------------------------

    unsafe fn call(&mut self, i: LLVMValueRef, env: &mut HashMap<LLVMValueRef, V>, depth: u32) -> Res<Option<V>> {
        let callee = LLVMGetCalledValue(i);
        let nargs = LLVMGetNumArgOperands(i);
        let void = LLVMGetTypeKind(LLVMTypeOf(i)) == LLVMTypeKind::LLVMVoidTypeKind;
        let ret = |c: LLVMValueRef| if void { None } else { Some(V::R(c)) };
        if !LLVMIsAInlineAsm(callee).is_null() {
            // An empty body with one operand in and out only hides a value
            // from the compiler.
            let mut len = 0usize;
            let text = LLVMGetInlineAsmAsmString(callee, &mut len);
            if len == 0 && nargs == 1 && LLVMTypeOf(LLVMGetOperand(i, 0)) == LLVMTypeOf(i) {
                return Ok(Some(self.opnd(env, LLVMGetOperand(i, 0))));
            }
            let text = std::slice::from_raw_parts(text as *const u8, len);
            if text == b"mov %fs:0,$0" && nargs == 0 {
                // The thread pointer (x86-64): one thread is assumed.
                if let Some((id, off)) = self.tp_exact {
                    if std::env::var("MIX_TRACK").as_deref() == Ok("tp") {
                        self.tracked = Some(id);
                        let what = match self.st.objs.get(&id).and_then(|o| o.bytes.get(off as usize + 168)) {
                            Some(B::K(_)) => "a number",
                            Some(B::P(..)) => "an address",
                            Some(B::R(..)) => "a run-time value",
                            Some(B::U) => "unknown",
                            Some(_) => "undefined",
                            None => "outside",
                        };
                        if self.tp_said != what {
                            self.tp_said = what;
                            let stack: Vec<String> = self.va_stack.iter().map(|f| ir::name(f.0)).collect();
                            eprintln!("mix: track: the thread's locale is {what} (object {id} at {off}{}); in {}", if self.in_deopt > 0 { ", on a path as written" } else { "" }, stack.join(" > "));
                        }
                    }
                    return Ok(Some(V::P(id, off)));
                }
                self.tp_asm = i;
                self.ensure(self.tp_id)?;
                if std::env::var("MIX_TRACK").as_deref() == Ok("tp") {
                    let id = self.tp_id;
                    self.tracked = Some(id);
                    let what = match self.st.objs.get(&id).and_then(|o| o.bytes.get(TP_BASE as usize + 168)) {
                        Some(B::K(_)) => "a number",
                        Some(B::P(..)) => "an address",
                        Some(B::R(..)) => "a run-time value",
                        Some(B::U) => "unknown",
                        Some(_) => "undefined",
                        None => "outside",
                    };
                    if self.tp_said != what {
                        self.tp_said = what;
                        let stack: Vec<String> = self.va_stack.iter().map(|f| ir::name(f.0)).collect();
                        eprintln!("mix: track: the thread's locale is {what}{}; in {}", if self.in_deopt > 0 { ", on a path as written" } else { "" }, stack.join(" > "));
                    }
                }
                return Ok(Some(V::P(self.tp_id, TP_BASE)));
            }
            let args: Vec<V> = (0..nargs).map(|k| self.opnd(env, LLVMGetOperand(i, k))).collect();
            return self.assembly(i, text, &args, env);
        }
        let f = match self.opnd(env, callee) {
            V::P(id, 0) if self.gval.get(&id).map(|g| !LLVMIsAFunction(*g).is_null()).unwrap_or(false) => self.gval[&id],
            _ => {
                let c = self.leave(i, env, None, "a call through a pointer known only at run time")?;
                return Ok(ret(c));
            }
        };
        let name = ir::name(f);
        let args: Vec<V> = (0..nargs).map(|k| self.opnd(env, LLVMGetOperand(i, k))).collect();
        if LLVMGetIntrinsicID(f) != 0 {
            return self.intrinsic(i, &name, &args, env);
        }
        if nargs == 3 && LLVMCountBasicBlocks(f) == 0 && ["memcpy", "memmove", "memset"].contains(&name.as_str()) {
            // The C library's own, in assembly: as the intrinsics, and
            // they return where they wrote.
            let as_intrinsic = format!("llvm.{name}.");
            if matches!(args[0], V::P(..)) && const_int(args[2]).is_some() && (name == "memset" || matches!(args[1], V::P(..))) {
                if name != "memset" || const_int(args[1]).is_some() {
                    self.intrinsic(i, &as_intrinsic, &args, env)?;
                    return Ok(Some(args[0]));
                }
            }
        }
        if let Some(v) = self.allocator(i, &name, &args, env)? {
            return Ok(v);
        }
        if let Some(v) = self.string_known(i, name.trim_start_matches("__"), &args)? {
            return Ok(Some(v));
        }
        if std::env::var("MIX_STR").is_ok() && (name.starts_with("str") || name.contains("mem")) {
            let show: Vec<String> = args
                .iter()
                .map(|a| match a {
                    V::P(id, off) => {
                        let Some(o) = self.st.objs.get(id) else { return format!("P({},{}) not loaded", id, off) };
                        let b: Vec<String> = o.bytes.iter().skip((*off).max(0) as usize).take(6).map(|b| match b {
                            B::K(c) => format!("{:02x}", c),
                            B::P(..) => "P".into(),
                            B::R(..) => "R".into(),
                            B::U => "U".into(),
                            _ => "?".into(),
                        }).collect();
                        format!("P({},{}) {:?} len {} [{}]", id, off, o.kind, o.bytes.len(), b.join(" "))
                    }
                    V::C(_) => "C".into(),
                    V::R(_) => "R".into(),
                    V::Q(id, _) => format!("Q({})", id),
                })
                .collect();
            eprintln!("mix: str: {} not known: {}", name, show.join("; "));
        }
        if let Some(v) = self.string_function(i, name.trim_start_matches("__"), &args, env)? {
            return Ok(Some(v));
        }
        if ["__clock_gettime", "clock_gettime"].contains(&name.as_str()) && args.len() == 2 {
            // It may go through the kernel's own code in the process (the
            // vDSO), which writes the time and nothing else.
            let r = self.reach_of(f);
            let tame = Rc::new(Reach { globals: r.globals.clone(), all: false });
            self.tame = true;
            let c = self.leave(i, env, Some(tame), &name);
            self.tame = false;
            return Ok(ret(c?));
        }
        if ["longjmp", "_longjmp", "siglongjmp"].contains(&name.as_str()) && args.len() == 2 {
            // To a setjmp evaluated in a call still in progress, with no
            // run-time branch entered since: evaluation goes on there.
            if let (V::P(id, off), Some(value)) = (args[0], const_int(args[1])) {
                let i64t = self.i64t;
                let known = self.st.objs.get(&id).map_or(false, |o| !o.all_unknown && off >= 0 && off as usize + 8 <= o.bytes.len());
                if known {
                    if let Ok(V::R(mark)) = self.load(id, off, i64t) {
                        if let Some(&(stretch, nest, site)) = self.jumps.get(&mark) {
                            if nest == self.nest && self.stretches.contains(&stretch) && self.in_deopt == 0 {
                                let value = if value as u32 == 0 { 1 } else { value as u32 as u64 };
                                return Err(Stop::Jump(stretch, site, value));
                            }
                        }
                    }
                }
            }
        }
        if ["setjmp", "_setjmp", "sigsetjmp"].contains(&name.as_str()) && LLVMGetTypeKind(LLVMTypeOf(i)) == LLVMTypeKind::LLVMIntegerTypeKind {
            // The first return is the one evaluated on. Where the call
            // returns again, by a jump back, the program goes on as it was
            // written: memory holds all that was done until then, since
            // every call left in the program finds it up to date.
            let ids: Vec<ObjId> = self.st.objs.iter().filter(|(_, o)| o.rt.is_null() && !o.dead && o.kind != Kind::Func && o.kind != Kind::Global).map(|(id, _)| *id).collect();
            for id in ids {
                self.materialize(id);
            }
            self.flush_all();
            let c = self.emit(i, env, true)?;
            for a in &args {
                if let V::P(id, _) | V::Q(id, _) = a {
                    self.wipe(*id, None);
                }
            }
            self.loud(&format!("a call left in place: {}", name));
            *self.residual.entry(name.to_string()).or_default() += 1;
            let v = self.assume(c, 0);
            // What the buffer now holds is read back and kept as its mark:
            // a longjmp on a buffer that still holds it comes back here.
            // (Not where the signal mask is saved with it.)
            let plain = name != "sigsetjmp" || matches!(args.get(1).and_then(|v| const_int(*v)), Some(0));
            if let (true, Some(&V::P(id, off)), Some(&stretch)) = (plain, args.first(), self.stretches.last()) {
                let i64t = self.i64t;
                if let Ok(V::R(mark)) = self.load(id, off, i64t) {
                    self.jumps.insert(mark, (stretch, self.nest, i));
                }
            }
            return Ok(Some(v));
        }
        if name == "__set_thread_area" && args.len() == 1 && LLVMCountBasicBlocks(f) == 0 {
            // The C library sets the thread pointer (x86-64: to the value
            // given). From here on the two are the same address.
            let c = self.leave(i, env, Some(Rc::new(Reach { globals: Vec::new(), all: false })), &name)?;
            match args[0] {
                V::P(id, off) => self.tp_exact = Some((id, off)),
                V::R(v) | V::Q(_, v) => {
                    self.ensure(self.tp_id)?;
                    self.exact_of.insert(v, (self.tp_id, TP_BASE));
                }
                V::C(_) => {}
            }
            return Ok(ret(c));
        }
        if LLVMCountBasicBlocks(f) == 0 {
            let c = self.leave(i, env, Some(Rc::new(Reach { globals: Vec::new(), all: false })), &name)?;
            return Ok(ret(c));
        }
        // The C library (musl) runs constructors and destructors through
        // tables the linker lays out. The module is taken to be the whole
        // program, so its own lists are those tables.
        if (name == "__libc_start_init" || name == "libc_start_init") && nargs == 0 {
            self.table(c"llvm.global_ctors", depth)?;
            return Ok(None);
        }
        if (name == "__libc_exit_fini" || name == "libc_exit_fini") && nargs == 0 {
            self.table(c"llvm.global_dtors", depth)?;
            return Ok(None);
        }
        if self.watch.iter().any(|w| *w == name) {
            let line = self.describe_call(&name, &args);
            self.calls.push(line);
        }
        if ir::has_fn_attr(f, self.k_returns_twice) || ["__sigsetjmp", "vfork"].contains(&name.as_str()) {
            return abort("a call that returns twice");
        }
        let fty = LLVMGlobalGetValueType(f);
        if depth >= MAX_DEPTH || self.steps > self.budget || LLVMCountParams(f) > nargs {
            let reach = self.reach_of(f);
            let c = self.leave(i, env, Some(reach), &name)?;
            return Ok(ret(c));
        }

        let mut inner = HashMap::new();
        let named = LLVMCountParams(f);
        for k in 0..named {
            inner.insert(LLVMGetParam(f, k), args[k as usize]);
        }
        let va = if LLVMIsFunctionVarArg(fty) != 0 {
            (named..nargs).map(|k| (args[k as usize], LLVMTypeOf(LLVMGetOperand(i, k)))).collect()
        } else {
            Vec::new()
        };
        // Where the call's course hangs mostly on what is not known,
        // evaluating it only copies it: the call is left instead, here and
        // wherever the function is called again with arguments known to the same extent.
        let key = (f, args.iter().map(|a| match a {
            V::C(c) => *c as usize,
            V::P(..) => 1,
            V::R(_) | V::Q(..) => 0,
        }).collect::<Vec<usize>>());
        if self.not_worth.contains(&key) {
            let r = self.reach_of(f);
            let c = self.leave(i, env, Some(r), &name)?;
            return Ok(ret(c));
        }
        // A function that calls itself again on the same known objects,
        // past a branch the build could not decide, makes its progress on
        // what is not known: unfolding it copies it level after level.
        // The call is left. (Arguments that are not known pointers do not
        // tell two such calls apart: a quoting routine that calls itself
        // with another style would be unfolded once per style, each time.)
        let same: Vec<(u8, usize, i64)> = args.iter().map(|a| match a {
            V::P(o, off) => (1u8, *o as usize, *off),
            V::C(_) | V::R(_) | V::Q(..) => (0, 0, 0),
        }).collect();
        if self.why.iter().any(|w| *w == name) {
            eprintln!("mix: why: call {} depth {} forks {} args {:?}", name, depth, self.hforks, same);
        }
        if self.same_again > 0 {
            let mut earlier = self.running.iter().filter(|(g, k, _)| *g == f && *k == same);
            if let Some(&(_, _, forks_then)) = earlier.next() {
                if earlier.count() as u64 + 1 >= self.same_again && self.hforks > forks_then {
                    let r = self.reach_of(f);
                    let c = self.leave(i, env, Some(r), &name)?;
                    return Ok(ret(c));
                }
            }
        }
        let mark = self.trace_mark();
        let before = self.st.clone();
        let (steps0, merges0, wasted0, forks0) = (self.steps, self.merges, self.wasted, self.hforks);
        self.frame_id += 1;
        let frame = self.frame_id;
        self.frames.push((frame, steps0, forks0, wasted0));
        self.running.push((f, same, forks0));
        let r = self.run(f, inner, depth + 1, va);
        self.running.pop();
        self.frames.pop();
        let r = match r {
            Err(Stop::GiveUp(id)) if id == frame => {
                self.trace_rollback(mark);
                self.st = before;
                self.merges = merges0;
                self.hforks = forks0;
                self.wasted = wasted0 + (self.steps - steps0);
                self.not_worth.insert(key);
                if std::env::var("MIX_GIVEUP").is_ok() {
                    let stack: Vec<String> = self.va_stack.iter().map(|f| ir::name(f.0)).collect();
                    eprintln!("mix: given up in progress: {} at depth {} after {} steps; in {}", name, depth, self.steps - steps0, stack.join(" > "));
                }
                *self.aborted.entry(format!("{name}: its course is not known")).or_default() += 1;
                let r = self.reach_of(f);
                let c = self.leave(i, env, Some(r), &name)?;
                return Ok(ret(c));
            }
            r => r,
        };
        // Work on calls that were given up inside this one does not count.
        let merges = self.merges - merges0;
        let steps = (self.steps - steps0) - (self.wasted - wasted0);
        if r.is_ok() && self.worth > 0 && merges >= self.worth_min && steps / merges < self.worth {
            self.trace_rollback(mark);
            self.st = before;
            self.merges = merges0;
            self.hforks = forks0;
            self.wasted = wasted0 + (self.steps - steps0);
            self.not_worth.insert(key);
            if std::env::var("MIX_GIVEUP").is_ok() {
                let stack: Vec<String> = self.va_stack.iter().map(|f| ir::name(f.0)).collect();
                eprintln!("mix: given up afterwards: {} at depth {} after {} steps, {} merges; in {}", name, depth, steps, merges, stack.join(" > "));
            }
            *self.aborted.entry(format!("{name}: its course is not known")).or_default() += 1;
            let r = self.reach_of(f);
            let c = self.leave(i, env, Some(r), &name)?;
            return Ok(ret(c));
        }
        r
    }

    /// Inline assembly. The C library's system calls and atomic operations
    /// (x86-64 Linux) are understood; one thread is assumed.
    unsafe fn assembly(&mut self, i: LLVMValueRef, text: &[u8], args: &[V], env: &HashMap<LLVMValueRef, V>) -> Res<Option<V>> {
        self.note = "assembly";
        let void = LLVMGetTypeKind(LLVMTypeOf(i)) == LLVMTypeKind::LLVMVoidTypeKind;
        let ret = |c: LLVMValueRef| if void { None } else { Some(V::R(c)) };
        if text == b"hlt" {
            // The C library's way to crash.
            self.flush_all();
            self.emit(i, env, false)?;
            LLVMBuildUnreachable(self.b);
            *self.endings.entry("crashes on purpose".to_string()).or_default() += 1;
            return Err(Stop::Halt);
        }
        // Bit scans of a known value.
        if let (Some(x), false) = (args.first().and_then(|v| const_int(*v)), void) {
            if x != 0 && args.len() == 1 && LLVMGetTypeKind(LLVMTypeOf(i)) == LLVMTypeKind::LLVMIntegerTypeKind {
                if text == b"bsf $1,$0" {
                    return Ok(Some(V::C(LLVMConstInt(LLVMTypeOf(i), x.trailing_zeros() as u64, 0))));
                }
                if text == b"bsr $1,$0 ; xor $$63,$0" {
                    return Ok(Some(V::C(LLVMConstInt(LLVMTypeOf(i), x.leading_zeros() as u64, 0))));
                }
            }
        }
        if text == b"pause" {
            return Ok(None);
        }
        // Atomic operations on a known place.
        if let (Some(&V::P(id, off)), false) = (args.first(), void) {
            let ty = LLVMTypeOf(i);
            let size = LLVMStoreSizeOfType(self.td, ty) as usize;
            let int = LLVMGetTypeKind(ty) == LLVMTypeKind::LLVMIntegerTypeKind;
            let known = |ev: &mut Ev| -> Option<u64> {
                ev.ensure(id).ok()?;
                let o = &ev.st.objs[&id];
                if off < 0 || off as usize + size > o.bytes.len() || size > 8 {
                    return None;
                }
                let mut v = 0u64;
                for k in 0..size {
                    match o.bytes[off as usize + k] {
                        B::K(x) => v |= (x as u64) << (8 * k),
                        _ => return None,
                    }
                }
                Some(v)
            };
            let mask = if size >= 8 { u64::MAX } else { (1u64 << (8 * size)) - 1 };
            if text == b"lock ; cmpxchg $3, $1" && args.len() == 3 && int {
                if let (Some(old), Some(want)) = (known(self), const_int(args[1])) {
                    if old == want & mask {
                        self.store(id, off, args[2], ty)?;
                    }
                    return Ok(Some(V::C(LLVMConstInt(ty, old, 0))));
                }
            }
            if text == b"xchg $0, $1" && args.len() == 2 && int {
                let old = self.load(id, off, ty)?;
                self.store(id, off, args[1], ty)?;
                return Ok(Some(old));
            }
            if text == b"lock ; xadd $0, $1" && args.len() == 2 && int {
                if let (Some(old), Some(add)) = (known(self), const_int(args[1])) {
                    self.store(id, off, V::C(LLVMConstInt(ty, old.wrapping_add(add) & mask, 0)), ty)?;
                    return Ok(Some(V::C(LLVMConstInt(ty, old, 0))));
                }
            }
        }
        let number = if text == b"syscall" && !args.is_empty() { const_int(args[0]) } else { None };
        // What a parent may do between a fork and the wait for that
        // child without the child being able to tell: its own signal
        // actions and mask, its own ids, a futex of its own memory (the
        // C library lets waiters on its locks go after a fork), and the
        // wait.
        if text == b"syscall" && !matches!(number, Some(13 | 14 | 39 | 61 | 110 | 186 | 202 | 247)) && number != Some(57) {
            self.loud(&format!("system call {number:?}"));
        }
        // System calls that write nothing into the program's memory, and
        // those that write through pointers found in what they are given.
        const QUIET: &[u64] = &[
            1, 2, 3, 8, 9, 10, 11, 12, 20, 28, 32, 33, 39, 57, 58, 59, 60, 62, 74, 77, 80, 82, 83, 84, 86, 87, 88, 90, 92, 95, 102, 104, 107,
            108, 110, 111, 186, 200, 202, 218, 231, 234, 257, 258, 263, 273, 292,
        ];
        // (rt_sigaction writes the old action it is handed and no more;
        // that a handler may now run is `asynch`.)
        const DEEP: &[u64] = &[16, 19, 47, 56, 295, 299, 327];
        // prctl requests that set something read what they are given.
        let sets = number == Some(157) && matches!(args.get(1).and_then(|v| const_int(*v)), Some(1 | 4 | 8 | 15 | 35 | 36 | 38));
        let quiet = sets || matches!(number, Some(n) if QUIET.contains(&n));
        let query = number == Some(13) && matches!(args.get(2), Some(V::C(k)) if LLVMIsNull(*k) != 0 || const_int(V::C(*k)) == Some(0));
        // A new process with its own copy of memory (fork): nothing here
        // is written by it, and no second flow runs in this memory.
        let forks = number == Some(57)
            || (number == Some(56)
                && matches!(args.get(1).and_then(|v| const_int(*v)), Some(fl) if fl & 0x100 == 0)
                && args.get(2).and_then(|v| const_int(*v)) == Some(0));
        if text == b"syscall" && !query && !forks && !matches!(number, Some(n) if n != 13 && n != 56 && n != 435) {
            // rt_sigaction, clone, clone3, or a call not known.
            self.set_asynch();
        }
        let mut wild = text == b"syscall" && !forks && !matches!(number, Some(n) if !DEEP.contains(&n));
        if number == Some(16) && matches!(args.get(2).and_then(|v| const_int(*v)), Some(0x5400..=0x5460)) {
            // A terminal request writes at most what it is handed.
            wild = false;
        }
        let pointers: Vec<(u32, ObjId)> = args
            .iter()
            .enumerate()
            .filter_map(|(k, v)| match v {
                V::P(id, _) | V::Q(id, _) => Some((k as u32, *id)),
                _ => None,
            })
            .collect();
        let memory = text == b"syscall" || !pointers.is_empty() || args.iter().enumerate().any(|(k, v)| {
            matches!(v, V::R(_)) && LLVMGetTypeKind(LLVMTypeOf(LLVMGetOperand(i, k as u32))) == LLVMTypeKind::LLVMPointerTypeKind
        });
        if !memory {
            // Registers only.
            let c = self.emit(i, env, false)?;
            return Ok(ret(c));
        }
        if text != b"syscall" && args.iter().any(|v| matches!(v, V::R(_))) && pointers.is_empty() {
            wild = true;
        }
        for &(_, id) in &pointers {
            self.ensure(id)?;
            if wild {
                self.escape(id)?;
            }
            // What is handed over is read where it stands: give it its
            // place before what was written to it is written out.
            let o = &self.st.objs[&id];
            if o.rt.is_null() && !o.dead && o.kind != Kind::Func && o.kind != Kind::Global {
                self.materialize(id);
            }
        }
        // A call on the descriptor of a file whose content is given.
        let fd_root: Option<u64> = match args.get(1).and_then(|v| const_int(*v)) {
            Some(k) if text == b"syscall" && self.st.fds.contains_key(&k) => Some(k),
            _ => None,
        };
        // Where a read puts what it reads.
        let mut read_into: Option<Vec<(ObjId, i64, u64)>> = None;
        if fd_root.is_some() {
            let ptrt = self.ptrt;
            let i64t = self.i64t;
            read_into = match (number, &args[..]) {
                (Some(0), [_, _, V::P(b, o), n, ..]) => const_int(*n).map(|n| vec![(*b, *o, n)]),
                (Some(19), [_, _, V::P(iov, ioff), cnt, ..]) => match const_int(*cnt) {
                    Some(cnt) if cnt <= 8 => {
                        let mut out = Some(Vec::new());
                        for j in 0..cnt as i64 {
                            let base = self.load(*iov, ioff + 16 * j, ptrt).ok();
                            let len = self.load(*iov, ioff + 16 * j + 8, i64t).ok().and_then(|v| const_int(v));
                            match (base, len, &mut out) {
                                (Some(V::P(b, o)), Some(n), Some(v)) => v.push((b, o, n)),
                                (Some(V::C(_)), Some(0), Some(_)) => {}
                                _ => out = None,
                            }
                        }
                        out
                    }
                    _ => None,
                },
                _ => None,
            };
            if matches!(number, Some(0 | 19)) && read_into.is_none() {
                // A read the model cannot follow: the position is lost.
                self.st.fds.remove(&fd_root.unwrap());
            }
        }
        if read_into.is_some() {
            wild = false;
            for (b, _, _) in read_into.clone().unwrap() {
                self.ensure(b)?;
                let o = &self.st.objs[&b];
                if o.rt.is_null() && !o.dead && o.kind != Kind::Func && o.kind != Kind::Global {
                    self.materialize(b);
                }
            }
        }
        // Which argument names a file, and the name as it is now.
        let names: Option<usize> = match number {
            Some(2 | 4 | 6 | 21 | 59 | 89) => Some(1),
            Some(257 | 262 | 269 | 439) => Some(2),
            _ => None,
        };
        let named = match names.and_then(|k| args.get(k).copied()) {
            Some(v) => self.known_bytes(v, None, true),
            None => None,
        };
        self.flush_all();
        // A hold ends before the program starts another, or waits for a
        // signal, and after it has waited for a child.
        if matches!(number, Some(34 | 59 | 128 | 130 | 270 | 271 | 322)) {
            self.hold_call(false);
        }
        let c = self.emit(i, env, false)?;
        if matches!(number, Some(61 | 247)) {
            self.hold_call(false);
        }
        let what = match number {
            Some(n) => format!("system call {n}"),
            None => "inline assembly".to_string(),
        };
        *self.residual.entry(what).or_default() += 1;
        if wild {
            self.havoc();
        } else if !quiet {
            let kind = ir::attr_kind("elementtype");
            for &(k, id) in &pointers {
                // The name of a file is only read.
                if Some(k as usize) == names {
                    continue;
                }
                // What it is given directly is all it writes.
                let at = match args[k as usize] {
                    V::P(_, off) => Some(off),
                    _ => None,
                };
                let a = LLVMGetCallSiteEnumAttribute(i, k + 1, kind);
                // How much the kernel writes through this argument.
                let arg = |n: usize| args.get(n).and_then(|v| const_int(*v)).map(|n| n as usize);
                let known = match (number, k) {
                    (Some(0 | 17), 2) => arg(3),
                    (Some(4 | 5 | 6), 2) | (Some(262), 3) | (Some(61), 4) => Some(144),
                    (Some(118 | 120), 1..=3) | (Some(61), 2) => Some(4),
                    (Some(228), 2) | (Some(96), 1) | (Some(97), 2) | (Some(302), 4) => Some(16),
                    (Some(14), 3) | (Some(22 | 293), 1) => Some(8),
                    (Some(13), 3) => Some(32),
                    (Some(63), 1) => Some(390),
                    (Some(79), 1) => arg(2),
                    (Some(89), 2) => arg(3),
                    (Some(267), 3) => arg(4),
                    (Some(16), 3) => match arg(2) {
                        Some(0x5401) => Some(36),
                        Some(0x5413) => Some(8),
                        Some(0x540f | 0x541b) => Some(4),
                        _ => None,
                    },
                    _ => None,
                };
                let size = if !a.is_null() {
                    Some(LLVMStoreSizeOfType(self.td, LLVMGetTypeAttributeValue(a)) as usize)
                } else {
                    known
                };
                match (at, size) {
                    (Some(off), Some(size)) if off >= 0 => self.wipe(id, Some((off as usize, off as usize + size))),
                    _ => self.wipe(id, None),
                }
            }
        }
        if let (Some(n), true) = (number, LLVMGetTypeKind(LLVMTypeOf(i)) == LLVMTypeKind::LLVMIntegerTypeKind) {
            // The descriptor table: which numbers are in use.
            let opened_before = self.st.fdt.clone();
            let k_arg = |k: usize| args.get(k).and_then(|v| const_int(*v));
            if let Some(old) = k_arg(1) {
                if let Some(&to) = self.st.fd_shared.get(&old) {
                    let harmless = n == 72 && matches!(k_arg(2), Some(1 | 2 | 3));
                    if n == 3 {
                        self.st.fd_shared.remove(&old);
                    } else if !harmless {
                        self.st.fds.remove(&to);
                        self.st.fd_shared.remove(&old);
                    }
                }
            }
            // A write of a known length is expected to take all of it. A
            // short write or an error goes on as the program was written.
            let i64t = self.i64t;
            let whole = match n {
                1 => k_arg(3),
                20 => match (args.get(2).copied(), k_arg(3)) {
                    (Some(V::P(id, off)), Some(count)) if count <= 16 => {
                        let mut sum = Some(0u64);
                        for j in 0..count as i64 {
                            let len = self.load(id, off + 16 * j + 8, i64t).ok().and_then(|v| const_int(v));
                            sum = match (sum, len) {
                                (Some(s), Some(l)) => Some(s + l),
                                _ => None,
                            };
                        }
                        sum
                    }
                    _ => None,
                },
                _ => None,
            };
            if let Some(whole) = whole {
                return Ok(Some(self.assume(c, whole)));
            }
            // A read is expected not to fail: an error (an interruption
            // among them) goes on as the program was written. What it
            // gives is then a count within what was asked for.
            if n == 0 {
                // From a pipe whose writer was run while specializing, and
                // which nothing here can still write to: what that wrote,
                // then the end. Count and bytes are checked.
                let from = match (k_arg(1), self.st.fdt.is_some() && !self.st.is_child) {
                    (Some(fd), true) => match self.st.pipes.get(&fd) {
                        Some(&(pipe, false)) if !self.st.pipes.values().any(|&e| e == (pipe, true)) => Some(pipe),
                        _ => None,
                    },
                    _ => None,
                };
                if let (Some(pipe), Some(V::P(buf, off)), Some(room)) = (from, args.get(2).copied(), k_arg(3)) {
                    if let Some(out) = self.pipe_out.get(&pipe).cloned() {
                        let pos = self.st.pipe_pos.get(&pipe).copied().unwrap_or(0);
                        let rest = &out[pos.min(out.len())..];
                        if rest.is_empty() {
                            return Ok(Some(self.assume(c, 0)));
                        }
                        if rest.len() as u64 <= room && rest.len() <= 1024 && off >= 0 && self.check(buf, off, rest.len()).is_ok() && !self.st.objs[&buf].read_only {
                            self.settle();
                            let i8t = LLVMInt8TypeInContext(self.ctx);
                            let mut odd = LLVMBuildICmp(self.b, llvm_sys::LLVMIntPredicate::LLVMIntNE, c, LLVMConstInt(LLVMTypeOf(c), rest.len() as u64, 0), c"".as_ptr());
                            for (j, &byte) in rest.iter().enumerate() {
                                let at = self.address(buf, off + j as i64);
                                let l = LLVMBuildLoad2(self.b, i8t, at, c"".as_ptr());
                                let ne = LLVMBuildICmp(self.b, llvm_sys::LLVMIntPredicate::LLVMIntNE, l, LLVMConstInt(i8t, byte as u64, 0), c"".as_ptr());
                                odd = LLVMBuildOr(self.b, odd, ne, c"".as_ptr());
                            }
                            self.unless(odd, Some(V::R(c)));
                            let bytes: Vec<B> = rest.iter().map(|x| B::K(*x)).collect();
                            self.write(buf, off as usize, &bytes, false);
                            self.st.pipe_pos.insert(pipe, out.len());
                            return Ok(Some(V::C(LLVMConstInt(LLVMTypeOf(c), rest.len() as u64, 0))));
                        }
                    }
                }
                self.settle();
                let failed = LLVMBuildICmp(self.b, llvm_sys::LLVMIntPredicate::LLVMIntSLT, c, LLVMConstInt(LLVMTypeOf(c), 0, 0), c"".as_ptr());
                self.unless(failed, Some(V::R(c)));
                let most = k_arg(3).unwrap_or(i64::MAX as u64).min(i64::MAX as u64);
                let bits = if most == 0 { 0 } else { u64::MAX >> most.leading_zeros() };
                self.maybe.insert(c, bits);
            }
            if let Some(table) = opened_before.clone() {
                let lowest = |from: u64, t: &im_rc::OrdSet<u64>| (from..).find(|k| !t.contains(k)).unwrap();
                match n {
                    3 => {
                        match k_arg(1) {
                            Some(fd) => {
                                let mut t = table.clone();
                                t.remove(&fd);
                                self.st.fdt = Some(t);
                                self.st.pipes.remove(&fd);
                            }
                            None => self.st.fdt = None,
                        }
                    }
                    33 | 292 => match (k_arg(1), k_arg(2)) {
                        (Some(old), Some(new)) if table.contains(&old) && (old != new || n == 33) => {
                            let v = self.assume(c, new);
                            let mut t = table.clone();
                            t.insert(new);
                            self.st.fdt = Some(t);
                            self.fd_dup(old, new);
                            return Ok(Some(v));
                        }
                        _ => self.st.fdt = None,
                    },
                    32 => match k_arg(1) {
                        Some(old) if table.contains(&old) => {
                            let k = lowest(0, &table);
                            let v = self.assume(c, k);
                            let mut t = table.clone();
                            t.insert(k);
                            self.st.fdt = Some(t);
                            self.fd_dup(old, k);
                            return Ok(Some(v));
                        }
                        _ => self.st.fdt = None,
                    },
                    72 => match (k_arg(1), k_arg(2), k_arg(3)) {
                        (Some(old), Some(0 | 1030), Some(min)) if table.contains(&old) => {
                            let k = lowest(min, &table);
                            let v = self.assume(c, k);
                            let mut t = table.clone();
                            t.insert(k);
                            self.st.fdt = Some(t);
                            self.fd_dup(old, k);
                            return Ok(Some(v));
                        }
                        // Asked about a number that is not open.
                        (Some(fd), Some(1 | 3), _) if !table.contains(&fd) => {
                            let v = self.assume(c, (-9i64) as u64);
                            return Ok(Some(v));
                        }
                        (_, Some(0 | 1030), _) | (_, None, _) => self.st.fdt = None,
                        _ => {}
                    },
                    22 | 293 => match args.get(1).copied() {
                        Some(V::P(buf, off)) if off >= 0 && self.check(buf, off, 8).is_ok() && !self.st.objs[&buf].read_only => {
                            // Two numbers, written where the call was told.
                            let k1 = lowest(0, &table);
                            let mut t = table.clone();
                            t.insert(k1);
                            let k2 = lowest(0, &t);
                            t.insert(k2);
                            self.settle();
                            let i32t = LLVMInt32TypeInContext(self.ctx);
                            let mut odd = LLVMBuildICmp(self.b, llvm_sys::LLVMIntPredicate::LLVMIntNE, c, LLVMConstInt(LLVMTypeOf(c), 0, 0), c"".as_ptr());
                            for (j, k) in [(0i64, k1), (4, k2)] {
                                let at = self.address(buf, off + j);
                                let l = LLVMBuildLoad2(self.b, i32t, at, c"".as_ptr());
                                LLVMSetAlignment(l, 1);
                                let ne = LLVMBuildICmp(self.b, llvm_sys::LLVMIntPredicate::LLVMIntNE, l, LLVMConstInt(i32t, k, 0), c"".as_ptr());
                                odd = LLVMBuildOr(self.b, odd, ne, c"".as_ptr());
                            }
                            self.unless(odd, Some(V::R(c)));
                            let bytes: Vec<B> = (k1 as u32).to_le_bytes().iter().chain((k2 as u32).to_le_bytes().iter()).map(|x| B::K(*x)).collect();
                            self.write(buf, off as usize, &bytes, false);
                            self.st.fdt = Some(t);
                            self.st.fds.remove(&k1);
                            self.st.fds.remove(&k2);
                            self.next_pipe += 1;
                            self.st.pipes.insert(k1, (self.next_pipe, false));
                            self.st.pipes.insert(k2, (self.next_pipe, true));
                            return Ok(Some(V::C(LLVMConstInt(LLVMTypeOf(c), 0, 0))));
                        }
                        _ => self.st.fdt = None,
                    },
                    // Opens are predicted below, where the path is known.
                    2 | 257 | 85 | 437 => self.st.fdt = None,
                    41 | 43 | 288 | 53 | 213 | 291 | 284 | 290 | 253 | 294 | 283 | 282 | 289 | 319 | 425 | 434 | 436 => self.st.fdt = None,
                    _ => {}
                }
            }
            if opened_before.is_some() && self.st.fdt.is_none() && !matches!(n, 2 | 257 | 85) && std::env::var("MIX_FDT").is_ok() {
                let stack: Vec<String> = self.va_stack.iter().rev().take(4).map(|f| ir::name(f.0)).collect();
                eprintln!("mix: fdt: lost at system call {n} in {}", stack.join(" < "));
            }
            // A wait that blocks, with one child outstanding: it is that
            // child the call reports (checked); its status is not known.
            if n == 61 && self.st.children.len() == 1 && args.get(3).and_then(|v| const_int(*v)).map(|o| o & 1 == 0).unwrap_or(false) {
                let pid = self.st.children[0];
                let any = match args.get(1) {
                    Some(V::R(a)) => self.root_of.get(a).unwrap_or(a) == self.root_of.get(&pid).unwrap_or(&pid),
                    Some(v) => const_int(*v).map(|k| k as i64 == -1).unwrap_or(false),
                    None => false,
                };
                if any && LLVMTypeOf(c) == LLVMTypeOf(pid) {
                    if let Some(at) = self.st.quiet.take() {
                        self.vfork_mark(at, "mix.vfork.wait");
                    }
                    self.settle();
                    let differs = LLVMBuildICmp(self.b, llvm_sys::LLVMIntPredicate::LLVMIntNE, c, pid, c"".as_ptr());
                    self.unless(differs, Some(V::R(c)));
                    self.st.children.clear();
                    // The child is expected to have exited (not to have
                    // been killed or stopped): its status is its exit code
                    // in the second byte and no more. Checked.
                    if let (Some(V::P(so, soff)), true) = (args.get(2).copied(), self.exits_expected) {
                        if soff >= 0 && soff as usize + 4 <= self.st.objs[&so].bytes.len() {
                            let i32t = LLVMInt32TypeInContext(self.ctx);
                            let at = self.address(so, soff);
                            let l = LLVMBuildLoad2(self.b, i32t, at, c"".as_ptr());
                            LLVMSetAlignment(l, 1);
                            let other = LLVMBuildAnd(self.b, l, LLVMConstInt(i32t, 0xffff_00ff, 0), c"".as_ptr());
                            let odd = LLVMBuildICmp(self.b, llvm_sys::LLVMIntPredicate::LLVMIntNE, other, LLVMConstInt(i32t, 0, 0), c"".as_ptr());
                            self.unless(odd, Some(V::R(c)));
                            self.write(so, soff as usize, &[B::K(0), B::U, B::K(0), B::K(0)], false);
                        }
                    }
                    return Ok(Some(V::R(pid)));
                }
            }
            // The action a signal had before this call, where signals are
            // given as inherited at their defaults: the default for one
            // the program has not set, else what it last set. Checked.
            if let (13, true, Some(sig), Some(&act), Some(&old)) = (n, self.signals_default, args.get(1).and_then(|v| const_int(*v)), args.get(2), args.get(3)) {
                let ptrt = self.ptrt;
                let expected = match self.st.sig_set.get(&sig) {
                    None => Some(V::C(LLVMConstNull(ptrt))),
                    Some(v) => *v,
                };
                // What it sets now, if it sets anything.
                let setting = match act {
                    V::C(k) if LLVMIsNull(k) != 0 => None,
                    V::P(a, aoff) => Some(match self.load(a, aoff, ptrt) {
                        Ok(v @ (V::C(_) | V::P(..))) if self.active.is_empty() => Some(v),
                        _ => None,
                    }),
                    _ => Some(None),
                };
                if let Some(now) = setting {
                    self.st.sig_set.insert(sig, now);
                }
                if let (Some(want), V::P(o, ooff)) = (expected, old) {
                    self.settle();
                    let at = self.address(o, ooff);
                    let l = LLVMBuildLoad2(self.b, ptrt, at, c"".as_ptr());
                    LLVMSetAlignment(l, 1);
                    let w = self.mat(want, ptrt);
                    let other = LLVMBuildICmp(self.b, llvm_sys::LLVMIntPredicate::LLVMIntNE, l, w, c"".as_ptr());
                    let failed = LLVMBuildICmp(self.b, llvm_sys::LLVMIntPredicate::LLVMIntNE, c, LLVMConstInt(LLVMTypeOf(c), 0, 0), c"".as_ptr());
                    let differs = LLVMBuildOr(self.b, other, failed, c"".as_ptr());
                    self.unless(differs, Some(V::R(c)));
                    self.store(o, ooff, want, ptrt)?;
                    return Ok(Some(V::C(LLVMConstInt(LLVMTypeOf(i), 0, 0))));
                }
            }
            // The working directory, where it is given: the call's result
            // and what it wrote are checked against it.
            if let (79, Some(cwd), Some(&V::P(buf, boff)), Some(size)) = (n, self.cwd.clone(), args.get(1), args.get(2).and_then(|v| const_int(*v))) {
                if cwd.len() < size as usize && cwd.len() < 256 {
                    self.settle();
                    let i8t = LLVMInt8TypeInContext(self.ctx);
                    let mut text = cwd.clone();
                    text.push(0);
                    let mut differs = LLVMBuildICmp(self.b, llvm_sys::LLVMIntPredicate::LLVMIntNE, c, LLVMConstInt(LLVMTypeOf(c), text.len() as u64, 0), c"".as_ptr());
                    for (k, &ch) in text.iter().enumerate() {
                        let at = self.address(buf, boff + k as i64);
                        let l = LLVMBuildLoad2(self.b, i8t, at, c"".as_ptr());
                        let ne = LLVMBuildICmp(self.b, llvm_sys::LLVMIntPredicate::LLVMIntNE, l, LLVMConstInt(i8t, ch as u64, 0), c"".as_ptr());
                        differs = LLVMBuildOr(self.b, differs, ne, c"".as_ptr());
                    }
                    self.unless(differs, Some(V::R(c)));
                    let bytes: Vec<B> = text.iter().map(|ch| B::K(*ch)).collect();
                    self.write(buf, boff as usize, &bytes, false);
                    return Ok(Some(V::C(LLVMConstInt(LLVMTypeOf(i), text.len() as u64, 0))));
                }
            }
            // Calls that name a file, where the files that exist are given.
            let at = names;
            let path = named;
            // A relative name is taken from the working directory, where
            // that is given and the call takes it from there.
            let from_cwd = matches!(n, 2 | 4 | 6 | 21 | 59 | 89) || args.get(1).and_then(|v| const_int(*v)).map(|d| d as i32) == Some(-100);
            let path = path.and_then(|p| match (p.first(), &self.cwd) {
                (Some(b'/'), _) => Some(p),
                (Some(_), Some(cwd)) if from_cwd => {
                    let mut full = cwd.clone();
                    full.push(b'/');
                    full.extend_from_slice(&p);
                    Some(full)
                }
                _ => None,
            });
            // Without "." and empty components (".." is left to the call).
            let path = path.and_then(|p| {
                let parts: Vec<&[u8]> = p.split(|c| *c == b'/').filter(|c| !c.is_empty() && *c != b".").collect();
                if parts.iter().any(|c| *c == b"..") {
                    return None;
                }
                let mut out = Vec::new();
                for c in parts {
                    out.push(b'/');
                    out.extend_from_slice(c);
                }
                if out.is_empty() {
                    out.push(b'/');
                }
                Some(out)
            });
            if at.is_some() && path.is_none() && std::env::var("MIX_STR").is_ok() {
                let v = args[at.unwrap()];
                let d = self.describe(v, 1);
                let stack: Vec<String> = self.va_stack.iter().map(|f| ir::name(f.0)).collect();
                eprintln!("mix: str: system call {n} names a file not known: {d} in {}", stack.join(" > "));
            }
            if let Some(path) = path {
                let exists = self.files.as_ref().map(|f| f.contains(&path) || self.dirs.contains(&path));
                // A file given as a directory on the way is ENOTDIR.
                let through = self.files.as_ref().map_or(false, |f| {
                    (1..path.len()).any(|k| path[k] == b'/' && f.contains(&path[..k]) && !self.dirs.contains(&path[..k]))
                });
                if n == 59 {
                    let ptrt = self.ptrt;
                    let vector = |ev: &mut Ev, v: Option<V>| -> Option<Vec<Vec<u8>>> {
                        let Some(V::P(id, off)) = v else { return None };
                        let mut out = Vec::new();
                        for k in 0..4096 {
                            match ev.load(id, off + 8 * k, ptrt).ok()? {
                                V::C(c) if LLVMIsNull(c) != 0 => return Some(out),
                                p @ V::P(..) => out.push(ev.known_bytes(p, None, true)?),
                                _ => return None,
                            }
                        }
                        None
                    };
                    let argv = vector(self, args.get(2).copied());
                    let envp = vector(self, args.get(3).copied());
                    if self.log_execs {
                        let show = |v: &Option<Vec<Vec<u8>>>| match v {
                            Some(v) => v.iter().map(|a| format!("{:?}", String::from_utf8_lossy(a))).collect::<Vec<_>>().join(" "),
                            None => "?".to_string(),
                        };
                        eprintln!(
                            "mix: exec: {} [{}] argv {} env {} under {} run-time branches",
                            String::from_utf8_lossy(&path),
                            match exists { Some(true) => "exists", Some(false) => "absent", None => "not known" },
                            show(&argv),
                            show(&envp),
                            self.active.len()
                        );
                    }
                    if let Some(at) = self.st.forked_at {
                        // What a child that shares its parent's memory
                        // needs of it: the parent holds no end of a pipe
                        // to it.
                        if self.st.is_child && self.st.fdt.is_some() && self.st.pipes.is_empty() {
                            self.vfork_mark(at, "mix.vfork.exec");
                        } else {
                            self.vfork_mark(at, "mix.vfork.bad");
                        }
                    }
                    // A child whose output goes to a pipe of this program:
                    // run now, what it writes is what is expected there.
                    if let (true, true, Some(true), Some(av), Some(ev), Some(&(pipe, true))) =
                        (self.run_commands, self.st.is_child && self.st.fdt.is_some(), exists, &argv, &envp, self.st.pipes.get(&1))
                    {
                        if !self.pipe_out.contains_key(&pipe) {
                            if let Some(out) = run_command(&path, av, ev, self.cwd.as_deref()) {
                                if std::env::var("MIX_EXECS").is_ok() {
                                    eprintln!("mix: ran {} here: it wrote {:?}", String::from_utf8_lossy(&path), String::from_utf8_lossy(&out));
                                }
                                self.pipe_out.insert(pipe, out);
                            }
                        }
                    }
                    let mut started_as = None;
                    if let (Some(dir), Some(true), Some(av), Some(ev), Some(k)) = (self.exec_dir.clone(), exists, &argv, &envp, at) {
                        // FNV-1a over the file, the arguments and the
                        // environment, each ended by a zero byte and each
                        // list by a second one.
                        let mut h: u64 = 0xcbf29ce484222325;
                        let mut eat = |bytes: &[u8]| {
                            for b in bytes.iter().chain([0u8].iter()) {
                                h = (h ^ *b as u64).wrapping_mul(0x100000001b3);
                            }
                        };
                        eat(&path);
                        for a in av { eat(a); }
                        eat(&[]);
                        for e in ev { eat(e); }
                        eat(&[]);
                        let mut name = format!("{dir}/{h:016x}").into_bytes();
                        started_as = Some(name.clone());
                        name.push(0);
                        let text = LLVMConstStringInContext2(self.ctx, name.as_ptr() as *const _, name.len(), 1);
                        let g = LLVMAddGlobal(self.m, LLVMTypeOf(text), c"mix.exec".as_ptr());
                        LLVMSetInitializer(g, text);
                        LLVMSetGlobalConstant(g, 1);
                        LLVMSetLinkage(g, llvm_sys::LLVMLinkage::LLVMPrivateLinkage);
                        // The call as emitted names the new file; what the
                        // program holds is as it was.
                        let old = LLVMGetOperand(c, k as u32);
                        let new = if LLVMGetTypeKind(LLVMTypeOf(old)) == llvm_sys::LLVMTypeKind::LLVMPointerTypeKind {
                            g
                        } else {
                            LLVMConstPtrToInt(g, LLVMTypeOf(old))
                        };
                        LLVMSetOperand(c, k as u32, new);
                        if self.exec_call {
                            // Before the call that starts it, a call
                            // that enters the specialized program in this
                            // process where there is one, and returns
                            // where there is not: void mix.exec.H(argv, envp).
                            let fname = std::ffi::CString::new(format!("mix.exec.{h:016x}")).unwrap();
                            let i64t = LLVMInt64TypeInContext(self.ctx);
                            let mut params = [i64t, i64t];
                            let fty = LLVMFunctionType(LLVMVoidTypeInContext(self.ctx), params.as_mut_ptr(), 2, 0);
                            let mut f = LLVMGetNamedFunction(self.m, fname.as_ptr());
                            if f.is_null() {
                                f = LLVMAddFunction(self.m, fname.as_ptr(), fty);
                            }
                            let word = |ev: &mut Ev, v: LLVMValueRef, b: LLVMBuilderRef| {
                                let _ = ev;
                                if LLVMGetTypeKind(LLVMTypeOf(v)) == llvm_sys::LLVMTypeKind::LLVMPointerTypeKind {
                                    LLVMBuildPtrToInt(b, v, i64t, c"".as_ptr())
                                } else {
                                    v
                                }
                            };
                            let b = LLVMCreateBuilderInContext(self.ctx);
                            LLVMPositionBuilderBefore(b, c);
                            let av = word(self, LLVMGetOperand(c, k as u32 + 1), b);
                            let ev = word(self, LLVMGetOperand(c, k as u32 + 2), b);
                            let mut call_args = [av, ev];
                            LLVMBuildCall2(b, fty, f, call_args.as_mut_ptr(), 2, c"".as_ptr());
                            LLVMDisposeBuilder(b);
                        }
                    }
                    self.execs.push(Exec { path: path.clone(), argv, envp, exists, under: self.active.len(), started_as });
                }
                // What a call that names this path is given to answer
                // (--path-result), such as -ENXIO for /dev/tty where the
                // program has no terminal. Checked.
                if let Some(&(_, r)) = self.path_results.iter().find(|(p, _)| *p == path) {
                    if (r as i64) < 0 {
                        // No descriptor was made.
                        self.st.fdt = opened_before.clone();
                    }
                    let v = self.assume(c, r as u64);
                    return Ok(Some(v));
                }
                // An open that is expected to work (the file is there, or
                    // is to be made) gives the lowest number not in use.
                let oflags = match n {
                    2 => args.get(2).and_then(|v| const_int(*v)),
                    257 => args.get(3).and_then(|v| const_int(*v)),
                    85 => Some(0o1101),
                    _ => None,
                };
                self.last_path = format!("{} (call {n}, exists {exists:?})", String::from_utf8_lossy(&path)).into_bytes();
                if std::env::var("MIX_FDT").is_ok() && oflags.is_some() {
                    eprintln!("mix: fdt: open of {} (exists {:?}, flags {:?}), table {:?}", String::from_utf8_lossy(&path), exists, oflags, opened_before.as_ref().map(|t| t.iter().copied().collect::<Vec<u64>>()));
                }
                let opens = matches!((exists, oflags), (Some(true), Some(_))) && !self.dirs.contains(&path)
                    || matches!((exists, oflags), (Some(false), Some(fl)) if fl & 0o100 != 0 && !through);
                if let (true, Some(table)) = (opens, opened_before.clone()) {
                    let k = (0u64..).find(|k| !table.contains(k)).unwrap();
                    let v = self.assume(c, k);
                    let mut table = table;
                    table.insert(k);
                    self.st.fdt = Some(table);
                    self.st.fds.remove(&k);
                    self.st.fd_fl.remove(&k);
                    self.st.fd_shared.remove(&k);
                    self.st.pipes.remove(&k);
                    if let (Some(idx), Some(fl)) = (self.sealed.iter().position(|f| f.0 == path), oflags) {
                        if fl & 3 == 0 && fl & 0o1000 == 0 {
                            // Opened for reading, its content given.
                            self.st.fds.insert(k, (idx, 0));
                            self.st.fd_fl.insert(k, (fl & 0o6000) | 0o100000);
                        }
                    }
                    return Ok(Some(v));
                }
                if opened_before.is_some() && std::env::var("MIX_FDT").is_ok() {
                    eprintln!("mix: fdt: lost at open of {} (exists {:?}, flags {:?})", String::from_utf8_lossy(&path), exists, oflags);
                }
                match exists {
                    Some(false) if !matches!(oflags, Some(fl) if fl & 0o100 != 0) => {
                        self.st.fdt = opened_before.clone();
                        let v = self.assume(c, (if through { -20i64 } else { -2 }) as u64);
                        return Ok(Some(v));
                    }
                    Some(true) if n == 59 && !self.dirs.contains(&path) => {
                        // The program is replaced; should the call come
                        // back, it goes on as it was written.
                        self.settle();
                        self.deopt(Some(V::R(c)));
                        *self.endings.entry("another program is started".to_string()).or_default() += 1;
                        if !self.st.is_child {
                            self.own_ends += 1;
                        }
                        return Err(Stop::Halt);
                    }
                    Some(true) if matches!(n, 4 | 6 | 262) && matches!(args.get(if n == 262 { 3 } else { 2 }), Some(V::P(..))) => {
                        // What it is and its permission bits, as on the
                        // machine that specializes where the file is
                        // there, else a directory or program anyone may
                        // use. Checked with the call's result.
                        let Some(&V::P(buf, boff)) = args.get(if n == 262 { 3 } else { 2 }) else { unreachable!() };
                        let dir = self.dirs.contains(&path);
                        let real = {
                            use std::os::unix::ffi::OsStrExt;
                            use std::os::unix::fs::MetadataExt;
                            let p = std::path::Path::new(std::ffi::OsStr::from_bytes(&path));
                            let m = if n == 6 { std::fs::symlink_metadata(p) } else { std::fs::metadata(p) };
                            m.ok().map(|m| m.mode()).filter(|m| (m & 0o170000 == 0o040000) == dir)
                        };
                        let mode = real.unwrap_or(if dir { 0o040755 } else { 0o100755 });
                        self.settle();
                        let i32t = LLVMInt32TypeInContext(self.ctx);
                        let want = LLVMConstInt(i32t, mode as u64, 0);
                        let at = self.address(buf, boff + 24);
                        let l = LLVMBuildLoad2(self.b, i32t, at, c"".as_ptr());
                        LLVMSetAlignment(l, 1);
                        let failed = LLVMBuildICmp(self.b, llvm_sys::LLVMIntPredicate::LLVMIntNE, c, LLVMConstInt(LLVMTypeOf(c), 0, 0), c"".as_ptr());
                        if dir {
                            // Of a directory only that it is one: its
                            // permission bits on the machine that
                            // specializes say nothing of the one it runs on.
                            let kind = LLVMBuildAnd(self.b, l, LLVMConstInt(i32t, 0o170000, 0), c"".as_ptr());
                            let other = LLVMBuildICmp(self.b, llvm_sys::LLVMIntPredicate::LLVMIntNE, kind, LLVMConstInt(i32t, 0o040000, 0), c"".as_ptr());
                            let differs = LLVMBuildOr(self.b, other, failed, c"".as_ptr());
                            self.unless(differs, Some(V::R(c)));
                            self.maybe.insert(l, 0o047777);
                            self.surely.insert(l, 0o040000);
                            self.store(buf, boff + 24, V::R(l), i32t)?;
                            return Ok(Some(V::C(LLVMConstInt(LLVMTypeOf(i), 0, 0))));
                        }
                        let other = LLVMBuildICmp(self.b, llvm_sys::LLVMIntPredicate::LLVMIntNE, l, want, c"".as_ptr());
                        let differs = LLVMBuildOr(self.b, other, failed, c"".as_ptr());
                        self.unless(differs, Some(V::R(c)));
                        self.store(buf, boff + 24, V::C(want), i32t)?;
                        return Ok(Some(V::C(LLVMConstInt(LLVMTypeOf(i), 0, 0))));
                    }
                    Some(true) if matches!(n, 4 | 6 | 262 | 21 | 269 | 439) => {
                        let v = self.assume(c, 0);
                        return Ok(Some(v));
                    }
                    _ => {}
                }
            }
            if n == 302 && std::env::var("MIX_STR").is_ok() {
                let d: Vec<String> = args.iter().map(|a| self.describe(*a, 1)).collect();
                eprintln!("mix: str: prlimit64 {} ; limits {:?}", d.join(" | "), self.rlimits);
            }
            // A file whose content is given (--sealed-file): what a read
            // delivers is known. The count is checked; the bytes are
            // taken on trust.
            if let (Some(root), Some(into)) = (fd_root, &read_into) {
                if let Some(&(idx, pos)) = self.st.fds.get(&root) {
                    let content = self.sealed[idx].1.clone();
                    let mut left = &content[(pos as usize).min(content.len())..];
                    let mut total = 0u64;
                    let mut ok = true;
                    for &(b, o, n) in into {
                        let k = (n as usize).min(left.len());
                        if k > 0 {
                            if self.check(b, o, k).is_err() || self.st.objs[&b].read_only {
                                ok = false;
                                break;
                            }
                        }
                        left = &left[k..];
                        total += k as u64;
                    }
                    if ok {
                        let v = self.assume(c, total);
                        let mut left = &content[(pos as usize).min(content.len())..];
                        for &(b, o, n) in into {
                            let k = (n as usize).min(left.len());
                            if k > 0 {
                                let new: Vec<B> = left[..k].iter().map(|x| B::K(*x)).collect();
                                self.write(b, o as usize, &new, false);
                            }
                            left = &left[k..];
                        }
                        self.st.fds.insert(root, (idx, pos + total));
                        return Ok(Some(v));
                    }
                    self.st.fds.remove(&root);
                    for &(b, _, _) in into {
                        self.wipe(b, None);
                    }
                }
            }
            if let Some(root) = fd_root {
                match n {
                    // It is a file: not a terminal.
                    16 if matches!(k_arg(2), Some(r) if r >> 8 == 0x54) => {
                        let v = self.assume(c, (-25i64) as u64);
                        return Ok(Some(v));
                    }
                    72 if k_arg(2) == Some(3) && self.st.fd_fl.contains_key(&root) => {
                        let fl = self.st.fd_fl[&root];
                        let v = self.assume(c, fl);
                        return Ok(Some(v));
                    }
                    5 if matches!(args.get(2), Some(V::P(..))) => {
                        // What it is, its permission bits (as on the
                        // machine that specializes) and its size, checked
                        // with the call's result.
                        let Some(&V::P(buf, boff)) = args.get(2) else { unreachable!() };
                        let idx = self.st.fds[&root].0;
                        let mode = {
                            use std::os::unix::ffi::OsStrExt;
                            use std::os::unix::fs::MetadataExt;
                            let p = std::path::Path::new(std::ffi::OsStr::from_bytes(&self.sealed[idx].0));
                            std::fs::metadata(p).ok().map(|m| m.mode()).filter(|m| m & 0o170000 == 0o100000).unwrap_or(0o100555)
                        };
                        let size = self.sealed[idx].1.len() as u64;
                        self.settle();
                        let i32t = LLVMInt32TypeInContext(self.ctx);
                        let i64t = LLVMInt64TypeInContext(self.ctx);
                        let at = self.address(buf, boff + 24);
                        let l = LLVMBuildLoad2(self.b, i32t, at, c"".as_ptr());
                        LLVMSetAlignment(l, 1);
                        let at = self.address(buf, boff + 48);
                        let l2 = LLVMBuildLoad2(self.b, i64t, at, c"".as_ptr());
                        LLVMSetAlignment(l2, 1);
                        let a = LLVMBuildICmp(self.b, llvm_sys::LLVMIntPredicate::LLVMIntNE, l, LLVMConstInt(i32t, mode as u64, 0), c"".as_ptr());
                        let b = LLVMBuildICmp(self.b, llvm_sys::LLVMIntPredicate::LLVMIntNE, l2, LLVMConstInt(i64t, size, 0), c"".as_ptr());
                        let failed = LLVMBuildICmp(self.b, llvm_sys::LLVMIntPredicate::LLVMIntNE, c, LLVMConstInt(LLVMTypeOf(c), 0, 0), c"".as_ptr());
                        let differs = LLVMBuildOr(self.b, LLVMBuildOr(self.b, a, b, c"".as_ptr()), failed, c"".as_ptr());
                        self.unless(differs, Some(V::R(c)));
                        self.store(buf, boff + 24, V::C(LLVMConstInt(i32t, mode as u64, 0)), i32t)?;
                        self.store(buf, boff + 48, V::C(LLVMConstInt(i64t, size, 0)), i64t)?;
                        return Ok(Some(V::C(LLVMConstInt(LLVMTypeOf(i), 0, 0))));
                    }
                    3 => {
                        self.st.fd_fl.remove(&root);
                        self.st.fds.remove(&root);
                        let v = self.assume(c, 0);
                        return Ok(Some(v));
                    }
                    8 => {
                        // lseek: the position moves.
                        let at = match (args.get(2).and_then(|v| const_int(*v)), args.get(3).and_then(|v| const_int(*v)), self.st.fds.get(&root)) {
                            (Some(off), Some(0), Some(_)) => Some(off),
                            (Some(off), Some(1), Some(&(_, pos))) => Some(pos.wrapping_add(off)),
                            (Some(off), Some(2), Some(&(idx, _))) => Some((self.sealed[idx].1.len() as u64).wrapping_add(off)),
                            _ => None,
                        };
                        match at {
                            Some(at) if (at as i64) >= 0 => {
                                let idx = self.st.fds[&root].0;
                                self.st.fds.insert(root, (idx, at));
                                let v = self.assume(c, at);
                                return Ok(Some(v));
                            }
                            _ => {
                                self.st.fds.remove(&root);
                            }
                        }
                    }
                    _ => {}
                }
            }
            // A resource limit given with --rlimit: what the query finds,
            // checked. (prlimit64 of the program itself, nothing set.)
            if let (302, Some(0), Some(res), Some(0), Some(&V::P(buf, boff))) =
                (n, args.get(1).and_then(|v| const_int(*v)), args.get(2).and_then(|v| const_int(*v)), args.get(3).and_then(|v| const_int(*v)), args.get(4))
            {
                if let Some(&(_, cur, max)) = self.rlimits.iter().find(|r| r.0 == res) {
                    self.settle();
                    let i64t = self.i64t;
                    let mut differs = LLVMBuildICmp(self.b, llvm_sys::LLVMIntPredicate::LLVMIntNE, c, LLVMConstInt(LLVMTypeOf(c), 0, 0), c"".as_ptr());
                    for (k, want) in [cur, max].into_iter().enumerate() {
                        let at = self.address(buf, boff + 8 * k as i64);
                        let l = LLVMBuildLoad2(self.b, i64t, at, c"".as_ptr());
                        LLVMSetAlignment(l, 1);
                        let ne = LLVMBuildICmp(self.b, llvm_sys::LLVMIntPredicate::LLVMIntNE, l, LLVMConstInt(i64t, want, 0), c"".as_ptr());
                        differs = LLVMBuildOr(self.b, differs, ne, c"".as_ptr());
                    }
                    self.unless(differs, Some(V::R(c)));
                    for (k, want) in [cur, max].into_iter().enumerate() {
                        self.store(buf, boff + 8 * k as i64, V::C(LLVMConstInt(i64t, want, 0)), i64t)?;
                    }
                    return Ok(Some(V::C(LLVMConstInt(LLVMTypeOf(i), 0, 0))));
                }
            }
            // A fork fails only for want of resources: that it gives a
            // process (or is the child) is expected, and checked.
            if forks {
                self.settle();
                let failed = LLVMBuildICmp(self.b, llvm_sys::LLVMIntPredicate::LLVMIntSLT, c, LLVMConstInt(LLVMTypeOf(c), 0, 0), c"".as_ptr());
                self.unless(failed, Some(V::R(c)));
                self.small.insert(c);
                if std::env::var("MIX_NO_SPLIT").is_err() {
                    self.pending_split = Some(c);
                }
                return Ok(Some(V::R(c)));
            }
            // Ids of the program itself: these calls do not fail.
            if matches!(n, 39 | 110 | 111 | 186) || (matches!(n, 121 | 124) && args.get(1).and_then(|v| const_int(*v)) == Some(0)) {
                if self.facts.iter().all(|f| f.0 != n) {
                    self.small.insert(c);
                }
            }
            // The signal mask the program is started with, where signals
            // are given as inherited at their defaults: empty, until the
            // program sets one. Checked.
            if n == 14 {
                let set_null = matches!(args.get(2), Some(V::C(k)) if LLVMIsNull(*k) != 0 || const_int(V::C(*k)) == Some(0));
                if let (true, false, true, Some(&V::P(old, ooff))) = (self.signals_default, self.mask_set, set_null, args.get(3)) {
                    self.settle();
                    let i64t = self.i64t;
                    let at = self.address(old, ooff);
                    let l = LLVMBuildLoad2(self.b, i64t, at, c"".as_ptr());
                    LLVMSetAlignment(l, 1);
                    let other = LLVMBuildICmp(self.b, llvm_sys::LLVMIntPredicate::LLVMIntNE, l, LLVMConstInt(i64t, 0, 0), c"".as_ptr());
                    let failed = LLVMBuildICmp(self.b, llvm_sys::LLVMIntPredicate::LLVMIntNE, c, LLVMConstInt(LLVMTypeOf(c), 0, 0), c"".as_ptr());
                    let differs = LLVMBuildOr(self.b, other, failed, c"".as_ptr());
                    self.unless(differs, Some(V::R(c)));
                    self.store(old, ooff, V::C(LLVMConstInt(i64t, 0, 0)), i64t)?;
                    return Ok(Some(V::C(LLVMConstInt(LLVMTypeOf(i), 0, 0))));
                }
                if !set_null {
                    self.mask_set = true;
                }
            }
            // Setting a signal's action or the signal mask, or asking the
            // system's name, fails only on misuse: success is expected,
            // and checked.
            if matches!(n, 13 | 14 | 63) {
                let v = self.assume(c, 0);
                return Ok(Some(v));
            }
            let first = args.get(1).and_then(|v| const_int(*v));
            let second = args.get(2).and_then(|v| const_int(*v));
            let out = self.sys_out.iter().find(|f| f.0 == n && Some(f.1) == first && Some(f.2) == second).cloned();
            if let (Some((_, _, _, r, bytes)), Some(&V::P(buf, off))) = (out, args.get(3)) {
                if off >= 0 && self.check(buf, off, bytes.len()).is_ok() && !self.st.objs[&buf].read_only {
                    // The result and what was written, both checked.
                    self.settle();
                    let i8t = LLVMInt8TypeInContext(self.ctx);
                    let mut odd = LLVMBuildICmp(self.b, llvm_sys::LLVMIntPredicate::LLVMIntNE, c, LLVMConstInt(LLVMTypeOf(c), r as u64, 0), c"".as_ptr());
                    for (k, x) in bytes.iter().enumerate() {
                        let at = self.address(buf, off + k as i64);
                        let l = LLVMBuildLoad2(self.b, i8t, at, c"".as_ptr());
                        let ne = LLVMBuildICmp(self.b, llvm_sys::LLVMIntPredicate::LLVMIntNE, l, LLVMConstInt(i8t, *x as u64, 0), c"".as_ptr());
                        odd = LLVMBuildOr(self.b, odd, ne, c"".as_ptr());
                    }
                    self.unless(odd, Some(V::R(c)));
                    let known: Vec<B> = bytes.iter().map(|x| B::K(*x)).collect();
                    self.write(buf, off as usize, &known, false);
                    return Ok(Some(V::C(LLVMConstInt(LLVMTypeOf(c), r as u64, 0))));
                }
            }
            let fact = self.facts.iter().find(|(nr, a, _)| *nr == n && (a.is_none() || *a == first)).map(|f| f.2);
            if let Some(expected) = fact {
                let v = self.assume(c, expected as u64);
                return Ok(Some(v));
            }
            // getresuid and getresgid: the three ids, where the plain
            // call's result is assumed.
            let plain = match n {
                118 => Some(102),
                120 => Some(104),
                _ => None,
            };
            let id = plain.and_then(|p| self.facts.iter().find(|(nr, a, _)| *nr == p && a.is_none()).map(|f| f.2));
            if let (Some(idv), [_, V::P(a, ao), V::P(b, bo), V::P(d, d_o)]) = (id, &args[..]) {
                let places = [(*a, *ao), (*b, *bo), (*d, *d_o)];
                self.settle();
                let i32t = LLVMInt32TypeInContext(self.ctx);
                let want = LLVMConstInt(i32t, idv as u64, 0);
                let mut differs = LLVMBuildICmp(self.b, llvm_sys::LLVMIntPredicate::LLVMIntNE, c, LLVMConstInt(LLVMTypeOf(c), 0, 0), c"".as_ptr());
                for &(id, off) in &places {
                    let at = self.address(id, off);
                    let l = LLVMBuildLoad2(self.b, i32t, at, c"".as_ptr());
                    LLVMSetAlignment(l, 1);
                    let ne = LLVMBuildICmp(self.b, llvm_sys::LLVMIntPredicate::LLVMIntNE, l, want, c"".as_ptr());
                    differs = LLVMBuildOr(self.b, differs, ne, c"".as_ptr());
                }
                self.unless(differs, Some(V::R(c)));
                for &(id, off) in &places {
                    self.store(id, off, V::C(want), i32t)?;
                }
                return Ok(Some(V::C(LLVMConstInt(LLVMTypeOf(i), 0, 0))));
            }
        }
        if matches!(number, Some(60) | Some(231)) {
            // exit and exit_group do not come back.
            LLVMBuildUnreachable(self.b);
            *self.endings.entry("the program exits".to_string()).or_default() += 1;
            if !self.st.is_child {
                self.own_ends += 1;
            }
            return Err(Stop::Halt);
        }
        Ok(ret(c))
    }

    /// Leave a call for the running program: hand it memory as it is, and
    /// forget what it may have written.
    unsafe fn leave(&mut self, i: LLVMValueRef, env: &HashMap<LLVMValueRef, V>, reach: Option<Rc<Reach>>, name: &str) -> Res<LLVMValueRef> {
        self.note = "leave";
        if self.tracked.is_some() || self.log_havoc > 0 {
            self.last_left = format!("{} <- {}", name, ir::text(i).trim().chars().take(150).collect::<String>());
        }
        let n = LLVMGetNumArgOperands(i);
        let mut roots = Vec::new();
        let mut wild = reach.as_ref().map(|r| r.all).unwrap_or(true);
        {
            // Code that is not evaluated may install a handler or start a
            // thread, unless it is one of the C library's assembly routines.
            let callee = LLVMGetCalledValue(i);
            let callee = if LLVMIsAGlobalAlias(callee).is_null() { callee } else { LLVMAliasGetAliasee(callee) };
            if !self.tame && (LLVMIsAFunction(callee).is_null() || self.may_async(callee)) {
                self.set_asynch();
            }
        }
        for k in 0..n {
            if let V::P(id, _) | V::Q(id, _) = self.opnd(env, LLVMGetOperand(i, k)) {
                self.ensure(id)?;
                if self.st.objs[&id].kind == Kind::Func {
                    // It may be called, now or at any later point.
                    let g = self.gval[&id];
                    let r = self.reach_of(g);
                    self.escape_reach(Some(r))?;
                    wild = true;
                } else {
                    self.escape(id)?;
                    roots.push(id);
                }
            }
        }
        if let Some(r) = &reach {
            for &g in &r.globals {
                if LLVMIsGlobalConstant(g) == 0 && LLVMIsThreadLocal(g) == 0 {
                    roots.push(self.global_id(g));
                }
            }
        }
        self.escape_reach(reach)?;
        self.flush_all();
        let c = self.emit(i, env, true)?;
        self.flush_all();
        {
            let callee = LLVMGetCalledValue(i);
            let mods = if self.tame {
                let target = if LLVMIsAGlobalAlias(callee).is_null() { callee } else { LLVMAliasGetAliasee(callee) };
                let all = self.reach_of(target);
                Rc::new(all.globals.iter().copied().filter(|g| self.private.contains(g)).collect())
            } else if wild && !LLVMIsAFunction(callee).is_null() && LLVMCountBasicBlocks(callee) == 0 {
                // An assembly routine handed a function may call it.
                self.mods_any.clone()
            } else {
                self.mods_of(callee)
            };
            self.wipe_mods(&mods);
        }
        if self.tame {
            // It writes what it is handed, and follows no pointer in it.
            for k in 0..n {
                if let V::P(id, _) | V::Q(id, _) = self.opnd(env, LLVMGetOperand(i, k)) {
                    self.wipe(id, None);
                }
            }
        } else if wild {
            self.havoc();
        } else {
            for &id in &roots {
                let _ = self.ensure(id);
            }
            self.havoc_from(roots);
        }
        self.loud(&format!("a call left in place: {}", name));
        *self.residual.entry(name.to_string()).or_default() += 1;
        let callee = LLVMGetCalledValue(i);
        let noreturn = !LLVMIsAFunction(callee).is_null() && ir::has_fn_attr(callee, self.k_noreturn)
            || !LLVMGetCallSiteEnumAttribute(i, llvm_sys::LLVMAttributeFunctionIndex, self.k_noreturn).is_null();
        if noreturn {
            LLVMBuildUnreachable(self.b);
            *self.endings.entry(format!("{name} does not return")).or_default() += 1;
            return Err(Stop::Halt);
        }
        Ok(c)
    }

    unsafe fn intrinsic(&mut self, i: LLVMValueRef, name: &str, args: &[V], env: &HashMap<LLVMValueRef, V>) -> Res<Option<V>> {
        self.note = "intrinsic";
        let void = LLVMGetTypeKind(LLVMTypeOf(i)) == LLVMTypeKind::LLVMVoidTypeKind;
        if ["llvm.dbg.", "llvm.lifetime.", "llvm.assume", "llvm.experimental.noalias", "llvm.donothing", "llvm.prefetch"]
            .iter()
            .any(|p| name.starts_with(p))
        {
            return Ok(None);
        }
        if name.starts_with("llvm.va_end") {
            return Ok(None);
        }
        if name.starts_with("llvm.va_copy") {
            let (V::P(d, doff), V::P(s, soff)) = (args[0], args[1]) else {
                return abort("a variable argument list at an unknown address");
            };
            self.check(d, doff, 24)?;
            self.check(s, soff, 24)?;
            let src = self.st.objs[&s].bytes[soff as usize..soff as usize + 24].to_vec();
            if src.iter().any(|b| matches!(b, B::U)) {
                return abort("a variable argument list that is not known");
            }
            self.write(d, doff as usize, &src, true);
            return Ok(None);
        }
        if name.starts_with("llvm.va_start") {
            // The x86-64 System V layout: a register save area for six
            // integer and eight vector registers, and the stack after it.
            let V::P(ap, off) = args[0] else {
                return abort("a variable argument list at an unknown address");
            };
            let Some((f, va, _)) = self.va_stack.last().cloned() else {
                return abort("a variable argument list outside a call");
            };
            let class = |ty: LLVMTypeRef| match LLVMGetTypeKind(ty) {
                LLVMTypeKind::LLVMPointerTypeKind => Some(true),
                LLVMTypeKind::LLVMIntegerTypeKind if LLVMGetIntTypeWidth(ty) <= 64 => Some(true),
                LLVMTypeKind::LLVMFloatTypeKind | LLVMTypeKind::LLVMDoubleTypeKind => Some(false),
                _ => None,
            };
            let (mut gp, mut fp) = (0i64, 0i64);
            for k in 0..LLVMCountParams(f) {
                match class(LLVMTypeOf(LLVMGetParam(f, k))) {
                    Some(true) => gp += 1,
                    Some(false) => fp += 1,
                    None => return abort("a parameter of a type not modelled before a variable argument list"),
                }
            }
            if gp > 6 || fp > 8 {
                return abort("more named parameters than registers before a variable argument list");
            }
            let reg = self.fresh();
            self.insert(reg, Obj::new(Kind::Alloca, vec![B::Undef; 176], std::ptr::null_mut(), 16, false));
            let ovf = self.fresh();
            self.insert(ovf, Obj::new(Kind::Alloca, vec![B::Undef; 8 * va.len().max(1)], std::ptr::null_mut(), 16, false));
            self.va_stack.last_mut().unwrap().2.extend([reg, ovf]);
            let (mut g, mut x, mut o) = (gp, fp, 0i64);
            for &(v, ty) in va.iter() {
                match class(ty) {
                    Some(true) if g < 6 => {
                        self.store(reg, 8 * g, v, ty)?;
                        g += 1;
                    }
                    Some(false) if x < 8 => {
                        self.store(reg, 48 + 16 * x, v, ty)?;
                        x += 1;
                    }
                    Some(_) => {
                        self.store(ovf, 8 * o, v, ty)?;
                        o += 1;
                    }
                    None => return abort("a variable argument of a type not modelled"),
                }
            }
            let i32t = LLVMInt32TypeInContext(self.ctx);
            self.store(ap, off, V::C(LLVMConstInt(i32t, (8 * gp) as u64, 0)), i32t)?;
            self.store(ap, off + 4, V::C(LLVMConstInt(i32t, (48 + 16 * fp) as u64, 0)), i32t)?;
            self.store(ap, off + 8, V::P(ovf, 0), self.ptrt)?;
            self.store(ap, off + 16, V::P(reg, 0), self.ptrt)?;
            return Ok(None);
        }
        if name.starts_with("llvm.expect.") || name.starts_with("llvm.threadlocal.address") {
            return Ok(Some(args[0]));
        }
        if name.starts_with("llvm.experimental.cttz.elts") {
            if let V::C(c) = args[0] {
                let vt = LLVMTypeOf(c);
                if LLVMGetTypeKind(vt) == LLVMTypeKind::LLVMVectorTypeKind && LLVMGetIntTypeWidth(LLVMGetElementType(vt)) == 1 {
                    if let Some(bits) = vector_bits(c) {
                        let n = LLVMGetVectorSize(vt) as u64;
                        return Ok(Some(V::C(LLVMConstInt(LLVMTypeOf(i), (bits.trailing_zeros() as u64).min(n), 0))));
                    }
                }
            }
        }
        // Integer intrinsics on known values.
        let ty = LLVMTypeOf(i);
        if LLVMGetTypeKind(ty) == LLVMTypeKind::LLVMIntegerTypeKind && LLVMGetIntTypeWidth(ty) <= 64 && !args.is_empty() {
            let w = LLVMGetIntTypeWidth(ty);
            let mask = if w == 64 { u64::MAX } else { (1u64 << w) - 1 };
            let sx = |x: u64| ((x << (64 - w)) as i64) >> (64 - w);
            let base = name.strip_prefix("llvm.").and_then(|n| n.split('.').next()).unwrap_or("");
            let a = const_int(args[0]).map(|x| x & mask);
            let b = args.get(1).and_then(|v| const_int(*v)).map(|x| x & mask);
            let r = match (base, a, b) {
                ("smax", Some(a), Some(b)) => Some(if sx(a) > sx(b) { a } else { b }),
                ("smin", Some(a), Some(b)) => Some(if sx(a) < sx(b) { a } else { b }),
                ("umax", Some(a), Some(b)) => Some(a.max(b)),
                ("umin", Some(a), Some(b)) => Some(a.min(b)),
                ("abs", Some(a), _) => Some((sx(a).wrapping_abs() as u64) & mask),
                ("ctpop", Some(a), _) => Some(a.count_ones() as u64),
                ("ctlz", Some(a), _) if a != 0 => Some((a.leading_zeros() - (64 - w)) as u64),
                ("cttz", Some(a), _) if a != 0 => Some(a.trailing_zeros() as u64),
                ("ctlz" | "cttz", Some(0), Some(0)) => Some(w as u64),
                ("bswap", Some(a), _) if w % 16 == 0 => Some(a.swap_bytes() >> (64 - w)),
                ("usub", Some(a), Some(b)) if name.starts_with("llvm.usub.sat") => Some(a.saturating_sub(b)),
                ("fshl", Some(a), Some(b)) => const_int(args[2]).map(|c| {
                    let c = (c % w as u64) as u32;
                    if c == 0 { a } else { ((a << c) | (b >> (w - c))) & mask }
                }),
                ("fshr", Some(a), Some(b)) => const_int(args[2]).map(|c| {
                    let c = (c % w as u64) as u32;
                    if c == 0 { b } else { ((b >> c) | (a << (w - c))) & mask }
                }),
                _ => None,
            };
            if let Some(r) = r {
                return Ok(Some(V::C(LLVMConstInt(ty, r, 0))));
            }
        }
        if name.starts_with("llvm.memcpy.") || name.starts_with("llvm.memmove.") {
            if let (V::P(d, doff), V::P(s, soff), Some(n)) = (args[0], args[1], const_int(args[2])) {
                let n = n as usize;
                if n == 0 {
                    return Ok(None);
                }
                self.check(d, doff, n)?;
                self.check(s, soff, n)?;
                if self.st.objs[&d].read_only {
                    return abort("write to a constant");
                }
                let src = self.st.objs[&s].bytes[soff as usize..soff as usize + n].to_vec();
                if src.iter().all(|b| matches!(b, B::K(_) | B::P(..) | B::Undef)) {
                    let exposes = self.st.objs[&d].escaped;
                    if exposes {
                        for b in &src {
                            if let B::P(t, _, 0) = b {
                                self.escape(*t)?;
                            }
                        }
                    }
                    self.write(d, doff as usize, &src, true);
                    return Ok(None);
                }
                // Some of it only the running program has: copy there, and
                // keep what is known of the bytes.
                self.flush(s);
                self.flush(d);
                let pd = self.address(d, doff);
                let ps = self.address(s, soff);
                let c = LLVMInstructionClone(i);
                if !LLVMIsACallInst(c).is_null() {
                    LLVMSetTailCallKind(c, llvm_sys::LLVMTailCallKind::LLVMTailCallKindNone);
                }
                LLVMSetOperand(c, 0, pd);
                LLVMSetOperand(c, 1, ps);
                LLVMSetOperand(c, 2, self.mat(args[2], LLVMTypeOf(LLVMGetOperand(i, 2))));
                LLVMInsertIntoBuilder(self.b, c);
                let src = self.st.objs[&s].bytes[soff as usize..soff as usize + n].to_vec();
                self.write(d, doff as usize, &src, false);
                return Ok(None);
            }
        }
        if name.starts_with("llvm.memset.") {
            if let (V::P(d, doff), Some(x), Some(n)) = (args[0], const_int(args[1]), const_int(args[2])) {
                let n = n as usize;
                if n == 0 {
                    return Ok(None);
                }
                self.check(d, doff, n)?;
                if self.st.objs[&d].read_only {
                    return abort("write to a constant");
                }
                self.write(d, doff as usize, &vec![B::K(x as u8); n], true);
                return Ok(None);
            }
        }
        let touches_memory = args.iter().enumerate().any(|(k, a)| {
            matches!(a, V::P(..)) || LLVMGetTypeKind(LLVMTypeOf(LLVMGetOperand(i, k as u32))) == LLVMTypeKind::LLVMPointerTypeKind
        });
        if touches_memory {
            let c = self.leave(i, env, Some(Rc::new(Reach { globals: Vec::new(), all: false })), name)?;
            return Ok(if void { None } else { Some(V::R(c)) });
        }
        let c = self.emit(i, env, true)?;
        Ok(if void { None } else { Some(V::R(c)) })
    }

    /// String functions the C library reads a word at a time, past the end
    /// of the string: their answers are worked out on the bytes instead.
    /// Where the bytes are not known the call stays; these only read.
    /// The known bytes at an address: up to a zero byte (not included), or
    /// exactly `fixed` of them. None where one is not known.
    unsafe fn known_bytes(&mut self, v: V, fixed: Option<usize>, stop_at_zero: bool) -> Option<Vec<u8>> {
        let V::P(id, off) = v else { return None };
        self.ensure(id).ok()?;
        let o = &self.st.objs[&id];
        if o.kind == Kind::Func || o.dead || off < 0 || off as usize > o.bytes.len() {
            return None;
        }
        let mut out = Vec::new();
        for b in &o.bytes[off as usize..] {
            if Some(out.len()) == fixed {
                return Some(out);
            }
            match b {
                B::K(0) if stop_at_zero => return Some(out),
                B::K(c) => out.push(*c),
                _ => return None,
            }
        }
        if Some(out.len()) == fixed {
            Some(out)
        } else {
            None
        }
    }

    /// The C library's string functions on strings that are known: what
    /// they return does not depend on where the strings are, though the
    /// way they are written does (they read a word at a time once the
    /// address is aligned).
    unsafe fn string_known(&mut self, i: LLVMValueRef, name: &str, args: &[V]) -> Res<Option<V>> {
        let ity = LLVMTypeOf(i);
        let int = |x: i64| V::C(LLVMConstInt(ity, x as u64, 1));
        let lower = |c: u8| if c.is_ascii_uppercase() { c + 32 } else { c };
        let diff = |a: &[u8], b: &[u8], n: usize, fold: bool| -> i64 {
            // Both end in a zero byte unless n ends them first.
            for k in 0..n {
                let (x, y) = (a.get(k).copied().unwrap_or(0), b.get(k).copied().unwrap_or(0));
                let (x, y) = if fold { (lower(x), lower(y)) } else { (x, y) };
                if x != y || x == 0 {
                    return x as i64 - y as i64;
                }
            }
            0
        };
        Ok(match (name, args.len()) {
            ("strcmp" | "strcasecmp", 2) => {
                let (Some(a), Some(b)) = (self.known_bytes(args[0], None, true), self.known_bytes(args[1], None, true)) else { return Ok(None) };
                Some(int(diff(&a, &b, usize::MAX.min(a.len().max(b.len()) + 1), name == "strcasecmp")))
            }
            ("strncmp" | "strncasecmp", 3) => {
                let Some(n) = const_int(args[2]) else { return Ok(None) };
                let n = n as usize;
                if n == 0 {
                    return Ok(Some(int(0)));
                }
                // A string may be shorter than n, or n may end it.
                let get = |ev: &mut Ev, v: V| ev.known_bytes(v, None, true).or_else(|| ev.known_bytes(v, Some(n), false));
                let (Some(a), Some(b)) = (get(self, args[0]), get(self, args[1])) else { return Ok(None) };
                Some(int(diff(&a, &b, n, name == "strncasecmp")))
            }
            ("memrchr", 3) => {
                let (Some(n), Some(c), V::P(id, off)) = (const_int(args[2]), const_int(args[1]), args[0]) else { return Ok(None) };
                let Some(a) = self.known_bytes(args[0], Some(n as usize), false) else { return Ok(None) };
                Some(match a.iter().rposition(|x| *x == c as u8) {
                    Some(k) => V::P(id, off + k as i64),
                    None => V::C(LLVMConstNull(self.ptrt)),
                })
            }
            ("strnlen", 2) => {
                let Some(n) = const_int(args[1]) else { return Ok(None) };
                let a = match self.known_bytes(args[0], None, true) {
                    Some(a) => a.len().min(n as usize),
                    None => match self.known_bytes(args[0], Some(n as usize), false) {
                        Some(a) if !a.contains(&0) => n as usize,
                        _ => return Ok(None),
                    },
                };
                Some(int(a as i64))
            }
            ("memcmp" | "bcmp", 3) => {
                let Some(n) = const_int(args[2]) else { return Ok(None) };
                let n = n as usize;
                let (Some(a), Some(b)) = (self.known_bytes(args[0], Some(n), false), self.known_bytes(args[1], Some(n), false)) else { return Ok(None) };
                let d = a.iter().zip(b.iter()).find(|(x, y)| x != y).map(|(x, y)| *x as i64 - *y as i64).unwrap_or(0);
                Some(int(d))
            }
            ("strchr" | "strrchr", 2) => {
                let (Some(a), Some(c), V::P(id, off)) = (self.known_bytes(args[0], None, true), const_int(args[1]), args[0]) else { return Ok(None) };
                let c = c as u8;
                let at = if c == 0 {
                    Some(a.len())
                } else if name == "strchr" {
                    a.iter().position(|x| *x == c)
                } else {
                    a.iter().rposition(|x| *x == c)
                };
                Some(match at {
                    Some(k) => V::P(id, off + k as i64),
                    None => V::C(LLVMConstNull(self.ptrt)),
                })
            }
            ("strspn" | "strcspn", 2) => {
                let (Some(a), Some(set)) = (self.known_bytes(args[0], None, true), self.known_bytes(args[1], None, true)) else { return Ok(None) };
                let n = a.iter().take_while(|x| set.contains(x) == (name == "strspn")).count();
                Some(int(n as i64))
            }
            ("strpbrk", 2) => {
                let (Some(a), Some(set), V::P(id, off)) = (self.known_bytes(args[0], None, true), self.known_bytes(args[1], None, true), args[0]) else { return Ok(None) };
                Some(match a.iter().position(|x| set.contains(x)) {
                    Some(k) => V::P(id, off + k as i64),
                    None => V::C(LLVMConstNull(self.ptrt)),
                })
            }
            ("strstr", 2) => {
                let (Some(a), Some(b), V::P(id, off)) = (self.known_bytes(args[0], None, true), self.known_bytes(args[1], None, true), args[0]) else { return Ok(None) };
                let at = if b.is_empty() { Some(0) } else { a.windows(b.len()).position(|w| w == &b[..]) };
                Some(match at {
                    Some(k) => V::P(id, off + k as i64),
                    None => V::C(LLVMConstNull(self.ptrt)),
                })
            }
            ("strcpy", 2) => {
                let (Some(mut a), V::P(d, doff)) = (self.known_bytes(args[1], None, true), args[0]) else { return Ok(None) };
                a.push(0);
                self.ensure(d)?;
                self.check(d, doff, a.len())?;
                if self.st.objs[&d].read_only {
                    return abort("write to a constant");
                }
                let bytes: Vec<B> = a.iter().map(|c| B::K(*c)).collect();
                self.write(d, doff as usize, &bytes, true);
                Some(args[0])
            }
            ("strncpy" | "stpncpy", 3) => {
                let (Some(n), V::P(d, doff)) = (const_int(args[2]), args[0]) else { return Ok(None) };
                let n = n as usize;
                if n > (1 << 20) {
                    return Ok(None);
                }
                // The string may end before n, or n may end it.
                let Some(mut a) = self.known_bytes(args[1], None, true).or_else(|| self.known_bytes(args[1], Some(n), false)) else { return Ok(None) };
                a.truncate(n);
                let len = a.len();
                a.resize(n, 0);
                self.ensure(d)?;
                self.check(d, doff, n)?;
                if self.st.objs[&d].read_only {
                    return abort("write to a constant");
                }
                let bytes: Vec<B> = a.iter().map(|c| B::K(*c)).collect();
                self.write(d, doff as usize, &bytes, true);
                Some(if name == "strncpy" { args[0] } else { V::P(d, doff + len as i64) })
            }
            ("strcat", 2) => {
                let (Some(have), Some(mut a), V::P(d, doff)) = (self.known_bytes(args[0], None, true), self.known_bytes(args[1], None, true), args[0]) else { return Ok(None) };
                a.push(0);
                let at = doff + have.len() as i64;
                self.check(d, at, a.len())?;
                if self.st.objs[&d].read_only {
                    return abort("write to a constant");
                }
                let bytes: Vec<B> = a.iter().map(|c| B::K(*c)).collect();
                self.write(d, at as usize, &bytes, true);
                Some(args[0])
            }
            _ => None,
        })
    }

    unsafe fn string_function(&mut self, i: LLVMValueRef, name: &str, args: &[V], env: &HashMap<LLVMValueRef, V>) -> Res<Option<V>> {
        let reads = matches!((name, args.len()), ("strlen", 1) | ("strchrnul", 2) | ("memchr", 3));
        if !reads && (name, args.len()) != ("stpcpy", 2) {
            return Ok(None);
        }
        let from = if name == "stpcpy" { args[1] } else { args[0] };
        let mut answer = None;
        if let V::P(id, off) = from {
            self.ensure(id)?;
            let o = &self.st.objs[&id];
            if o.kind != Kind::Func && off >= 0 && (off as usize) <= o.bytes.len() {
                let bytes = &o.bytes[off as usize..];
                let stop = match name {
                    "strchrnul" => const_int(args[1]).map(|c| c as u8),
                    "memchr" => const_int(args[1]).map(|c| c as u8),
                    _ => Some(0),
                };
                let limit = if name == "memchr" { const_int(args[2]).map(|n| n as usize) } else { Some(usize::MAX) };
                if let (Some(stop), Some(limit)) = (stop, limit) {
                    let mut found = None;
                    let mut known = true;
                    for (k, b) in bytes.iter().enumerate() {
                        if k >= limit {
                            break;
                        }
                        match b {
                            B::K(c) if *c == stop || (*c == 0 && name != "memchr") => {
                                found = Some(k);
                                break;
                            }
                            B::K(_) => {}
                            _ => {
                                known = false;
                                break;
                            }
                        }
                    }
                    if name == "memchr" && found.is_none() && known && limit <= bytes.len() {
                        return Ok(Some(V::C(LLVMConstNull(self.ptrt))));
                    }
                    if let (Some(k), true) = (found, known) {
                        answer = Some(match name {
                            "strlen" => V::C(LLVMConstInt(LLVMTypeOf(i), k as u64, 0)),
                            "stpcpy" => {
                                let V::P(d, doff) = args[0] else { return Ok(None) };
                                let src = bytes[..=k].to_vec();
                                self.check(d, doff, k + 1)?;
                                if self.st.objs[&d].read_only {
                                    return abort("write to a constant");
                                }
                                self.write(d, doff as usize, &src, true);
                                V::P(d, doff + k as i64)
                            }
                            _ => V::P(id, off + k as i64),
                        });
                    }
                }
            }
        }
        if answer.is_some() || !reads {
            return Ok(answer);
        }
        self.flush_all();
        let c = self.emit(i, env, false)?;
        self.loud(&format!("a call left in place: {}", name));
        *self.residual.entry(name.to_string()).or_default() += 1;
        Ok(Some(V::R(c)))
    }

    /// The allocator is not evaluated: its calls stay, and what they return
    /// is taken to be fresh memory nothing else points to. An allocation is
    /// taken to succeed.
    unsafe fn allocator(&mut self, i: LLVMValueRef, name: &str, args: &[V], env: &HashMap<LLVMValueRef, V>) -> Res<Option<Option<V>>> {
        self.note = "allocator";
        let heap = |ev: &Ev, v: V| match v {
            V::P(id, 0) => ev.st.objs.get(&id).map(|o| o.kind == Kind::Heap && !o.dead).unwrap_or(false),
            _ => false,
        };
        const LIMIT: u64 = 1 << 28;
        // The C library's own names for the same entry points.
        let name = match name {
            "__libc_malloc" | "__libc_malloc_impl" | "default_malloc" => "malloc",
            "__libc_calloc" => "calloc",
            "__libc_realloc" => "realloc",
            "__libc_free" => "free",
            n => n,
        };
        match (name, args.len()) {
            ("malloc", 1) | ("calloc", 2) => {
                let c = self.emit(i, env, false)?;
                self.loud(&format!("a call left in place: {}", name));
                *self.residual.entry(name.to_string()).or_default() += 1;
                let size = if name == "malloc" {
                    const_int(args[0])
                } else {
                    const_int(args[0]).zip(const_int(args[1])).and_then(|(a, b)| a.checked_mul(b))
                };
                let Some(size) = size.filter(|&s| s <= LIMIT) else {
                    // An object of its own all the same: of a size and
                    // contents not known, which no other pointer is into.
                    let id = self.fresh();
                    let mut o = Obj::new(Kind::Heap, Vec::new(), c, 16, false);
                    o.all_unknown = true;
                    self.insert(id, o);
                    self.q_of.insert(c, id);
                    return Ok(Some(Some(V::Q(id, c))));
                };
                let fill = if name == "malloc" { B::Undef } else { B::K(0) };
                let id = self.fresh();
                self.insert(id, Obj::new(Kind::Heap, vec![fill; size as usize], c, 16, false));
                Ok(Some(Some(V::P(id, 0))))
            }
            ("realloc", 2) => {
                let old = match args[0] {
                    V::P(id, 0) if heap(self, args[0]) => Some(id),
                    V::C(c) if LLVMIsNull(c) != 0 => None,
                    V::P(id, _) => {
                        self.escape(id)?;
                        self.flush_all();
                        let c = self.emit(i, env, true)?;
                        self.havoc();
                        return Ok(Some(Some(V::R(c))));
                    }
                    _ => {
                        let c = self.emit(i, env, true)?;
                        return Ok(Some(Some(V::R(c))));
                    }
                };
                if let Some(id) = old {
                    self.flush(id);
                }
                let c = self.emit(i, env, false)?;
                self.loud(&format!("a call left in place: {}", name));
                *self.residual.entry(name.to_string()).or_default() += 1;
                let Some(size) = const_int(args[1]).filter(|&s| s <= LIMIT) else {
                    let mut escaped = false;
                    if let Some(id) = old {
                        escaped = self.st.objs[&id].escaped;
                        if !escaped {
                            // What it held may be read back from the new one.
                            self.leak_pointees(id, None);
                        }
                        self.obj_mut(id).dead = true;
                    }
                    let id = self.fresh();
                    let mut o = Obj::new(Kind::Heap, Vec::new(), c, 16, escaped);
                    o.all_unknown = true;
                    self.insert(id, o);
                    self.q_of.insert(c, id);
                    return Ok(Some(Some(V::Q(id, c))));
                };
                let mut bytes = vec![B::Undef; size as usize];
                let mut escaped = false;
                if let Some(id) = old {
                    let o = &self.st.objs[&id];
                    let keep = o.bytes.len().min(bytes.len());
                    bytes[..keep].copy_from_slice(&o.bytes[..keep]);
                    escaped = o.escaped;
                    let o = self.obj_mut(id);
                    o.dead = true;
                    o.bytes = Vec::new();
                    o.dirty = Vec::new();
                }
                let id = self.fresh();
                self.insert(id, Obj::new(Kind::Heap, bytes, c, 16, escaped));
                Ok(Some(Some(V::P(id, 0))))
            }
            ("free", 1) => {
                if heap(self, args[0]) {
                    let V::P(id, _) = args[0] else { unreachable!() };
                    self.emit(i, env, false)?;
                    let o = self.obj_mut(id);
                    o.dead = true;
                    o.bytes = Vec::new();
                    o.dirty = Vec::new();
                } else {
                    self.emit(i, env, true)?;
                }
                Ok(Some(None))
            }
            _ => Ok(None),
        }
    }
}

// ---- run-time branches ---------------------------------------------------

impl Ev {
    unsafe fn set_block(&mut self, b: LLVMBasicBlockRef) {
        self.cur = b;
        LLVMPositionBuilderAtEnd(self.b, b);
    }

    unsafe fn new_block(&mut self) -> LLVMBasicBlockRef {
        let b = LLVMAppendBasicBlockInContext(self.ctx, self.f, c"mix.t".as_ptr());
        self.blocks.push(b);
        b
    }

    unsafe fn new_slot(&mut self, size: usize, align: u32) -> LLVMValueRef {
        let a = LLVMBuildArrayAlloca(self.ab, self.i8t, LLVMConstInt(self.i64t, size.max(1) as u64, 0), c"mix.slot".as_ptr());
        LLVMSetAlignment(a, align.max(1));
        a
    }

    unsafe fn trace_mark(&self) -> (usize, LLVMBasicBlockRef, LLVMValueRef) {
        (self.blocks.len(), self.cur, LLVMGetLastInstruction(self.cur))
    }

    /// Take back everything emitted since the mark.
    unsafe fn trace_rollback(&mut self, m: (usize, LLVMBasicBlockRef, LLVMValueRef)) {
        let doomed = self.blocks.split_off(m.0);
        self.shared.retain(|_, e| e.1 < m.0);
        let mut insts = Vec::new();
        for &b in &doomed {
            insts.extend(ir::instructions(b));
        }
        let mut l = LLVMGetLastInstruction(m.1);
        while !l.is_null() && l != m.2 {
            insts.push(l);
            l = LLVMGetPreviousInstruction(l);
        }
        for &i in &insts {
            // What was learnt about a value goes with it.
            self.q_of.remove(&i);
            self.exact_of.remove(&i);
            let ty = LLVMTypeOf(i);
            if LLVMGetTypeKind(ty) != LLVMTypeKind::LLVMVoidTypeKind {
                LLVMReplaceAllUsesWith(i, LLVMGetUndef(ty));
            }
        }
        for &i in &insts {
            LLVMInstructionEraseFromParent(i);
        }
        for b in doomed {
            LLVMDeleteBasicBlock(b);
        }
        self.set_block(m.1);
    }

    /// The block every path from `bb` to a return goes through first.
    unsafe fn ipdom(&mut self, f: LLVMValueRef, bb: LLVMBasicBlockRef) -> Option<LLVMBasicBlockRef> {
        if let Some(m) = self.ipdoms.get(&f) {
            return m.get(&bb).copied();
        }
        let blocks = ir::blocks(f);
        let n = blocks.len();
        let index: HashMap<LLVMBasicBlockRef, usize> = blocks.iter().enumerate().map(|(i, b)| (*b, i)).collect();
        // The graph turned round, with one more node (n) every return leads to.
        let mut succs: Vec<Vec<usize>> = vec![Vec::new(); n + 1];
        let mut preds: Vec<Vec<usize>> = vec![Vec::new(); n + 1];
        for (i, &b) in blocks.iter().enumerate() {
            let t = LLVMGetBasicBlockTerminator(b);
            if t.is_null() {
                continue;
            }
            if LLVMGetInstructionOpcode(t) == LLVMOpcode::LLVMRet {
                succs[n].push(i);
                preds[i].push(n);
            }
            for k in 0..LLVMGetNumSuccessors(t) {
                let s = index[&LLVMGetSuccessor(t, k)];
                succs[s].push(i);
                preds[i].push(s);
            }
        }
        let mut order = Vec::new();
        let mut seen = vec![false; n + 1];
        let mut stack = vec![(n, 0usize)];
        seen[n] = true;
        while let Some((node, k)) = stack.pop() {
            if k < succs[node].len() {
                stack.push((node, k + 1));
                let s = succs[node][k];
                if !seen[s] {
                    seen[s] = true;
                    stack.push((s, 0));
                }
            } else {
                order.push(node);
            }
        }
        let mut number = vec![usize::MAX; n + 1];
        for (k, &node) in order.iter().enumerate() {
            number[node] = k;
        }
        let mut idom = vec![usize::MAX; n + 1];
        idom[n] = n;
        let mut changed = true;
        while changed {
            changed = false;
            for &node in order.iter().rev() {
                if node == n {
                    continue;
                }
                let mut new = usize::MAX;
                for &p in &preds[node] {
                    if idom[p] == usize::MAX {
                        continue;
                    }
                    if new == usize::MAX {
                        new = p;
                        continue;
                    }
                    let (mut a, mut b) = (p, new);
                    while a != b {
                        while number[a] < number[b] {
                            a = idom[a];
                        }
                        while number[b] < number[a] {
                            b = idom[b];
                        }
                    }
                    new = a;
                }
                if new != idom[node] {
                    idom[node] = new;
                    changed = true;
                }
            }
        }
        let mut m = HashMap::new();
        for (i, &b) in blocks.iter().enumerate() {
            if idom[i] != usize::MAX && idom[i] != n {
                m.insert(b, blocks[idom[i]]);
            }
        }
        let r = m.get(&bb).copied();
        self.ipdoms.insert(f, Rc::new(m));
        r
    }

    /// Evaluate every arm of a branch on a run-time value, each in its own
    /// blocks of the trace, and bring the arms that come back together.
    #[allow(clippy::too_many_arguments)]
    unsafe fn fork(
        &mut self,
        f: LLVMValueRef,
        i: LLVMValueRef,
        env: &mut Env,
        bb: LLVMBasicBlockRef,
        depth: u32,
        slots: &mut Vec<ObjId>,
        act: u64,
        long: bool,
    ) -> Res<Joined> {
        if self.active.contains(&(act, i)) {
            return Err(Stop::Loop(act, i));
        }
        self.hforks += 1;
        if self.worth > 0 {
            // A call in progress whose branches nearly all hang on what is
            // not known is given up, innermost first.
            for &(id, steps0, forks0, wasted0) in self.frames.iter().skip(4).rev() {
                let forks = self.hforks - forks0;
                let steps = (self.steps - steps0).saturating_sub(self.wasted - wasted0);
                if forks >= 4 * self.worth_min && steps / forks < self.worth / 3 {
                    return Err(Stop::GiveUp(id));
                }
            }
        }
        if self.active.len() >= self.fork_depth {
            // Too little is known here for evaluation to pay.
            return abort("too many run-time branches inside one another");
        }
        let j = self.ipdom(f, bb);
        let tmark = self.trace_mark();
        let base = self.st.clone();
        let seen = self.visits.entry((act, i)).or_default();
        *seen += 1;
        let often = long || *seen > 2000;
        let t = self.emit(i, env, true)?;
        let mut arms: Vec<(LLVMBasicBlockRef, LLVMBasicBlockRef)> = Vec::new();
        for k in 0..LLVMGetNumSuccessors(i) {
            let s = LLVMGetSuccessor(i, k);
            let tb = match arms.iter().find(|a| a.0 == s) {
                Some(a) => a.1,
                None => {
                    let nb = self.new_block();
                    arms.push((s, nb));
                    nb
                }
            };
            LLVMSetSuccessor(t, k, tb);
        }
        self.forks += 1;
        *self.fork_sites.entry(ir::name(f)).or_default() += 1;
        if self.why.iter().any(|w| *w == ir::name(f) || (w == "*" && self.in_deopt == 0)) && (self.why_seen.insert(i) || std::env::var("MIX_WHY_AGAIN").is_ok()) {
            // Say what the branch depends on, back through its block.
            eprintln!("mix: why: in {}: {}", ir::name(f), ir::text(i).trim());
            if let V::R(r) = self.opnd(env, LLVMGetOperand(i, 0)) {
                // The run-time value, back through the trace.
                let mut work = vec![(r, 0)];
                let mut shown = 0;
                while let Some((x, d)) = work.pop() {
                    if shown > 14 || d > 6 || LLVMIsAInstruction(x).is_null() {
                        continue;
                    }
                    shown += 1;
                    eprintln!("mix: why:   {}{}", "  ".repeat(d), ir::text(x).trim());
                    for k in (0..LLVMGetNumOperands(x) as u32).rev() {
                        work.push((LLVMGetOperand(x, k), d + 1));
                    }
                }
            }
        }
        let first = if often && !self.loops_of(f, bb).is_empty() {
            Err(Stop::Loop(act, i))
        } else {
            self.explore(f, i, arms, j, env, bb, depth, slots, act)
        };
        match first {
            Err(Stop::Loop(a, li)) if (a, li) == (act, i) => {
                // The branch decides whether a loop goes round again. Leave
                // the loop as a loop: the innermost that works.
                self.trace_rollback(tmark);
                self.st = base.clone();
                let regions = self.loops_of(f, bb);
                for region in regions {
                    match self.residual_loop(f, i, &region, env, bb, depth, slots, act) {
                        Err(Stop::Loop(a, li)) if (a, li) == (act, i) => {
                            self.trace_rollback(tmark);
                            self.st = base.clone();
                        }
                        Err(e) => {
                            if !matches!(e, Stop::Halt | Stop::Split(_)) {
                                self.trace_rollback(tmark);
                            }
                            return Err(e);
                        }
                        Ok(j) => return Ok(j),
                    }
                }
                abort("a loop that is not a loop of the function")
            }
            Err(e) => {
                if !matches!(e, Stop::Halt | Stop::Split(_)) {
                    self.trace_rollback(tmark);
                }
                Err(e)
            }
            Ok(j) => Ok(j),
        }
    }

    /// Evaluate each arm from its block of the function, in its block of
    /// the trace, up to `j`, and merge the arms that get there.
    #[allow(clippy::too_many_arguments)]
    unsafe fn explore(
        &mut self,
        f: LLVMValueRef,
        i: LLVMValueRef,
        arms: Vec<(LLVMBasicBlockRef, LLVMBasicBlockRef)>,
        j: Option<LLVMBasicBlockRef>,
        env: &mut Env,
        bb: LLVMBasicBlockRef,
        depth: u32,
        slots: &mut Vec<ObjId>,
        act: u64,
    ) -> Res<Joined> {
        let base = self.st.clone();
        self.active.push((act, i));
        let mut ends = Vec::new();
        let mut failure = None;
        for (succ, tb) in arms {
            self.st = base.clone();
            self.set_block(tb);
            self.touched.push(HashSet::new());
            let mut penv = env.clone();
            let mut pslots = slots.clone();
            let r = if Some(succ) == j {
                self.apply_phis(succ, bb, &mut penv).map(|_| End::Reached)
            } else if self.cold_arms && self.cold(succ) {
                self.bail_to(f, succ, &penv);
                Err(Stop::Halt)
            } else {
                self.run_blocks(f, &mut penv, succ, bb, j, depth, &mut pslots, act)
            };
            let touched = self.touched.pop().unwrap();
            match r {
                Ok(end) => ends.push(PathEnd {
                    block: self.cur,
                    env: penv,
                    slots: pslots,
                    state: self.st.clone(),
                    touched,
                    ret: match end {
                        End::Ret(v) => Some(v),
                        End::Reached => None,
                    },
                    child: false,
                }),
                Err(Stop::Halt) => {}
                Err(Stop::Split(outs)) => {
                    for mut o in outs {
                        o.touched.extend(touched.iter().copied());
                        ends.push(PathEnd { block: o.block, env: penv.clone(), slots: pslots.clone(), state: o.state, touched: o.touched, ret: Some(o.ret), child: o.child });
                    }
                }
                Err(e) => {
                    failure = Some(e);
                    break;
                }
            }
        }
        self.active.pop();
        if let Some(e) = failure {
            self.st = base;
            return Err(e);
        }
        // Where the arms hold different known addresses in the same place
        // (which command to run next, say), meeting here would lose them:
        // each arm goes on to the function's end instead.
        let mut apart = ends.iter().any(|e| e.ret.is_some()) && ends.iter().any(|e| e.ret.is_none());
        if !apart && ends.len() > 1 && ends.iter().all(|e| e.ret.is_none()) && self.active.len() < self.apart_depth && self.addresses_part(&ends) {
            apart = true;
            self.kept_apart += 1;
        }
        // Where one arm ran to the function's end, the others do too.
        if apart {
            let mut done = Vec::new();
            self.active.push((act, i));
            let mut failed = None;
            for mut e in ends {
                if failed.is_some() {
                    break;
                }
                if e.ret.is_some() {
                    done.push(e);
                    continue;
                }
                self.st = e.state.clone();
                self.set_block(e.block);
                self.touched.push(std::mem::take(&mut e.touched));
                let r = self.run_blocks(f, &mut e.env, j.unwrap(), std::ptr::null_mut(), None, depth, &mut e.slots, act);
                e.touched = self.touched.pop().unwrap();
                match r {
                    Ok(End::Ret(v)) => {
                        e.ret = Some(v);
                        e.block = self.cur;
                        e.state = self.st.clone();
                        done.push(e);
                    }
                    Ok(End::Reached) => unreachable!(),
                    Err(Stop::Halt) => {}
                    Err(Stop::Split(outs)) => {
                        for mut o in outs {
                            o.touched.extend(e.touched.iter().copied());
                            done.push(PathEnd { block: o.block, env: e.env.clone(), slots: e.slots.clone(), state: o.state, touched: o.touched, ret: Some(o.ret), child: o.child });
                        }
                    }
                    Err(x) => failed = Some(x),
                }
            }
            self.active.pop();
            if let Some(x) = failed {
                self.st = base;
                return Err(x);
            }
            ends = done;
        }
        if ends.iter().any(|e| e.child) && ends.iter().any(|e| !e.child) {
            // The sides of a fork stay apart; each side's own arms meet.
            let mut outs = Vec::new();
            for side in [true, false] {
                let (group, rest): (Vec<PathEnd>, Vec<PathEnd>) = ends.into_iter().partition(|e| e.child == side);
                ends = rest;
                if group.is_empty() {
                    continue;
                }
                let mut touched: HashSet<ObjId> = HashSet::new();
                for e in &group {
                    touched.extend(e.touched.iter().copied());
                }
                let mut genv = env.clone();
                let mut gslots = slots.clone();
                self.touched.push(HashSet::new());
                let ret = self.merge(f, &base, group, &mut genv, &mut gslots);
                touched.extend(self.touched.pop().unwrap());
                outs.push(Out { state: self.st.clone(), block: self.cur, ret: ret.expect("a side of a fork that did not reach the function's end"), child: side, touched });
            }
            return Err(Stop::Split(outs));
        }
        if ends.is_empty() {
            return Err(Stop::Halt);
        }
        if ends.len() > 1 && ends.iter().all(|e| e.ret.is_some()) {
            // At the function's end its stack slots that never needed an
            // address are gone; they do not take part in the meeting.
            let keep = self.st.clone();
            for e in ends.iter_mut() {
                self.st = e.state.clone();
                self.touched.push(HashSet::new());
                for id in std::mem::take(&mut e.slots) {
                    if self.st.objs.get(&id).map(|o| o.rt.is_null()).unwrap_or(false) {
                        self.remove(id);
                        e.touched.remove(&id);
                    } else {
                        e.slots.push(id);
                    }
                }
                self.touched.pop();
                e.state = self.st.clone();
            }
            self.st = keep;
        }
        let ret = self.merge(f, &base, ends, env, slots);
        Ok(match ret {
            Some(v) => Joined::Ret(v),
            None => Joined::At(j.expect("arms met without a meeting point")),
        })
    }

    /// Copy a loop of the function into the trace as it stands, entered
    /// where the evaluation is now (at the branch `i`, which ends `bb`).
    /// Whatever the loop can reach is unknown afterwards; evaluation goes
    /// on from each way out of it.
    #[allow(clippy::too_many_arguments)]
    unsafe fn residual_loop(
        &mut self,
        f: LLVMValueRef,
        i: LLVMValueRef,
        region: &HashSet<LLVMBasicBlockRef>,
        env: &mut Env,
        bb: LLVMBasicBlockRef,
        depth: u32,
        slots: &mut Vec<ObjId>,
        act: u64,
    ) -> Res<Joined> {
        self.note = "residual_loop";
        let blocks: Vec<LLVMBasicBlockRef> = ir::blocks(f).into_iter().filter(|b| region.contains(b)).collect();
        let mut inside: HashSet<LLVMValueRef> = HashSet::new();
        for &b in &blocks {
            inside.extend(self.insts_of(b).iter().copied());
        }
        // What the loop is given: values from outside it.
        let mut given_v: Vec<(LLVMValueRef, V)> = Vec::new();
        let mut seen: HashSet<LLVMValueRef> = HashSet::new();
        let mut consts: Vec<ObjId> = Vec::new();
        let mut callees: Vec<Option<LLVMValueRef>> = Vec::new();
        let mut calls = false;
        for &b in &blocks {
            for &x in self.insts_of(b).iter() {
                for k in 0..LLVMGetNumOperands(x) as u32 {
                    let op = LLVMGetOperand(x, k);
                    if LLVMValueIsBasicBlock(op) != 0
                        || LLVMGetTypeKind(LLVMTypeOf(op)) == LLVMTypeKind::LLVMMetadataTypeKind
                        || !LLVMIsAInlineAsm(op).is_null()
                        || inside.contains(&op)
                        || !seen.insert(op)
                    {
                        continue;
                    }
                    if !LLVMIsAConstant(op).is_null() {
                        if let V::P(id, _) = self.eval_const(op) {
                            self.ensure(id)?;
                            consts.push(id);
                        }
                        continue;
                    }
                    let Some(&v) = env.get(&op) else {
                        return abort("a loop uses a value of an earlier block");
                    };
                    if let V::P(id, _) | V::Q(id, _) = v {
                        self.ensure(id)?;
                    }
                    given_v.push((op, v));
                }
                if LLVMGetInstructionOpcode(x) == LLVMOpcode::LLVMCall {
                    let callee = LLVMGetCalledValue(x);
                    if !LLVMIsAInlineAsm(callee).is_null() {
                        calls = true;
                        continue;
                    }
                    let callee = if LLVMIsAGlobalAlias(callee).is_null() { callee } else { LLVMAliasGetAliasee(callee) };
                    if LLVMIsAFunction(callee).is_null() {
                        calls = true;
                        callees.push(None);
                    } else if LLVMGetIntrinsicID(callee) == 0 {
                        calls = true;
                        callees.push(Some(callee));
                    } else {
                        let n = ir::name(callee);
                        let harmless = ["llvm.dbg.", "llvm.lifetime.", "llvm.assume", "llvm.expect.", "llvm.donothing"].iter().any(|p| n.starts_with(p));
                        let pointers = (0..LLVMGetNumArgOperands(x))
                            .any(|k| LLVMGetTypeKind(LLVMTypeOf(LLVMGetOperand(x, k))) == LLVMTypeKind::LLVMPointerTypeKind);
                        if !harmless && pointers {
                            calls = true;
                        }
                    }
                }
            }
        }
        // What it can write. Without calls that can be worked out from its
        // stores; with them, anything whose address has left the model.
        let mut asy = false;
        for c in &callees {
            asy |= match c {
                Some(c) => self.may_async(*c),
                None => true,
            };
        }
        if asy {
            self.set_asynch();
        }
        // Calls to known functions that cannot reach everything are
        // followed; a call through a pointer is not.
        let mut reaches = Vec::new();
        let mut followed = true;
        for c in &callees {
            match c {
                None => followed = false,
                Some(c) => {
                    let r = self.reach_of(*c);
                    followed &= !r.all;
                    reaches.push(r);
                }
            }
        }
        let writes = if calls && !followed { None } else { self.loop_writes(&blocks, &inside, &given_v) };
        if self.log_havoc > 0 {
            let frame = self.va_stack.last().map(|f| ir::name(f.0)).unwrap_or_default();
            match &writes {
                None => eprintln!("mix: loop in {}: not analysed (calls {}, followed {})", frame, calls, followed),
                Some((w, l, r, wild)) => eprintln!("mix: loop in {}: writes {:?}, stores addresses of {:?}, hands to calls {:?}, unknown handed {}", frame, w, l, r, wild),
            }
        }
        match &writes {
            Some((_, leaked, roots, _)) => {
                for &id in leaked.iter().chain(roots.iter()) {
                    if self.ensure(id).is_ok() && self.st.objs[&id].kind != Kind::Func && !self.st.objs[&id].read_only {
                        self.escape(id)?;
                    }
                }
                for r in &reaches {
                    self.escape_reach(Some(r.clone()))?;
                }
            }
            None => {
                for &(_, v) in &given_v {
                    if let V::P(id, _) | V::Q(id, _) = v {
                        self.escape(id)?;
                    }
                }
                for &id in &consts {
                    if self.st.objs[&id].kind != Kind::Func && !self.st.objs[&id].read_only {
                        self.escape(id)?;
                    }
                }
                for c in &callees {
                    match c {
                        None => self.escape_reach(None)?,
                        Some(c) => {
                            let r = self.reach_of(*c);
                            self.escape_reach(Some(r))?;
                        }
                    }
                }
            }
        }
        let mut given: HashMap<LLVMValueRef, LLVMValueRef> = HashMap::new();
        for &(op, v) in &given_v {
            let val = self.mat(v, LLVMTypeOf(op));
            given.insert(op, val);
        }
        // The branch itself is taken here, on the values as they are now.
        let mut now = Vec::new();
        for k in 0..LLVMGetNumOperands(i) as u32 {
            let op = LLVMGetOperand(i, k);
            if LLVMValueIsBasicBlock(op) != 0 {
                continue;
            }
            let v = self.opnd(env, op);
            if let (V::P(id, _) | V::Q(id, _), None) = (v, &writes) {
                self.ensure(id)?;
                self.escape(id)?;
            }
            now.push((k, self.mat(v, LLVMTypeOf(op))));
        }
        self.flush_all();

        let mut copy: HashMap<LLVMBasicBlockRef, LLVMBasicBlockRef> = HashMap::new();
        for &b in &blocks {
            let nb = self.new_block();
            copy.insert(b, nb);
        }
        let from = self.cur;
        let mut arms: Vec<(LLVMBasicBlockRef, LLVMBasicBlockRef)> = Vec::new();
        let mut made = Vec::new();
        for &b in &blocks {
            LLVMPositionBuilderAtEnd(self.b, copy[&b]);
            for &x in self.insts_of(b).iter() {
                let c = LLVMInstructionClone(x);
                if !LLVMIsACallInst(c).is_null() {
                    self.note_as_written(c);
                    LLVMSetTailCallKind(c, llvm_sys::LLVMTailCallKind::LLVMTailCallKindNone);
                }
                LLVMInsertIntoBuilder(self.b, c);
                given.insert(x, c);
                made.push(c);
            }
        }
        self.set_block(from);
        let t = LLVMInstructionClone(i);
        LLVMInsertIntoBuilder(self.b, t);
        for (k, v) in now {
            LLVMSetOperand(t, k, v);
        }
        made.push(t);
        for c in made {
            for k in 0..LLVMGetNumOperands(c) as u32 {
                let op = LLVMGetOperand(c, k);
                if c == t && LLVMValueIsBasicBlock(op) == 0 {
                    continue;
                }
                if LLVMValueIsBasicBlock(op) != 0 {
                    let target = LLVMValueAsBasicBlock(op);
                    let to = match copy.get(&target) {
                        Some(&nb) => nb,
                        None => match arms.iter().find(|a| a.0 == target) {
                            Some(a) => a.1,
                            None => {
                                let nb = self.new_block();
                                arms.push((target, nb));
                                nb
                            }
                        },
                    };
                    LLVMSetOperand(c, k, LLVMBasicBlockAsValue(to));
                } else if let Some(&v) = given.get(&op) {
                    LLVMSetOperand(c, k, v);
                }
            }
        }
        for c in &callees {
            let mods = self.mods_of(c.unwrap_or(std::ptr::null_mut()));
            self.wipe_mods(&mods);
        }
        match writes {
            None => self.havoc(),
            Some((written, _, mut roots, wild_call)) => {
                for id in written {
                    self.wipe(id, None);
                }
                if !wild_call {
                    for (o, x) in std::mem::take(&mut self.carried) {
                        if let Some(obj) = self.st.objs.get_mut(&o) {
                            Rc::make_mut(obj).points = Some(x);
                        }
                    }
                }
                for r in &reaches {
                    for &g in &r.globals {
                        if LLVMIsGlobalConstant(g) == 0 && LLVMIsThreadLocal(g) == 0 {
                            roots.push(self.global_id(g));
                        }
                    }
                }
                if wild_call {
                    self.havoc();
                }
                for &id in &roots {
                    let _ = self.ensure(id);
                }
                self.havoc_from(roots);
            }
        }
        self.rloops += 1;
        *self.loop_sites.entry(ir::name(f)).or_default() += 1;

        // The arms meet at the first block outside the loop that every
        // path from here goes through.
        let mut j = self.ipdom(f, bb);
        while let Some(x) = j {
            if !region.contains(&x) {
                break;
            }
            j = self.ipdom(f, x);
        }
        if arms.is_empty() {
            return Err(Stop::Halt);
        }
        self.explore(f, i, arms, j, env, bb, depth, slots, act)
    }

    /// The objects a loop without calls can write, and those whose address
    /// it can store somewhere; `None` when a store's target cannot be
    /// worked out. Pointers are followed through the stack slots that
    /// carry them round the loop.
    unsafe fn loop_writes(
        &mut self,
        blocks: &[LLVMBasicBlockRef],
        inside: &HashSet<LLVMValueRef>,
        given: &[(LLVMValueRef, V)],
    ) -> Option<(Vec<ObjId>, Vec<ObjId>, Vec<ObjId>, bool)> {
        use std::collections::BTreeSet;
        #[derive(Clone, Default, PartialEq)]
        struct Pts {
            wild: bool,
            /// It may be a value that is no address: null, a number.
            other: bool,
            objs: BTreeSet<ObjId>,
        }
        impl Pts {
            fn add(&mut self, o: &Pts) {
                self.wild |= o.wild;
                self.other |= o.other;
                self.objs.extend(o.objs.iter().copied());
            }
        }
        let given: HashMap<LLVMValueRef, V> = given.iter().copied().collect();
        let mut pts: HashMap<LLVMValueRef, Pts> = HashMap::new();
        let mut contents: HashMap<ObjId, Pts> = HashMap::new();
        let mut written: BTreeSet<ObjId> = BTreeSet::new();
        let mut leaked: BTreeSet<ObjId> = BTreeSet::new();
        let mut roots: BTreeSet<ObjId> = BTreeSet::new();
        let mut wild_call = false;
        let wide = |ev: &Ev, ty: LLVMTypeRef| match LLVMGetTypeKind(ty) {
            LLVMTypeKind::LLVMPointerTypeKind => true,
            LLVMTypeKind::LLVMIntegerTypeKind => LLVMGetIntTypeWidth(ty) >= 64,
            LLVMTypeKind::LLVMFloatTypeKind | LLVMTypeKind::LLVMDoubleTypeKind | LLVMTypeKind::LLVMVoidTypeKind => false,
            _ => LLVMSizeOfTypeInBits(ev.td, ty) >= 64,
        };
        let mut insts = Vec::new();
        for &b in blocks {
            insts.extend(self.insts_of(b).iter().copied());
        }
        loop {
            let mut changed = false;
            for &x in &insts {
                let op = LLVMGetInstructionOpcode(x);
                let n = LLVMGetNumOperands(x) as u32;
                let mut of = Vec::with_capacity(n as usize);
                for k in 0..n {
                    let o = LLVMGetOperand(x, k);
                    let p = if LLVMValueIsBasicBlock(o) != 0 || LLVMGetTypeKind(LLVMTypeOf(o)) == LLVMTypeKind::LLVMMetadataTypeKind || !LLVMIsAInlineAsm(o).is_null() {
                        Pts::default()
                    } else if inside.contains(&o) {
                        pts.get(&o).cloned().unwrap_or_default()
                    } else {
                        let v = if !LLVMIsAConstant(o).is_null() { self.eval_const(o) } else { *given.get(&o)? };
                        match v {
                            V::P(id, _) | V::Q(id, _) => Pts { wild: false, other: false, objs: [id].into_iter().collect() },
                            V::C(_) => Pts { wild: false, other: true, objs: BTreeSet::new() },
                            V::R(_) => Pts { wild: wide(self, LLVMTypeOf(o)), other: true, objs: BTreeSet::new() },
                        }
                    };
                    of.push(p);
                }
                let mut result = Pts::default();
                match op {
                    LLVMOpcode::LLVMLoad => {
                        if of[0].wild {
                            result.wild = true;
                        }
                        for &o in &of[0].objs {
                            if !contents.contains_key(&o) {
                                let mut c = Pts::default();
                                if self.ensure(o).is_err() {
                                    c.wild = true;
                                } else {
                                    let obj = &self.st.objs[&o];
                                    if obj.all_unknown {
                                        c.wild = true;
                                    }
                                    for b in &obj.bytes {
                                        match b {
                                            B::P(t, _, _) => {
                                                c.objs.insert(*t);
                                            }
                                            B::R(v, _, _) if self.q_of.contains_key(v) => {
                                                c.objs.insert(self.q_of[v]);
                                            }
                                            B::U | B::R(..) => c.wild = true,
                                            _ => c.other = true,
                                        }
                                    }
                                }
                                contents.insert(o, c);
                            }
                            result.add(&contents[&o]);
                        }
                        if !wide(self, LLVMTypeOf(x)) {
                            result = Pts::default();
                        }
                    }
                    LLVMOpcode::LLVMStore => {
                        if of[1].wild {
                            if self.log_havoc > 0 {
                                eprintln!("mix: loop: a store to an address not known: {}", ir::text(x).trim());
                            }
                            return None;
                        }
                        for &o in &of[1].objs {
                            written.insert(o);
                            let c = contents.entry(o).or_default();
                            let before = c.clone();
                            c.add(&of[0]);
                            if *c != before {
                                changed = true;
                            }
                        }
                        leaked.extend(of[0].objs.iter().copied());
                    }
                    LLVMOpcode::LLVMAtomicRMW | LLVMOpcode::LLVMAtomicCmpXchg | LLVMOpcode::LLVMAlloca | LLVMOpcode::LLVMVAArg => return None,
                    LLVMOpcode::LLVMCall => {
                        result.wild = wide(self, LLVMTypeOf(x));
                        let callee = LLVMGetCalledValue(x);
                        if !LLVMIsAInlineAsm(callee).is_null() {
                            // A system call gives back a count or an error,
                            // but for those that map memory.
                            let mut len = 0usize;
                            let text = LLVMGetInlineAsmAsmString(callee, &mut len);
                            let n = LLVMGetOperand(x, 0);
                            if std::slice::from_raw_parts(text as *const u8, len) == b"syscall"
                                && !LLVMIsAConstantInt(n).is_null()
                                && !matches!(LLVMConstIntGetZExtValue(n), 9 | 12 | 25)
                            {
                                result.wild = false;
                            }
                        }
                        let quiet = LLVMIsAInlineAsm(callee).is_null()
                            && !LLVMIsAFunction(callee).is_null()
                            && LLVMGetIntrinsicID(callee) != 0
                            && !(0..LLVMGetNumArgOperands(x)).any(|k| LLVMGetTypeKind(LLVMTypeOf(LLVMGetOperand(x, k))) == LLVMTypeKind::LLVMPointerTypeKind);
                        if !quiet {
                            // The callee may write to what it is handed, and
                            // to all that can be reached from there.
                            let mut work = Vec::new();
                            for k in 0..LLVMGetNumArgOperands(x) as usize {
                                wild_call |= of[k].wild;
                                work.extend(of[k].objs.iter().copied());
                            }
                            let mut seen = BTreeSet::new();
                            while let Some(o) = work.pop() {
                                if !seen.insert(o) {
                                    continue;
                                }
                                roots.insert(o);
                                if !contents.contains_key(&o) {
                                    let mut c = Pts::default();
                                    if self.ensure(o).is_ok() {
                                        for b in &self.st.objs[&o].bytes {
                                            match b {
                                                B::P(t, _, _) => {
                                                    c.objs.insert(*t);
                                                }
                                                B::R(v, _, _) if self.q_of.contains_key(v) => {
                                                    c.objs.insert(self.q_of[v]);
                                                }
                                                _ => {}
                                            }
                                        }
                                    }
                                    contents.insert(o, c);
                                }
                                let c = contents.get_mut(&o).unwrap();
                                if !c.wild {
                                    c.wild = true;
                                    changed = true;
                                }
                                work.extend(c.objs.iter().copied());
                            }
                        }
                    }
                    LLVMOpcode::LLVMICmp | LLVMOpcode::LLVMFCmp | LLVMOpcode::LLVMBr | LLVMOpcode::LLVMSwitch => {}
                    LLVMOpcode::LLVMSelect => {
                        result.add(&of[1]);
                        result.add(&of[2]);
                    }
                    // An address stays in the object it was worked out from.
                    LLVMOpcode::LLVMGetElementPtr => result.add(&of[0]),
                    LLVMOpcode::LLVMPtrToInt | LLVMOpcode::LLVMIntToPtr | LLVMOpcode::LLVMBitCast | LLVMOpcode::LLVMFreeze => result.add(&of[0]),
                    _ => {
                        if wide(self, LLVMTypeOf(x)) {
                            // Arithmetic on an address and numbers gives an
                            // address; on numbers alone, a number.
                            let any = of.iter().any(|p| p.wild || !p.objs.is_empty());
                            for p in &of {
                                if any && !p.wild && p.objs.is_empty() {
                                    continue;
                                }
                                result.add(p);
                            }
                            if !any {
                                result.other = true;
                            }
                        }
                    }
                }
                if pts.get(&x) != Some(&result) && (result.wild || !result.objs.is_empty() || pts.contains_key(&x)) {
                    pts.insert(x, result);
                    changed = true;
                }
            }
            if !changed {
                break;
            }
        }
        // What calls are handed, and all that can be reached from it.
        let mut work: Vec<ObjId> = roots.iter().copied().collect();
        while let Some(o) = work.pop() {
            if let Some(c) = contents.get(&o) {
                for &t in &c.objs {
                    if roots.insert(t) {
                        work.push(t);
                    }
                }
            }
        }
        // A written slot that only ever holds addresses in one object.
        let mut carried = Vec::new();
        for &o in &written {
            if self.log_havoc > 0 {
                let d = self.st.objs.get(&o).map(|ob| format!("{:?} escaped {} len {} first {}", ob.kind, ob.escaped, ob.bytes.len(), match ob.bytes.first() { Some(B::P(t, o, _)) => format!("P({t},{o})"), Some(B::R(v, _, _)) => format!("R q {:?}", self.q_of.get(v)), Some(B::K(_)) => "K".into(), Some(B::U) => "U".into(), _ => "-".into() }));
                match contents.get(&o) {
                    Some(c) => eprintln!("mix: loop slot {o}: wild {} other {} objs {:?}; {:?}", c.wild, c.other, c.objs, d),
                    None => eprintln!("mix: loop slot {o}: no contents; {:?}", d),
                }
            }
            let Some(c) = contents.get(&o) else { continue };
            if c.wild || c.other || c.objs.len() != 1 {
                continue;
            }
            let x = *c.objs.iter().next().unwrap();
            let Some(obj) = self.st.objs.get(&o) else { continue };
            let same = obj.kind == Kind::Alloca
                && !obj.escaped
                && obj.bytes.len() == 8
                && obj.bytes.iter().all(|b| match b {
                    B::P(t, _, _) => *t == x,
                    B::R(v, _, _) => self.q_of.get(v) == Some(&x),
                    _ => false,
                });
            if same {
                carried.push((o, x));
            }
        }
        self.carried = carried;
        Some((written.into_iter().collect(), leaked.into_iter().collect(), roots.into_iter().collect(), wild_call))
    }

    /// The loops of the function a block is in, innermost first, and last
    /// the largest set of blocks that can reach one another through it.
    unsafe fn loops_of(&mut self, f: LLVMValueRef, bb: LLVMBasicBlockRef) -> Vec<Rc<HashSet<LLVMBasicBlockRef>>> {
        if let Some(m) = self.loops.get(&f) {
            return m.get(&bb).cloned().unwrap_or_default();
        }
        let blocks = ir::blocks(f);
        let n = blocks.len();
        let index: HashMap<LLVMBasicBlockRef, usize> = blocks.iter().enumerate().map(|(i, b)| (*b, i)).collect();
        let mut succs: Vec<Vec<usize>> = vec![Vec::new(); n];
        let mut preds: Vec<Vec<usize>> = vec![Vec::new(); n];
        for (i, &b) in blocks.iter().enumerate() {
            let t = LLVMGetBasicBlockTerminator(b);
            if t.is_null() {
                continue;
            }
            for k in 0..LLVMGetNumSuccessors(t) {
                let s = index[&LLVMGetSuccessor(t, k)];
                succs[i].push(s);
                preds[s].push(i);
            }
        }
        let idom = dominators(&succs, &preds, 0);
        let dominates = |a: usize, mut b: usize| loop {
            if a == b {
                return true;
            }
            if idom[b] == usize::MAX || idom[b] == b {
                return false;
            }
            b = idom[b];
        };
        // Natural loops, one per header.
        let mut by_header: BTreeMap<usize, HashSet<usize>> = BTreeMap::new();
        for t in 0..n {
            for &h in &succs[t] {
                if idom[t] != usize::MAX && dominates(h, t) {
                    let body = by_header.entry(h).or_default();
                    body.insert(h);
                    let mut work = vec![t];
                    while let Some(x) = work.pop() {
                        if body.insert(x) {
                            work.extend(preds[x].iter().copied());
                        }
                    }
                }
            }
        }
        let mut sets: Vec<HashSet<usize>> = by_header.into_values().collect();
        // Blocks that reach one another, for loops with more than one way in.
        let reach = |from: usize, edges: &Vec<Vec<usize>>| {
            let mut seen = vec![false; n];
            let mut work = edges[from].clone();
            while let Some(x) = work.pop() {
                if !seen[x] {
                    seen[x] = true;
                    work.extend(edges[x].iter().copied());
                }
            }
            seen
        };
        let mut in_scc = vec![false; n];
        for b in 0..n {
            if in_scc[b] {
                continue;
            }
            let fwd = reach(b, &succs);
            if !fwd[b] {
                continue;
            }
            let back = reach(b, &preds);
            let scc: HashSet<usize> = (0..n).filter(|&x| fwd[x] && back[x]).collect();
            for &x in &scc {
                in_scc[x] = true;
            }
            sets.push(scc);
        }
        sets.sort_by_key(|s| s.len());
        sets.dedup();
        let sets: Vec<Rc<HashSet<LLVMBasicBlockRef>>> =
            sets.into_iter().map(|s| Rc::new(s.into_iter().map(|x| blocks[x]).collect())).collect();
        let mut m: HashMap<LLVMBasicBlockRef, Vec<Rc<HashSet<LLVMBasicBlockRef>>>> = HashMap::new();
        for s in &sets {
            for &b in s.iter() {
                m.entry(b).or_default().push(s.clone());
            }
        }
        let r = m.get(&bb).cloned().unwrap_or_default();
        self.loops.insert(f, Rc::new(m));
        r
    }

    /// Run the functions of a constructor or destructor list, in order.
    unsafe fn table(&mut self, which: &std::ffi::CStr, depth: u32) -> Res<()> {
        let list = LLVMGetNamedGlobal(self.m, which.as_ptr());
        if list.is_null() {
            return Ok(());
        }
        let init = LLVMGetInitializer(list);
        let mut ctors = Vec::new();
        for k in 0..LLVMGetNumOperands(init) as u32 {
            let e = LLVMGetOperand(init, k);
            let prio = LLVMConstIntGetZExtValue(LLVMGetOperand(e, 0));
            let mut f = LLVMGetOperand(e, 1);
            if !LLVMIsAGlobalAlias(f).is_null() {
                f = LLVMAliasGetAliasee(f);
            }
            if !LLVMIsAFunction(f).is_null() {
                ctors.push((prio, k, f));
            }
        }
        ctors.sort();
        for (_, _, f) in ctors {
            let done = LLVMCountBasicBlocks(f) > 0 && LLVMCountParams(f) == 0;
            if done {
                self.run(f, Env::new(), depth + 1, Vec::new())?;
            } else {
                let r = self.reach_of(f);
                self.escape_reach(Some(r))?;
                self.flush_all();
                LLVMBuildCall2(self.b, LLVMGlobalGetValueType(f), f, std::ptr::null_mut(), 0, c"".as_ptr());
                self.havoc();
                self.loud(&format!("a call left in place: {}", &ir::name(f)));
                *self.residual.entry(ir::name(f)).or_default() += 1;
            }
        }
        Ok(())
    }

    /// A call's arguments, as far as they are known, for the report.
    unsafe fn describe_call(&mut self, name: &str, args: &[V]) -> String {
        let mut out = format!("{name}(");
        for (k, a) in args.iter().enumerate() {
            if k > 0 {
                out.push_str(", ");
            }
            out.push_str(&self.describe(*a, 2));
        }
        out.push(')');
        out
    }

    unsafe fn describe(&mut self, v: V, deep: u32) -> String {
        match v {
            V::R(_) | V::Q(..) => "?".to_string(),
            V::C(c) => match const_sint(V::C(c)) {
                Some(k) => k.to_string(),
                None if LLVMIsNull(c) != 0 => "null".to_string(),
                None => "?".to_string(),
            },
            V::P(id, off) => {
                if self.ensure(id).is_err() {
                    return "?".to_string();
                }
                let o = &self.st.objs[&id];
                if o.kind == Kind::Func {
                    return format!("@{}", ir::name(self.gval[&id]));
                }
                if off < 0 || off as usize >= o.bytes.len() {
                    return "?".to_string();
                }
                let rest = o.bytes[off as usize..].to_vec();
                // A string, or a null-terminated vector of them.
                let mut text = Vec::new();
                for b in &rest {
                    match b {
                        B::K(0) => return format!("{:?}", String::from_utf8_lossy(&text)),
                        B::K(c) => text.push(*c),
                        _ => break,
                    }
                }
                if deep > 0 && text.is_empty() {
                    let mut items = Vec::new();
                    for w in rest.chunks(8) {
                        match w[0] {
                            B::P(t, o2, 0) if w.len() == 8 => items.push(self.describe(V::P(t, o2), deep - 1)),
                            B::K(0) if w.iter().all(|b| *b == B::K(0)) => return format!("[{}]", items.join(", ")),
                            _ => break,
                        }
                    }
                }
                "?".to_string()
            }
        }
    }

    /// Bring the arms of a branch together: what they agree on stays known,
    /// what they differ in each arm writes out, and it is unknown after.
    unsafe fn merge(&mut self, f: LLVMValueRef, base: &State, mut ends: Vec<PathEnd>, env: &mut Env, slots: &mut Vec<ObjId>) -> Option<Option<V>> {
        self.note = "merge";
        if ends.len() == 1 {
            let e = ends.pop().unwrap();
            self.st = e.state;
            *env = e.env;
            *slots = e.slots;
            self.set_block(e.block);
            if let Some(t) = self.touched.last_mut() {
                t.extend(e.touched);
            }
            return e.ret;
        }
        self.merges += 1;
        let n = ends.len();
        let union = |ends: &Vec<PathEnd>| {
            let mut ids: Vec<ObjId> = ends.iter().flat_map(|e| e.touched.iter().copied()).collect();
            ids.sort_unstable();
            ids.dedup();
            ids
        };
        // A global first touched in one arm is as it was in the others.
        let ids = union(&ends);
        for &id in &ids {
            if !self.gval.contains_key(&id) && id != self.tp_id {
                continue;
            }
            for e in ends.iter_mut() {
                if !e.state.objs.contains_key(&id) {
                    self.st = e.state.clone();
                    let _ = self.ensure(id);
                    e.state = self.st.clone();
                }
            }
        }
        let _ = base;

        // Values that differ between the arms become phis; a pointer among
        // them leaves the model.
        let mut seeds: HashSet<ObjId> = HashSet::new();
        let mut merged_env = Env::new();
        let mut phis: Vec<(LLVMTypeRef, Vec<V>, Option<LLVMValueRef>)> = Vec::new();
        for (k, v0) in &ends[0].env {
            let vals: Option<Vec<V>> = ends.iter().map(|e| e.env.get(k).copied()).collect();
            let Some(vals) = vals else { continue };
            if vals.iter().all(|v| v == v0) {
                merged_env.insert(*k, *v0);
            } else {
                if same_object(&vals).is_none() {
                    for v in &vals {
                        if let V::P(id, _) | V::Q(id, _) = v {
                            seeds.insert(*id);
                        }
                    }
                }
                phis.push((LLVMTypeOf(*k), vals, Some(*k)));
            }
        }
        let mut ret = ends[0].ret;
        if let Some(Some(v0)) = ret {
            let vals: Vec<V> = ends.iter().map(|e| e.ret.unwrap().unwrap()).collect();
            if !vals.iter().all(|v| *v == v0) {
                if same_object(&vals).is_none() {
                    for v in &vals {
                        if let V::P(id, _) | V::Q(id, _) = v {
                            seeds.insert(*id);
                        }
                    }
                }
                phis.push((LLVMGetReturnType(LLVMGlobalGetValueType(f)), vals, None));
            }
        }

        // Objects every arm has: the bytes they differ in.
        let common = |ends: &Vec<PathEnd>, id: ObjId| -> bool {
            let Some(first) = ends[0].state.objs.get(&id) else { return false };
            ends.iter().all(|e| match e.state.objs.get(&id) {
                Some(o) => !o.dead && o.bytes.len() == first.bytes.len(),
                None => false,
            })
        };
        for &id in &ids {
            if !common(&ends, id) {
                continue;
            }
            let p0 = ends[0].state.objs[&id].points;
            if ends.iter().any(|e| e.state.objs[&id].points != p0) {
                for e in ends.iter_mut() {
                    if let Some(o) = e.state.objs.get_mut(&id) {
                        Rc::make_mut(o).points = None;
                    }
                }
            }
        }
        let mut need: HashMap<ObjId, Vec<bool>> = HashMap::new();
        for &id in &ids {
            if !common(&ends, id) {
                continue;
            }
            let first = &ends[0].state.objs[&id];
            if ends.iter().all(|e| Rc::ptr_eq(&e.state.objs[&id], first)) {
                continue;
            }
            let mut diff = vec![false; first.bytes.len()];
            let mut any = false;
            for k in 0..diff.len() {
                if ends.iter().any(|e| e.state.objs[&id].bytes[k] != first.bytes[k]) {
                    diff[k] = true;
                    any = true;
                    for e in &ends {
                        match e.state.objs[&id].bytes[k] {
                            B::P(t, _, _) => {
                                seeds.insert(t);
                            }
                            B::R(v, _, _) => {
                                if let Some(&t) = self.q_of.get(&v) {
                                    seeds.insert(t);
                                }
                            }
                            _ => {}
                        }
                    }
                }
            }
            if any {
                need.insert(id, diff);
            }
            let escaped = ends.iter().filter(|e| e.state.objs[&id].escaped).count();
            if escaped > 0 && escaped < n {
                seeds.insert(id);
            }
        }

        // What leaves the model in one arm leaves it in all, with all it
        // points to.
        loop {
            let mut changed = false;
            for e in ends.iter_mut() {
                self.st = e.state.clone();
                self.set_block(e.block);
                self.touched.push(HashSet::new());
                for id in seeds.clone() {
                    let known = self.st.objs.get(&id).map(|o| !o.escaped && !o.dead && o.kind != Kind::Func).unwrap_or(false);
                    if known {
                        let _ = self.escape(id);
                    }
                }
                for &id in need.keys() {
                    if self.st.objs[&id].rt.is_null() && self.st.objs[&id].kind == Kind::Alloca {
                        self.materialize(id);
                    }
                }
                let t = self.touched.pop().unwrap();
                for id in t {
                    if self.st.objs.get(&id).map(|o| o.escaped).unwrap_or(false) && seeds.insert(id) {
                        changed = true;
                    }
                    e.touched.insert(id);
                }
                e.state = self.st.clone();
            }
            if !changed {
                break;
            }
        }

        // Each arm writes its own bytes and gives its own values.
        let ids = union(&ends);
        let m = self.new_block();
        let mut incoming: Vec<Vec<LLVMValueRef>> = vec![Vec::new(); phis.len()];
        let some_rt: HashSet<ObjId> = ids
            .iter()
            .copied()
            .filter(|&id| common(&ends, id) && ends.iter().any(|e| !e.state.objs[&id].rt.is_null()))
            .collect();
        let partial: Vec<ObjId> = ids.iter().copied().filter(|&id| !common(&ends, id)).collect();
        for (p, e) in ends.iter_mut().enumerate() {
            self.st = e.state.clone();
            self.set_block(e.block);
            self.touched.push(HashSet::new());
            for (&id, diff) in &need {
                let o = self.st.objs[&id].clone();
                if o.read_only || !o.visible() {
                    continue;
                }
                let mask: Vec<bool> = (0..o.bytes.len()).map(|k| o.dirty[k] && diff[k]).collect();
                if mask.iter().any(|&x| x) {
                    let exposes = o.escaped;
                    self.emit_bytes(id, &o.bytes, &mask, exposes);
                    let o = self.obj_mut(id);
                    for k in 0..mask.len() {
                        if mask[k] {
                            o.dirty[k] = false;
                        }
                    }
                    o.any_dirty = o.dirty.iter().any(|&d| d);
                }
            }
            for &id in &partial {
                if self.st.objs.get(&id).map(|o| o.visible() && !o.dead).unwrap_or(false) {
                    self.flush(id);
                }
            }
            for &id in &some_rt {
                if self.st.objs[&id].rt.is_null() && self.st.objs[&id].kind == Kind::Alloca {
                    self.materialize(id);
                }
            }
            for (q, (ty, vals, _)) in phis.iter().enumerate() {
                let v = self.mat(vals[p], *ty);
                incoming[q].push(v);
            }
            LLVMBuildBr(self.b, m);
            e.touched.extend(self.touched.pop().unwrap());
            e.state = self.st.clone();
        }

        // The state after the branch.
        self.set_block(m);
        let mut from: Vec<LLVMBasicBlockRef> = ends.iter().map(|e| e.block).collect();
        let ids = union(&ends);
        let mut st = ends[0].state.clone();
        if !ends.iter().all(|e| e.state.fdt == st.fdt) {
            // Where one arm left the table as it was before the branch,
            // that is the table predictions go on from: an arm that opened
            // or closed something finds its next prediction refused at
            // run time and goes on as written.
            st.fdt = if ends.iter().any(|e| e.state.fdt == base.fdt) { base.fdt.clone() } else { None };
        }
        let keep: Vec<u64> = st.fds.iter().filter(|(k, v)| ends.iter().all(|e| e.state.fds.get(*k) == Some(*v) && e.state.fd_fl.get(*k) == st.fd_fl.get(*k))).map(|(k, _)| *k).collect();
        st.fds = keep.into_iter().map(|k| (k, st.fds[&k])).collect();
        if !ends.iter().all(|e| e.state.pipes == st.pipes && e.state.pipe_pos == st.pipe_pos) {
            st.pipes.clear();
            st.pipe_pos.clear();
        }
        if !ends.iter().all(|e| e.state.fd_shared == st.fd_shared) {
            st.fds.clear();
            st.fd_shared.clear();
        }
        if !ends.iter().all(|e| e.state.children == st.children) {
            st.children.clear();
        }
        if !ends.iter().all(|e| e.state.quiet == st.quiet) {
            for e in ends.iter() {
                if let Some(at) = e.state.quiet {
                    self.vfork_mark(at, "mix.vfork.bad");
                }
            }
            st.quiet = None;
        }
        if !ends.iter().all(|e| e.state.forked_at == st.forked_at) {
            st.forked_at = None;
        }
        let mut sigs: Vec<u64> = ends.iter().flat_map(|e| e.state.sig_set.keys().copied()).collect();
        sigs.sort_unstable();
        sigs.dedup();
        for sig in sigs {
            let first = ends[0].state.sig_set.get(&sig).copied();
            if first.is_none() || !ends.iter().all(|e| e.state.sig_set.get(&sig).copied() == first) {
                st.sig_set.insert(sig, None);
            } else {
                st.sig_set.insert(sig, first.unwrap());
            }
        }
        for &id in &ids {
            if !ends.iter().all(|e| e.state.objs.contains_key(&id)) {
                st.objs.remove(&id);
                st.dirty.remove(&id);
                st.escaped.remove(&id);
                continue;
            }
            let vs: Vec<&Rc<Obj>> = ends.iter().map(|e| &e.state.objs[&id]).collect();
            if vs.iter().all(|v| Rc::ptr_eq(v, vs[0])) {
                continue;
            }
            let mut mo: Obj = (**vs[0]).clone();
            if vs.iter().any(|v| v.dead || v.bytes.len() != mo.bytes.len()) {
                mo.dead = true;
                mo.bytes = Vec::new();
                mo.dirty = Vec::new();
                mo.any_dirty = false;
            } else {
                for k in 0..mo.bytes.len() {
                    if vs.iter().any(|v| v.bytes[k] != mo.bytes[k]) {
                        mo.bytes[k] = B::U;
                        mo.dirty[k] = false;
                    } else {
                        mo.dirty[k] = vs.iter().any(|v| v.dirty[k]);
                    }
                }
                mo.any_dirty = mo.dirty.iter().any(|&d| d);
                mo.all_unknown = !mo.bytes.is_empty() && mo.bytes.iter().all(|b| *b == B::U);
                // A slot that holds an address in the same object on
                // every arm still holds one there.
                if mo.all_unknown && mo.bytes.len() == 8 {
                    let aim = |o: &Obj| -> Option<ObjId> {
                        match o.bytes[0] {
                            B::P(t, _, 0) if (1..8).all(|k| matches!(o.bytes[k], B::P(t2, _, k2) if t2 == t && k2 as usize == k)) => Some(t),
                            B::R(v, 0, 8) if (1..8).all(|k| o.bytes[k] == B::R(v, k as u8, 8)) => self.q_of.get(&v).copied(),
                            B::U if o.bytes.iter().all(|b| *b == B::U) => o.points,
                            _ => None,
                        }
                    };
                    let first = aim(vs[0]);
                    mo.points = if first.is_some() && vs.iter().all(|v| aim(v) == first) { first } else { None };
                }
            }
            mo.escaped = vs.iter().any(|v| v.escaped);
            mo.rt = vs.iter().map(|v| v.rt).find(|r| !r.is_null()).unwrap_or(std::ptr::null_mut());
            if mo.escaped {
                st.escaped.insert(id);
            } else {
                st.escaped.remove(&id);
            }
            if mo.any_dirty && mo.visible() {
                st.dirty.insert(id);
            } else {
                st.dirty.remove(&id);
            }
            st.objs.insert(id, Rc::new(mo));
        }
        st.all_escaped = ends.iter().any(|e| e.state.all_escaped);
        self.st = st;

        for (q, (ty, vals, key)) in phis.iter().enumerate() {
            let phi = LLVMBuildPhi(self.b, *ty, c"".as_ptr());
            LLVMAddIncoming(phi, incoming[q].as_mut_ptr(), from.as_mut_ptr(), n as u32);
            let v = match same_object(vals) {
                Some(id) if self.st.objs.contains_key(&id) => V::Q(id, phi),
                _ => V::R(phi),
            };
            match key {
                Some(k) => {
                    merged_env.insert(*k, v);
                }
                None => ret = Some(Some(v)),
            }
        }
        let mut all_slots: Vec<ObjId> = ends.iter().flat_map(|e| e.slots.iter().copied()).collect();
        all_slots.sort_unstable();
        all_slots.dedup();
        *env = merged_env;
        *slots = all_slots;
        if let Some(t) = self.touched.last_mut() {
            t.extend(ids);
        }
        ret
    }

    /// A local variable that no other code has the address of: a handler
    /// or another thread cannot change it, volatile or not.
    fn own_local(&self, id: ObjId) -> bool {
        match self.st.objs.get(&id) {
            Some(o) => o.kind == Kind::Alloca && !o.escaped,
            None => false,
        }
    }

    /// Take a value the running program produced to be the one expected,
    /// and where it is not, go on as the program was written.
    unsafe fn assume(&mut self, c: LLVMValueRef, expected: u64) -> V {
        self.settle();
        let want = LLVMConstInt(LLVMTypeOf(c), expected, 0);
        let differs = LLVMBuildICmp(self.b, llvm_sys::LLVMIntPredicate::LLVMIntNE, c, want, c"".as_ptr());
        self.unless(differs, Some(V::R(c)));
        V::C(want)
    }

    /// Where the condition holds, the program goes on as it was written,
    /// the instruction in progress having given `carried`.
    unsafe fn unless(&mut self, differs: LLVMValueRef, carried: Option<V>) {
        let other = self.new_block();
        let on = self.new_block();
        LLVMBuildCondBr(self.b, differs, other, on);
        self.set_block(other);
        self.deopt(carried);
        self.set_block(on);
        *self.endings.entry("an assumed result differs".to_string()).or_default() += 1;
    }

    /// Go on as the program was written, from the calls now in progress:
    /// the rest of each function being evaluated, innermost first, each
    /// handed what the one inside it gave back. `value` is what the
    /// innermost call in progress is to have returned. What the evaluator
    /// knows is as before afterwards: this is another path, and it ends.
    unsafe fn deopt(&mut self, value: Option<V>) {
        self.unwind(value, std::ptr::null_mut());
    }

    /// An arm of a run-time branch that only reports and stops (it runs
    /// into a call that does not return) is not worth evaluating: the
    /// program goes on there as it was written.
    unsafe fn cold(&mut self, succ: LLVMBasicBlockRef) -> bool {
        let mut bb = succ;
        for _ in 0..4 {
            let insts = self.insts_of(bb);
            for &x in insts.iter() {
                if LLVMGetInstructionOpcode(x) == LLVMOpcode::LLVMCall {
                    let callee = LLVMGetCalledValue(x);
                    if !LLVMIsAFunction(callee).is_null() && ir::has_fn_attr(callee, self.k_noreturn)
                        || !LLVMGetCallSiteEnumAttribute(x, llvm_sys::LLVMAttributeFunctionIndex, self.k_noreturn).is_null()
                    {
                        return true;
                    }
                }
            }
            let t = LLVMGetBasicBlockTerminator(bb);
            if t.is_null() {
                return false;
            }
            match LLVMGetInstructionOpcode(t) {
                LLVMOpcode::LLVMUnreachable => return true,
                LLVMOpcode::LLVMBr if LLVMGetNumSuccessors(t) == 1 => bb = LLVMGetSuccessor(t, 0),
                _ => return false,
            }
        }
        false
    }

    /// Leave the evaluated path at a block of the function in progress.
    unsafe fn bail_to(&mut self, f: LLVMValueRef, succ: LLVMBasicBlockRef, env: &Env) {
        self.settle();
        let state = self.st.clone();
        let insts = self.insts_of(succ);
        let carried = self.finish(f, &insts, 0, env);
        self.st = state;
        self.unwind(carried, f);
        *self.endings.entry("reports and stops, as written".to_string()).or_default() += 1;
    }

    /// Memory holds everything the evaluator knows.
    unsafe fn settle(&mut self) {
        let ids: Vec<ObjId> = self.st.objs.iter().filter(|(_, o)| o.rt.is_null() && !o.dead && o.kind != Kind::Func && o.kind != Kind::Global).map(|(id, _)| *id).collect();
        for id in ids {
            self.materialize(id);
        }
        self.flush_all();
    }

    unsafe fn unwind(&mut self, value: Option<V>, inner: LLVMValueRef) {
        let frames = self.dframes.clone();
        let state = self.st.clone();
        let asynch = self.asynch;
        let mut carried = value;
        let mut outer = inner;
        self.hold_call(false);
        if self.announce && self.in_deopt == 0 {
            // For tests: say on standard error that the program goes on
            // as it was written, and where it left.
            self.announced += 1;
            let stack: Vec<String> = self.va_stack.iter().rev().take(3).map(|f| ir::name(f.0)).collect();
            if std::env::var("MIX_GUARDS").is_ok() {
                eprintln!("mix: guard #{}: in {}; the last call on a path was on {}", self.announced, stack.join(" < "), String::from_utf8_lossy(&self.last_path));
            }
            say(self.b, self.i64t, &format!("mix: as written from here (#{} in {})\n", self.announced, stack.join(" < ")));
            if let Some(V::R(v)) = carried {
                let kind = LLVMGetTypeKind(LLVMTypeOf(v));
                if kind == LLVMTypeKind::LLVMIntegerTypeKind || kind == LLVMTypeKind::LLVMPointerTypeKind {
                    say(self.b, self.i64t, "mix: with the value ");
                    say_value(self.m, self.b, self.i64t, v);
                }
            }
        }
        self.in_deopt += 1;
        let mut joined = false;
        for (k, (f, insts, n, env, serial)) in frames.iter().enumerate().rev() {
            // The rest of an outer frame is the same from every check
            // that fails inside the call it is waiting for: written once.
            let void = LLVMGetTypeKind(LLVMTypeOf(insts[*n])) == LLVMTypeKind::LLVMVoidTypeKind;
            if self.share && k + 1 < frames.len() && !(void && carried.is_some()) {
                let ty = LLVMTypeOf(insts[*n]);
                let key = (*serial, carried.is_some());
                let given = match carried {
                    Some(v) => Some(self.mat(v, ty)),
                    None => None,
                };
                if let Some(&(block, _, slot)) = self.shared.get(&key) {
                    if let Some(g) = given {
                        LLVMBuildStore(self.b, g, slot);
                    }
                    LLVMBuildBr(self.b, block);
                    joined = true;
                    break;
                }
                let slot = match given {
                    Some(g) => {
                        let slot = LLVMBuildAlloca(self.ab, ty, c"mix.back".as_ptr());
                        LLVMBuildStore(self.b, g, slot);
                        slot
                    }
                    None => std::ptr::null_mut(),
                };
                let block = self.new_block();
                self.shared.insert(key, (block, self.blocks.len() - 1, slot));
                LLVMBuildBr(self.b, block);
                self.set_block(block);
                if given.is_some() {
                    carried = Some(V::R(LLVMBuildLoad2(self.b, ty, slot, c"".as_ptr())));
                }
            }
            let mut env: Env = (**env).clone();
            if let Some(v) = carried {
                env.insert(insts[*n], v);
            }
            self.finish_frame = Some(k);
            carried = self.finish(*f, insts, *n + 1, &env);
            outer = *f;
        }
        if joined {
        } else if outer.is_null() {
            LLVMBuildUnreachable(self.b);
        } else {
            let ty = LLVMGetReturnType(LLVMGlobalGetValueType(outer));
            match carried {
                Some(v) => {
                    let v = self.mat(v, ty);
                    LLVMBuildRet(self.b, v);
                }
                None if LLVMGetTypeKind(ty) == LLVMTypeKind::LLVMVoidTypeKind => {
                    LLVMBuildRetVoid(self.b);
                }
                None => {
                    LLVMBuildUnreachable(self.b);
                }
            }
        }
        self.st = state;
        self.asynch = asynch;
        self.in_deopt -= 1;
    }

    /// Finish a call from the middle: the rest of the function, from the
    /// instruction `insts[n]` on, becomes a function of its own, taking the
    /// values and stack slots the rest uses, and the trace calls it.
    unsafe fn finish(&mut self, f: LLVMValueRef, insts: &[LLVMValueRef], n: usize, env: &Env) -> Option<V> {
        self.note = "finish";
        let frame = self.finish_frame.take().unwrap_or(self.va_stack.len().saturating_sub(1));
        let key = insts[n];
        if self.may_async(f) {
            self.set_asynch();
        }
        if !self.conts.contains_key(&key) {
            let made = self.continuation(f, insts, n);
            self.conts.insert(key, made);
        }
        let (g, sources) = self.conts[&key].clone();
        let mut args = Vec::new();
        for &sv in &sources {
            let v = self.opnd(env, sv);
            if let V::P(id, _) | V::Q(id, _) = v {
                if self.ensure(id).is_ok() {
                    let _ = self.escape(id);
                }
            }
            let a = self.mat(v, LLVMTypeOf(sv));
            if std::env::var("MIX_REST_DEBUG").is_ok() && !LLVMIsAInstruction(a).is_null() {
                let here = LLVMGetBasicBlockParent(LLVMGetInsertBlock(self.b));
                let there = LLVMGetBasicBlockParent(LLVMGetInstructionParent(a));
                if here != there {
                    eprintln!(
                        "mix: rest: in {} (emitting {}), source {} of {} came out as {} of {}; in env: {}",
                        ir::name(f),
                        ir::name(here),
                        ir::text(sv).trim(),
                        ir::name(LLVMGetBasicBlockParent(LLVMGetInstructionParent(sv))),
                        ir::text(a).trim(),
                        ir::name(there),
                        env.contains_key(&sv)
                    );
                }
            }
            args.push(a);
        }
        if LLVMIsFunctionVarArg(LLVMGlobalGetValueType(f)) != 0 {
            // The rest may start its variable argument list: it is handed
            // the call's variable arguments as its own.
            let va = match self.va_stack.get(frame) {
                Some((vf, va, _)) if *vf == f => va.clone(),
                _ => Rc::new(Vec::new()),
            };
            for &(v, ty) in va.iter() {
                if let V::P(id, _) | V::Q(id, _) = v {
                    if self.ensure(id).is_ok() {
                        let _ = self.escape(id);
                    }
                }
                args.push(self.mat(v, ty));
            }
        }
        let r = self.reach_of(f);
        let _ = self.escape_reach(Some(r));
        self.flush_all();
        let c = LLVMBuildCall2(self.b, LLVMGlobalGetValueType(g), g, args.as_mut_ptr(), args.len() as u32, c"".as_ptr());
        let mods = self.mods_of(f);
        self.wipe_mods(&mods);
        self.havoc();
        if LLVMGetTypeKind(LLVMTypeOf(c)) == LLVMTypeKind::LLVMVoidTypeKind {
            None
        } else {
            Some(V::R(c))
        }
    }

    unsafe fn continuation(&mut self, f: LLVMValueRef, insts: &[LLVMValueRef], n: usize) -> (LLVMValueRef, Vec<LLVMValueRef>) {
        let head = &insts[n..];
        // The blocks the rest can get to.
        let mut reach: HashSet<LLVMBasicBlockRef> = HashSet::new();
        let term = *insts.last().unwrap();
        let mut work: Vec<LLVMBasicBlockRef> = (0..LLVMGetNumSuccessors(term)).map(|k| LLVMGetSuccessor(term, k)).collect();
        while let Some(b) = work.pop() {
            if reach.insert(b) {
                let t = LLVMGetBasicBlockTerminator(b);
                for k in 0..LLVMGetNumSuccessors(t) {
                    work.push(LLVMGetSuccessor(t, k));
                }
            }
        }
        let blocks: Vec<LLVMBasicBlockRef> = ir::blocks(f).into_iter().filter(|b| reach.contains(b)).collect();
        let in_head: HashSet<LLVMValueRef> = head.iter().copied().collect();
        let mut in_blocks: HashSet<LLVMValueRef> = HashSet::new();
        for &b in &blocks {
            in_blocks.extend(self.insts_of(b).iter().copied());
        }
        // What it uses from before.
        let mut sources: Vec<LLVMValueRef> = Vec::new();
        let mut seen: HashSet<LLVMValueRef> = HashSet::new();
        let outside = |op: LLVMValueRef| {
            LLVMValueIsBasicBlock(op) == 0
                && LLVMGetTypeKind(LLVMTypeOf(op)) != LLVMTypeKind::LLVMMetadataTypeKind
                && LLVMIsAInlineAsm(op).is_null()
                && LLVMIsAConstant(op).is_null()
        };
        for &x in head {
            for k in 0..LLVMGetNumOperands(x) as u32 {
                let op = LLVMGetOperand(x, k);
                if outside(op) && !in_head.contains(&op) && seen.insert(op) {
                    sources.push(op);
                }
            }
        }
        for &b in &blocks {
            for &x in self.insts_of(b).iter() {
                for k in 0..LLVMGetNumOperands(x) as u32 {
                    let op = LLVMGetOperand(x, k);
                    // (What the head defines reaches them as it is.)
                    if outside(op) && !in_blocks.contains(&op) && !in_head.contains(&op) && seen.insert(op) {
                        sources.push(op);
                    }
                }
            }
        }
        let mut ptys: Vec<LLVMTypeRef> = sources.iter().map(|&v| LLVMTypeOf(v)).collect();
        let variadic = LLVMIsFunctionVarArg(LLVMGlobalGetValueType(f));
        let fty = LLVMFunctionType(LLVMGetReturnType(LLVMGlobalGetValueType(f)), ptys.as_mut_ptr(), ptys.len() as u32, variadic);
        let g = LLVMAddFunction(self.m, c"mix.rest".as_ptr(), fty);
        LLVMSetLinkage(g, LLVMLinkage::LLVMInternalLinkage);
        let param: HashMap<LLVMValueRef, LLVMValueRef> = sources.iter().enumerate().map(|(k, &v)| (v, LLVMGetParam(g, k as u32))).collect();
        let b = LLVMCreateBuilderInContext(self.ctx);
        let first = LLVMAppendBasicBlockInContext(self.ctx, g, c"".as_ptr());
        let mut copy: HashMap<LLVMBasicBlockRef, LLVMBasicBlockRef> = HashMap::new();
        for &blk in &blocks {
            copy.insert(blk, LLVMAppendBasicBlockInContext(self.ctx, g, c"".as_ptr()));
        }
        let mut head_map: HashMap<LLVMValueRef, LLVMValueRef> = HashMap::new();
        let mut body_map: HashMap<LLVMValueRef, LLVMValueRef> = HashMap::new();
        LLVMPositionBuilderAtEnd(b, first);
        for &x in head {
            let c = LLVMInstructionClone(x);
            LLVMInsertIntoBuilder(b, c);
            head_map.insert(x, c);
        }
        for &blk in &blocks {
            LLVMPositionBuilderAtEnd(b, copy[&blk]);
            for &x in self.insts_of(blk).iter() {
                let c = LLVMInstructionClone(x);
                LLVMInsertIntoBuilder(b, c);
                body_map.insert(x, c);
            }
        }
        LLVMDisposeBuilder(b);
        for (map, other) in [(&head_map, false), (&body_map, true)] {
            for &c in map.values() {
                for k in 0..LLVMGetNumOperands(c) as u32 {
                    let op = LLVMGetOperand(c, k);
                    if LLVMValueIsBasicBlock(op) != 0 {
                        if let Some(&nb) = copy.get(&LLVMValueAsBasicBlock(op)) {
                            LLVMSetOperand(c, k, LLVMBasicBlockAsValue(nb));
                        }
                    } else if let Some(&v) = map.get(&op) {
                        LLVMSetOperand(c, k, v);
                    } else if let Some(&v) = param.get(&op) {
                        LLVMSetOperand(c, k, v);
                    } else if let (true, Some(&v)) = (other, head_map.get(&op)) {
                        // Defined in the head, which every block of the
                        // rest comes after.
                        LLVMSetOperand(c, k, v);
                    }
                }
            }
        }
        (g, sources)
    }
}

/// The one object all of the values point into, if there is one.
fn same_object(vals: &[V]) -> Option<ObjId> {
    let mut found = None;
    for v in vals {
        match v {
            V::P(id, _) | V::Q(id, _) if found.is_none() || found == Some(*id) => found = Some(*id),
            _ => return None,
        }
    }
    found
}

/// Immediate dominators of a graph from `root` (`usize::MAX` where a node
/// cannot be reached).
fn dominators(succs: &[Vec<usize>], preds: &[Vec<usize>], root: usize) -> Vec<usize> {
    let n = succs.len();
    let mut order = Vec::new();
    let mut seen = vec![false; n];
    let mut stack = vec![(root, 0usize)];
    seen[root] = true;
    while let Some((node, k)) = stack.pop() {
        if k < succs[node].len() {
            stack.push((node, k + 1));
            let s = succs[node][k];
            if !seen[s] {
                seen[s] = true;
                stack.push((s, 0));
            }
        } else {
            order.push(node);
        }
    }
    let mut number = vec![usize::MAX; n];
    for (k, &node) in order.iter().enumerate() {
        number[node] = k;
    }
    let mut idom = vec![usize::MAX; n];
    idom[root] = root;
    let mut changed = true;
    while changed {
        changed = false;
        for &node in order.iter().rev() {
            if node == root {
                continue;
            }
            let mut new = usize::MAX;
            for &p in &preds[node] {
                if idom[p] == usize::MAX {
                    continue;
                }
                if new == usize::MAX {
                    new = p;
                    continue;
                }
                let (mut a, mut b) = (p, new);
                while a != b {
                    while number[a] < number[b] {
                        a = idom[a];
                    }
                    while number[b] < number[a] {
                        b = idom[b];
                    }
                }
                new = a;
            }
            if new != idom[node] {
                idom[node] = new;
                changed = true;
            }
        }
    }
    idom
}
