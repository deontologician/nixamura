# mix: a specializer for LLVM bitcode

`mix` takes a program as LLVM bitcode, plus the inputs that are known at
build time, and writes the program that is left once everything depending
only on those inputs has been run. It is the first Futamura projection as a
tool: given an interpreter (bash) and a script, the output is that script
compiled, in the sense that parsing, expansion and command lookup have
already happened.

It is a separate project from the rest of this repository. A first
connection to the image build exists: see "In the image build" below.

## What it does

    mix IN.bc -o OUT.bc [facts] -- ARGV0 ARG1 ...

The module is a whole program, the C library included (the source-form
package set in this repository produces such modules). `mix` evaluates it
from its entry with the given arguments. Memory is modelled byte by byte.
An instruction whose inputs are known is computed; any other is emitted
into the output. At a branch on a value known only when the program runs,
both arms are evaluated and meet again afterwards.

Everything `mix` relies on is checked in the output. The entry compares the
real arguments and environment with the ones given; each system call whose
result was predicted compares the real result. Where a check fails, the
output writes what it knows back to memory and continues in the original
code from that point, so a wrong fact costs speed and not correctness. Two
exceptions are listed under "Assumptions".

## Facts

| Flag | Meaning |
| --- | --- |
| `--env K=V`, `--no-env` | The environment, exactly. |
| `--file PATH`, `--files LIST` | The absolute paths that exist. Others are taken not to. |
| `--sealed-file PATH` | A file whose content is what it is now on this machine. |
| `--cwd DIR` | The working directory. |
| `--sys NR[:ARG]=RESULT` | What a system call (with a given first argument) returns. |
| `--sys-out NR:A1:A2=RESULT:HEX` | What a call returns and writes through its third argument. |
| `--path-result PATH=RESULT` | What a call on a path returns. |
| `--signals-default` | Signals start with their default handling. |
| `--rlimit RES=SOFT[:HARD]` | A resource limit. |
| `--execs OUT` | Write the `execve` calls found, with what is known of each. |
| `--complete` | Fail unless evaluation reached the program's own end and left no call that could start a program as written. |

Descriptor numbers are predicted from a table of the numbers in use (the
kernel gives the lowest free one), and `fork` is followed down both sides.

## What has been checked

The comparison is always the same: build the output, link it, run it and
the original with the same arguments, and compare what they print.

- Fifteen small C programs against musl (`tests/`): option parsing, `setjmp`,
  signals, locale, reading a file, `fork` and `wait`. All behave the same,
  including when a fact is made false on purpose. `t5.c` and `t6.c` have
  never been run.
- bash 5.3 (about 1.1 million instructions with musl), specialized to each
  of these scripts. The output reaches every `execve` with path, arguments
  and environment as constants, and runs without taking a fallback:

      hello a; hello b c
      d=/var/lib/x; hello "$d" && hello done
      for x in a b; do hello $x; done
      if hello a; then hello yes; else hello no; fi
      hello a > /dev/null; hello b
      hello a 2>&1 < /dev/null
      hello a | hello b
      hello a || hello b
      f() { hello "$1" x; }; f a; f b
      case abc in a*) hello a;; *) hello b;; esac
      exec hello a

- bash given a script file in the shape NixOS gives unit scripts
  (`tests/unit-start.sh`): same result, no fallback.
- Two real NixOS unit scripts, `nginx-pre-start` and `dnsmasq-pre-start`:
  the `execve` list comes out complete at build time (one and four commands,
  found through `PATH`). Their outputs have not been run.

## What does not work

- Command substitution, `$(...)`. The output of a command is not known at
  build time, and bash's reading of it has not been made to specialize.
- A script that tests files which may or may not be there (`[ -s FILE ]`)
  has not been tried.
- Specializing the commands a script runs to their own arguments works for
  a simple one (`env FOO=1 hello a b`) and not for `mkdir -p`: every system
  call that can fail leads to an error message, and following all of those
  makes the output larger than the input.
- Only x86-64 Linux with musl. Threads are not modelled. C++ exceptions and
  indirect branches stop the evaluation.
- A run on bash takes five to seven minutes and up to 6 GB.

## Assumptions that are not checked

- The bytes of a `--sealed-file` are trusted. The output checks how many
  bytes a read returned, and the file's size and mode, and nothing else. A
  file of the same size with other content gives the behaviour of the
  content seen at build time. In an image whose store is read-only this is
  a property of the image; anywhere else it is a real hazard.
- A child that reads from a descriptor it shares with its parent moves the
  parent's position, and that is not followed.
- A child process is expected to exit normally. One killed by a signal is
  checked for and sends the parent to the original code.

## What this is for

A NixOS unit's commands are a tower of interpreters: systemd's unit
language, then bash for `script =` bodies, then each tool's argument
parser, then the kernel's system call layer. The rest of this repository
specializes the bottom of that tower to a closure. `mix` is the piece for
the layers above: from a unit script to the list of programs it runs with
their arguments, and from there to those programs specialized to their
arguments, so that what is left to link into the image is the sequence of
kernel operations the unit performs.

The first step exists (script to resolved `execve` calls). The second works
on one simple command.

## In the image build

For a source-form configuration, `config.system.build.nixamura.scripts`
(`nix/default.nix`, `source/scripts.sh`) takes every service command that
is a script, as the image's init would run it: same arguments, environment,
user, working directory, standard input and console. It specializes the
script's interpreter (the closure's own bash, from the bitcode its package
build left in it) to the script, and writes for each:

- `scripts.json`: the programs the script runs, with their arguments;
- `module.bc` and `program`: the interpreter specialized to the script.

A script that cannot be followed to its end fails the build (`--complete`).

With `nixamura.compileScripts = true` the image starts `program` in place
of the interpreter, under the interpreter's name and arguments. It is a
statically linked program with its own copy of the C library, so it is
carried as an ordinary executable (`nixamura.machineCodePrograms`) and is
not linked into the kernel as the closure's other programs are.

What has been checked: the stock dnsmasq module, whose pre-start script
comes out as `mkdir`, `touch`, `chown` and `dnsmasq --test` with their
arguments. Its image (`smoke-source-compiled.dnsmasq` in `default.nix`)
boots under QEMU, the compiled script runs to its end without once falling
back to the interpreter's code (built with `compileScriptsAnnounce`, which
would say so on the console), and dnsmasq answers a query.

Since then two things that stopped other modules' scripts work in the
specializer, checked by running bash and its specialized form on small
scripts and comparing what they print (same output, no fallback):

- the `echo` builtin (a write of known length is expected to complete),
  on five scripts;
- `[ ... ]` (bash leaves the test through `longjmp`, which is now
  followed back to its `setjmp`), on one script with `-s` and `-d`, and
  on `tests/t18.c`.

Booted with their scripts compiled (`smoke-source-compiled-separate`,
each probed from outside, the console read for fallback lines):

- unbound: `unbound-anchor ... || echo ...`; answers a query; no
  fallback.
- mosquitto: its password-file script; answers a CONNECT; no fallback.

- openssh: the key-generation script, with `$(...)` (below). sshd
  answers. The console shows one fallback line, at the wait for the
  first `$(dirname ...)`: from there the script runs as bash wrote it,
  and both host keys are made. So for this script only the part up to
  the first substitution runs on the compiled path.

chrony and lighttpd have no script.

With `nixamura.compileCommands` the programs a compiled script starts are
specialized too. `mix --exec-dir DIR` makes the script start each
program whose file, arguments and environment are known from
`DIR/<hash of the three>` and lists that name as `"as"` in `--execs`;
`source/scripts.sh` then builds each of those: the program's bitcode and
that of the shared libraries it names (each with all but its exports
private) and the C library, as one module, specialized to the arguments
and environment (`MIX_WORTH=600`, fifteen minutes at most), and linked
like a compiled script. Objects those files hold without bitcode
(assembly, as in GMP) are linked as they are. Where any step fails the
name is a link to the program itself. Checked for dnsmasq
(`smoke-source-compiled-commands`): `mkdir`, `touch` and `chown` are
specialized, `dnsmasq --test` is not (the specializer does not finish
on it), the image boots and answers, and neither the script nor a
command reports leaving its compiled path. Run by hand on the build
machine with the script's arguments and environment, the specialized
`mkdir` and `touch` did what the originals do.

With `nixamura.callCommands` (`mix --exec-call`) the specialized
script calls `mix.exec.<name>(argv, envp)` before each such `execve`.
`source/scripts.sh` defines it: `mix-part` renames the specialized
command's entry, makes the rest of it private (names it shares with
objects without bitcode get a prefix on both sides, since two commands
can hold the same library), the part is linked into the script, and
`source/exec-call.c` enters it. Checked by hand on the build machine
(`strace -f -e trace=execve`): no `execve` of `mkdir`, and the directory
is made. In the booted dnsmasq image the system-call record shows four
`fork` calls and one `execve` (the unspecialized `dnsmasq --test`).

For coreutils the specializer needed one more rule: a function that
calls itself again on the same known objects, past a branch the build
could not decide, is left as a call (`MIX_SAME_AGAIN`, 2 by default; 0
turns it off). Its error-message quoting calls itself once per quoting
style and was otherwise unfolded without end.

With `nixamura.linkCompiledScripts` the compiled script is not a static
program beside the image but one of the programs linked into the kernel
(`source/scripts.sh`: the module's names are all made private but a
`main` that hands the specialized start the stack the kernel made; the
package set's compiler driver links it and leaves its bitcode in it).
Checked for dnsmasq, unbound, mosquitto and openssh
(`smoke-source-linked-scripts`): each boots and answers its probe. The
first three show no fallback; openssh shows the same single one as
above, at the wait for its first `$(dirname ...)`, and the fallback
itself (bash as written, inside the kernel image) makes both host keys.

`$(...)` with `--run-commands`: the command inside is run while
specializing, and what it wrote is what the script is expected to read
from it; the count and the bytes are checked when the script runs, and
anything else goes on as bash was written. The image build passes the
flag, since it runs in a sandbox. Outside one it runs the script's
commands on the machine that specializes, so it is off unless asked for.

Checked on four small scripts (same output as bash). In each the
specialized program follows the substitution and finds the next command
with the substituted text as a constant argument, and then leaves the
compiled path once, at the wait for the substituted command: bash's
SIGCHLD handler has usually collected that child already, which the
specializer does not model, so the wait answers "no such child" where a
child was expected. The result is right and the rest of the script runs
as bash wrote it.

`--hold-sigchld` removes that hand-over (src/hold.c): SIGCHLD stays
blocked from a fork to the wait for that one child, every
rt_sigprocmask of the module goes through a helper that keeps it blocked
and shows the program the mask it asked for, and the hold ends at the
wait, at an exec, at a wait for a signal, and wherever the program goes
on as written. With it three of the four scripts run with no hand-over;
the fourth leaves at an unrelated check on a file. The hold is one of
the orders the program could have run in, with one visible difference: a
handler for SIGCHLD runs later than it usually would, never earlier.
With more than one child outstanding there is no hold.

`--vfork` (with `--hold-sigchld`; src/vfork.rs, src/hold.c) makes a fork
with vfork where evaluation saw both of these: the child came to start
a program, holding no pipe of this program, and the parent did nothing
the child could notice before it waited for that child. The child is
then a process of its own (its own id, descriptors, signal actions,
directory) that runs in its parent's memory while the parent stays in
the call, so no address space is copied. What makes that the same
program:

- Every store on the child's side is preceded by a call that notes the
  bytes it is about to replace, and the parent puts them back when it
  goes on. `malloc` and `calloc` there give the child pages of its own,
  which the parent unmaps, and `free` is not called.
- The child's side may make only system calls that touch what is its
  own and can be made a second time (signal actions and mask,
  descriptor numbers and flags, its ids, `execve`, ending). Before
  anything else on that side (another system call, a call that was left
  in place, a return) the child ends; the parent puts its memory back,
  collects it, and makes the child again with `fork`, as written. That
  fork is not tried with vfork again.
- A handler of the parent's run in the child would write unnoted. The
  child has every signal blocked until it starts its program, at which
  point caught signals go back to their defaults (as starting a program
  does) and the mask the program asked for is set.

A fork inside a function that was left as written is made as before: a
child made by vfork may not return from the function that made it. What
differs from the program as written: a signal sent to the child between
its creation and its program's start acts on the program, as one sent a
moment later would; a child that ended early to be made again was a
process for that moment (a process id used, and counted in its parent's
child times). `tests/t19.c` has three such forks: two start `echo` from
a child made by vfork, and the one whose child writes first is made
again by fork; output and exit code are those of the original.

sshd's key-generation script (two `if` blocks, four `$(dirname ...)`)
specializes with the flag: sixteen commands with constant arguments,
`ssh-keygen -t rsa -b 4096 -f /etc/ssh/ssh_host_rsa_key -N ""` among
them. Run on the build machine in a private mount namespace with an
empty `/etc`, the specialized program made both host keys, as bash did
there. How much of that run stayed on the compiled path was not looked
at. The Nix step builds it too, and the image boots (above).

Its size needed two changes. Every check carries the calls that go on
as written, one per function in progress; the specializer used to write
that whole chain at each check, and now writes the rest of each outer
function once and sends every check inside the same call there. For
this script that took the output from 95 MB of bitcode to 30 MB, and
`llc`'s peak from 12 GB to 2.3 GB. Then 468 000 stack slots were still
left in the entry function after optimization; `mix-slots` moves them
to static storage (3 MB, more than is wise on a stack). The Nix step
(`nix-build -A smoke-source.openssh.passthru.scripts`) passes with both.

Without the flag: bash reads the command's output in a loop,
and a loop the specializer cannot unroll is copied into the output as it
was written, calls included. One of those calls (`zread`) can reach, by
way of bash's signal checks and traps, nearly all of bash, so afterwards
almost nothing of bash's state is known and the commands that follow are
not found. Two ways out, neither started: evaluate the body of such a
loop to a fixed point in place of copying it, or specialize the command
inside `$(...)` as well and give the reader its output as known bytes,
checked when it runs.
