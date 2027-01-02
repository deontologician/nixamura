# nixamura

A compiler from a NixOS configuration to one bootable file. You name the
services an appliance runs. The build produces a `bzImage` in which the
Linux kernel, a generated init in place of systemd, and every program of
those services are one LTO link. The image boots as a virtual machine and is
meant to be shipped the way a container image is.

The idea comes from the document "Futamura projections for the Linux kernel:
project spec": treat the kernel as an interpreter, the fixed closure of
programs as its input, and specialize the one to the other.

## Start here

```sh
nix-build build.nix --arg configuration ./examples/lighttpd.nix -A image
$(nix-build build.nix --arg configuration ./examples/lighttpd.nix -A run)/bin/nixamura-run
curl http://127.0.0.1:8080/              # hello from one file
```

`examples/lighttpd.nix` is a complete module of about forty lines: the stock
lighttpd module, a page, the network address, and the list of accepted
departures. Leave `nixamura.assume` empty and the build stops with the ids
to choose from and what each means.

Expect the first build to take hours. Every package of the closure is
compiled from source by clang so that it carries its LLVM bitcode, and there
is no binary cache for that package set yet. A kernel link needs 8 to 12 GB
of memory for a large closure. Short builds are not a goal here.

Inside an existing NixOS setup, import `nix/module.nix`:

```nix
{
  imports = [ /path/to/nixamura/nix/module.nix ];
  services.postgresql.enable = true;
  nixamura.services = [ "postgresql" ];
  nixamura.assume = [ /* ids from the first build's error message */ ];
}
# then build: config.system.build.nixamura.image   (also .run, .facts, .residual, .projected)
```

`default.nix` works with plain `nix-build`; `flake.nix` is a thin wrapper
that exports the same module as `nixosModules.default`. This repository uses
SHA-256 object ids, which Nix 2.34 cannot read through its git fetcher, so
flake commands need the `path:` form (`nix flake check path:.`).

## The idea

Most of what an operating system does between "start this service" and the
service's own code is looking a name up in a table:

| At run time | The name | The table |
| --- | --- | --- |
| systemd starts a unit | unit name, setting | unit files |
| a shell runs a command | command word | `$PATH` |
| `execve` | path | the file system |
| the dynamic loader binds a symbol | symbol | each file's exports, in search order |
| `dlopen` | file name | library directories |
| `dladdr` | address | the loaded files' address ranges |
| a program enters the kernel | system call number | the kernel's call table |

Each table exists because the system does not know in advance who will ask.
A closure that is fixed when the image is built says who will ask, and then
every table is a constant. The compiler does one thing at each layer:

1. **Find the keys.** Work out which names can be looked up at all. Where a
   key is a constant in the code, the lookup is replaced by its result.
2. **Keep what is not constant.** Where the key is computed at run time, the
   table stays, cut down to what the closure contains. That is allowed: a
   system call whose number comes from the program's input stays a
   dispatch.
3. **Refuse what cannot be known.** Where the table itself cannot be
   determined, the build fails and says why, or the configuration states
   the departure by id in `nixamura.assume`. Nothing falls back and nothing
   is dropped silently.

After that there is no optimizer of this project's own. With the lookups
replaced by direct references, one LTO link of the kernel and the programs
inlines kernel handlers into their callers and drops what nothing reaches.

In the code this is four ideas, each in one place:

- **A unit** is a piece of code with the names it defines and the names it
  needs (`source/unit.sh`). A program, a shared library, the members of the
  C library a closure uses, the `dlopen` stand-in, and a file compiled to
  machine code are all units.
- **Binding** does the loader's work once (`tools/src/source_bind.rs`). For
  each program, every needed name is bound to the first unit that defines it
  in the loader's search order. A unit appears in the image once for each
  different way its names are bound, under a prefix of its own, so two
  programs with different allocators each get their own copy of the C
  library and programs that agree share one. A name that binds differently
  from program to program is, for the files they share, a key that is not
  constant, and step 2 applies to it too: with `nixamura.lateBinding` what
  the name comes to is a table over the programs, the file's calls go
  through a pointer, and each process fills its pointers in from its
  column when it starts. The files are not copied for it.
- **Reach** answers "which values can arrive at this argument of this
  function", across modules and through any function that passes a
  parameter along (`tools/src/ir.rs`). System call numbers are what reaches
  the kernel entry's first argument; the files a program can load are what
  reaches `dlopen`'s; the functions to inline so that a number becomes a
  constant at its call are the ones found on the way.
- **A split** of the bound copies into what goes into the kernel's link as
  bitcode and what is compiled apart (`source/project.sh`). It changes how
  much the link can inline and how much memory it needs, and nothing about
  what the image does.

A new layer is then a new use of one of these. The exec paths of a compiled
unit script, for instance, are what reaches `execve`'s first argument once
the shell has been specialized to the script (`mix/`).

## The pipeline

```
NixOS configuration
   │  nix/facts.nix             pure evaluation: units, users, network, platform
   ▼
facts.json
   │  source/default.nix        the closure's packages, built by nixpkgs' own
   ▼                            definitions with bitcode kept in every file
programs and libraries
   │  source/unit.sh            each file: its module and its names
   │  nixamura source-bind      each program: every name bound, copies decided
   │  nixamura ir-program       each copy: names written in, made fit for the kernel
   │  source/project.sh         linked or compiled apart; system calls read off
   ▼
module.bc, native.o, syscalls, sites
   │  nixamura gen              closure.c (the unit graph as C), kernel.config,
   ▼                            the root file system's list, manifest.json
residual source
   │  nix/default.nix           Linux 6.18 + six patches, clang, full LTO
   ▼
bzImage
```

**Facts.** Starting from `nixamura.services` the extractor follows `Wants=`,
`Requires=`, `wantedBy`, sockets and targets to every unit the roots pull
in, and writes down what is static about each: command lines, ids, restart
policy, directories, limits, credentials, start order and conditions.

**Packages.** The closure is built by one of two package sets
(`nixamura.sourceLibc`):

- `"musl"`, nixpkgs' musl-and-clang cross set. The C library is bitcode
  like everything else, so its system calls are specialized and inlined
  into.
- `"gnu"`, nixpkgs' ordinary package set with its compiler and linker
  replaced. It builds more of nixpkgs as shipped. glibc itself is built by
  GCC and linked in as machine code, so its system calls stay `syscall`
  instructions.

Nothing in either set is per package. The set-wide corrections, each found
by a failed build, are listed with their reasons in `source/default.nix`.
`nix/nixpkgs-fixes.nix` is a separate, opt-in overlay of package fixes for
nixpkgs bugs that only show under clang or musl.

**Projection.** What a dynamic loader would do at every program start is
done once, as described above. Thread-local storage, constructors, C++
exceptions and `dlopen` of anything the closure contains are handled; a
program whose `dlopen` argument cannot be read may load any shared object in
the closure, and all of them are bound for it. A library is found as the
loader finds it: on the file's RUNPATH with `$ORIGIN` expanded, by the path
it was named with, or, named off every RUNPATH, as the already loaded
library of that name. `dladdr` of a name the asking file defines is the
file's own path, decided when the image is built (Qt finds its prefix that
way); of another address it answers only for what `dlsym` could have given
out, since the image keeps no map of where each file's code went.

**Residual init.** The generator plays systemd once, at build time, and
emits straight-line C in which the unit graph is already resolved. PID 1
never leaves the kernel. What remains at run time is what depends on run-time
state: starting services, readiness, `Condition*=` paths, restart policy,
clean stop.

**Kernel.** A Kconfig fragment on top of `allnoconfig`, each option with the
fact that requires it. Only the system calls the closure can make are kept,
and LTO drops what they do not reach. A call whose arguments are constants
at its site gets an entry of its own (`nxm_s<number>_c…`), which the link
specializes.

**Manifest.** `manifest.json` lists every assumption the image relies on:
derived from the configuration or the code, or acknowledged in
`nixamura.assume`.

## Options

| `nixamura.` | Default | |
| --- | --- | --- |
| `services` | | The root services; everything else follows from them. |
| `assume` | `[ ]` | Departures from stock NixOS accepted by id. |
| `etc` | `[ ]` | Names under `environment.etc` to carry. |
| `sourceLibc` | `"musl"` | The package set, by C library. |
| `allocator` | mimalloc on musl | A library whose `malloc` replaces the C library's. |
| `platform` | `"qemu-x86_64"` | Or `"firecracker-x86_64"`: virtio over MMIO, no PCI. |
| `cpus` | `1` | With 1 the kernel has no multiprocessor support. |
| `separatePlugins` | `false` | Compile apart what programs only reach through `dlopen`. |
| `linkedPrograms` | `null` | Link only these programs into the kernel; compile the rest apart. |
| `lateBinding` | `false` | Bind the names that differ between programs when a process starts, not by a copy of each file per way. |
| `machineCodePrograms` | `false` | Carry programs without bitcode (Go, Rust) as executables. |
| `stockPackages` | `[ ]` | Packages taken as nixpkgs builds them, for what this compiler does not build; carried as machine code. |
| `enforce` | `[ ]` | Checks compiled into programs in place of the hardware boundary. |
| `compileScripts` | `false` | Specialize the shell to each unit script. |
| `linkCompiledScripts`, `compileCommands`, `callCommands`, `shareForks` | | Further steps of the same: the compiled script linked in, its commands specialized to their arguments, entered without `execve`, in a child that shares memory. |

Persistent ext4 disks come from NixOS's own `fileSystems`, the firewall from
`networking.firewall`, and a read-only disk of start-time values (the shape
of a Kubernetes Secret mount) is described in `docs/record.md`.

## What it gives up

Read this before running one anywhere that matters.

- **Ring 0.** Programs run in the kernel's privilege level and address
  space. Users, capabilities and file permissions hold only against a
  service that behaves; a memory-safety bug in a service is a kernel bug.
  CPU vulnerability mitigations are off. The isolation boundary is the
  virtual machine. `nixamura.enforce` compiles some checks back in.
- **No systemd sandboxing.** `ProtectSystem`, `PrivateTmp`, seccomp filters
  and the like are recorded and not enforced.
- **No shell, no logs off the box.** Service output goes to the serial
  console. The update path is building a new image.
- **One kernel, six patches.** Linux 6.18.37 with patches this repository
  carries.
- **Shared-memory children.** With compiled unit scripts, a script's
  commands run in children that share its memory until they exec.

## Where "any module" stops

- **Unit settings.** A fixed list of systemd settings is compiled. Others
  fail the build or are accepted as a named departure.
- **Packages.** To be linked into the kernel a package has to build with
  clang in one of the two sets. On glibc that is most of what was tried,
  and what stopped has so far come in three kinds.

  Two kinds are answered by a rule of the set, with no package named:
  - A package whose own `-Werror` met a warning GCC does not have. In
    the glibc set a plain `-Werror` no longer covers this compiler's own
    warnings (`source/cc-werror.sh`). transmission is built that way,
    with the rest of its closure, and its web interface answers 13
    seconds after QEMU starts (`smoke-source-gnu.transmission`).
  - Qt 5, and murmur with it. qmake, finding the compiler under the name
    `g++`, reads its library paths off the `LIBRARY_PATH=` line GCC prints
    on `-v`; the set's `gcc` and `g++` names print one. murmur's closure
    (Qt, zeroc-ice, Mesa's OpenGL libraries: 183 programs) is compiled
    from source as nixpkgs has it and linked into the kernel, and murmur
    answers a TLS handshake 24 seconds after QEMU starts
    (`smoke-source-gnu-stock.murmur`, in an 8 GB machine). Its closure is
    bound late: bound early its 707 files came to 2,820 copies, and the
    kernel's link of those was killed for memory on a 15 GB build machine
    (late, 950). One program of the closure is not from source: the
    unit's start script runs `envsubst`, which is written in Go.

  The third kind is code this compiler refuses whatever the flags, and
  the answer is a correction to the package, in the overlay a
  configuration may add (`nix/nixpkgs-fixes.nix`):
  - kea stops in boost 1.87's `is_signed`, which casts -1 to an
    enumeration in a constant expression. A patch to boost asks the
    enumeration's underlying type.
  - rspamd stops in the fmt 11.0.0 it carries. nixpkgs' fmt 11.2 takes
    the headers' place.
  - vectorscan, which rspamd uses, compiles each file once per processor
    and renames the symbols with objcopy, which leaves the bitcode
    beside the machine code with the old names. It is built for one
    processor, the baseline.

  With those, kea and rspamd are compiled from source and linked into
  the kernel (`smoke-source-gnu-fixed`): kea's control agent answers 14
  seconds after QEMU starts, and rspamd's web interface after 363. That
  second figure is far from the others and has not been looked into;
  QEMU here emulates the processor in software.
  Without the overlay a package can be named in
  `nixamura.stockPackages`: it is then nixpkgs' own build, and it and its
  libraries are files of the image that run as the machine code they
  are, with nothing of the kernel inlined into them. kea and rspamd run
  that way (kea's control agent and rspamd's web interface answer).

  PostgreSQL with JIT is the one thing tried with no route from source:
  its JIT wants LLVM itself built in the set. It builds as a stock
  package, and that 200 MB image has not yet been seen to start (the
  test gave it 2 GB; it now gets 4).

  Go and Rust programs carry no bitcode and are carried as machine code
  or refused.
- **Size.** A closure whose programs bind the C library in many different
  ways multiplies into copies, and can outgrow the build machine or the
  kernel's size limit. `linkedPrograms` (mariadb) and `lateBinding` (FRR)
  are the two answers. Samba's 1,014 files came to 6,120 copies and
  filled the build machine's disk; with late binding as it is now they
  come to 1,088. That image links (an hour for the kernel's link),
  boots in a 4 GB machine, and smbd answers an SMB negotiation
  (`smoke-source-gnu-linked.samba`). Nothing past the negotiation has
  been tried: no login, no share.
- **Platform.** x86-64, QEMU's `pc` machine or its `microvm` machine, which
  stands in for Firecracker. Firecracker itself has not started one of these
  images: every test here runs under software emulation, without KVM.

## Status

The tree was cut down to one form on 2026-12-29: the earlier ELF form
(programs carried as rewritten executables) and a glibc cross set were
removed, and the projection's tools were restructured around the four ideas
above. Everything below was then built and booted on that tree, one build
at a time, finishing on 2026-12-30:

- **Checks**, all 21 plus the tools' unit tests: `source-shell`, `sealed`,
  `firewall`, `source-cxx`, `source-python`, `source-tls`, `source`,
  `appliance-source`, `restart`, `forking`, `stop`, `secret`, `volume`,
  `firecracker`, `procs`, `socket-source`, `socket-accept-source`,
  `smp-source`, `smp-stress-source`, `source-enforce`, and on glibc
  `source-shell-gnu`.
- **Stock modules on musl**, 23: dnsmasq, chrony, haproxy, lighttpd and
  memcached; openssh, unbound, mosquitto, tor and knot in two parts
  (`separatePlugins`); redis, PostgreSQL, vsftpd and mariadb with the fixes
  overlay; and the Go services coredns, caddy, etcd, minio, nats,
  prometheus, gitea, grafana and ntfy-sh.
- **Stock modules on glibc**, 12, as nixpkgs ships them: vsftpd, dnsmasq,
  lighttpd, openssh, unbound, mosquitto, tor, haproxy, chrony, knot,
  redis and mariadb. mariadb's closure has 315 programs, more than the
  15 GB build machine can put through one link, so only the server is
  linked into the kernel (`nixamura.linkedPrograms`) and the other 1,587
  copies are compiled apart from it.

What went wrong on the way, and what is still open:

- `socket-accept-source` failed on the first pass, on a fault in a pass
  from the day before the cut: a letter in an inline-assembly operand
  (`${1:k}`) was taken for a name. That is fixed with a test, and since the
  fix changes the tools every image is built with, everything above was
  run after it.
- Two builds failed for want of disk and passed when rebuilt with room:
  gitea's kernel link, and grafana's package, whose own compile needs
  about 13 GB of scratch space.
- mariadb passes only with the fixes overlay, as before: its own source
  does not compile on musl without it.
- The restructuring itself was also checked against the tree before it,
  step by step: the projections of the shell, C++, Python and TLS tests
  are byte-identical in every intermediate file, the derivations of both
  package sets are unchanged, the generator's outputs are byte-identical
  on 19 real closures, and the machine-code analysis reports the same
  sites and numbers on two closures.
- `nix/facts.nix` was rewritten after the tree was frozen for these runs
  (one table for what becomes of a unit setting). The derivations of all
  57 checks and modules compared are identical before and after, so the
  results hold for it.
- **The glibc results above predate a change to that set** made on
  2026-12-30. FRR's closure was refused because `pcre2-config`, a script
  from a library the set's standard environment hands down, named the
  stock bash: those few packages were built while the stock shell was
  still in use. The set now builds them a second time with its own shell
  before using them, which changes every glibc package, so the twelve
  modules and the shell check are being run again. Passed so far on the
  rebuilt set and the current tools (2026-12-31): the shell check, FRR,
  dnsmasq, vsftpd, lighttpd, openssh and unbound. dnsmasq's projection
  stopped once before its first message, with nothing on stderr, and
  passed when run again, as has happened a few times before; the script
  now names the step it stops at.
- **FRR then failed three more ways, each fixed, and now boots.**
  - Each of its programs and libraries carries the same assembly, which
    defines a label (`_frr_xref_note`) only the assembly uses. Such a
    label was not made unique to its file, and two files linked into one
    module collided. It now is.
  - That assembly also asks for the start of the file's `xref_array`
    section. The name was kept for it, but trimming made it internal
    again and the kernel's link folded it away, leaving the assembly with
    a name nothing defined. Names only assembly mentions are now listed as
    used (`llvm.compiler.used`).
  - With both fixed FRR projects and links, and the linker then refuses
    the result: `kernel image bigger than KERNEL_IMAGE_SIZE` (512 MB).
    The closure's 514 files become 5,482 copies, because a file is copied
    once for every way its names are bound and here libc is bound 27
    ways. `NXM_BIND_WHY=1` makes the binder list the causes; they are 262
    names, chiefly `getenv`/`setenv` (bash exports its own, so every
    library has a copy for bash and one for the rest), `dlsym` (programs
    that can `dlopen` get the image's loader), `inet_ntop` (libfrr has its
    own), and data hooks libc reads from the program
    (`argp_program_version_hook`, `obstack_alloc_failed_handler`: one
    libc per program that sets one). The set's middle step adds to it:
    FRR's closure has two builds each of bash, readline and ncurses.
  - That is what `nixamura.lateBinding` is for. For each file and each
    name it uses, what the name comes to is a table over the programs
    the file is in. Where a table has two different entries (another
    file, or another copy of the same file) the name is bound when a
    process starts. A function is `jmpq *slot(%rip)` in one file made
    for the image, and files whose tables agree share the slot; an
    object is storage in that file, which every file finds first. Both
    are in the data each process has its own copy of. Every definition
    stays under a name of its own, and each program's start code fills
    the slots and copies in what the objects start as, from its column
    of the tables. The binder repeats this until it finds nothing new,
    because a file with several copies gives the files that call it
    several too until those calls go through slots as well.
  - What that does to the three closures tried:

    | Closure | Files | Copies without | Copies with | Late functions (slots) | Late objects |
    | --- | --- | --- | --- | --- | --- |
    | Shell check (bash, coreutils) | 36 | 67 | 36 | 45 (45) | 24 |
    | FRR, 137 programs | 515 | 5,482 | 548 | 1,822 (3,146) | 53 |
    | Samba, 381 programs | 1,014 | 7,429 | 1,088 | 10,753 (16,903) | 108 |

    (Files are counted with the option on, the file made for the image
    included; the copies without it are of two fewer in the shell
    check's closure and one fewer in the others.) The shell check
    passes with it (`checks.source-shell-late`). FRR boots with it:
    watchfrr starts zebra, mgmtd, bgpd and staticd, and zebra answers on
    its terminal port (`smoke-source-gnu-linked.frr`, zebra linked into
    the kernel, the other 532 copies compiled apart). Samba boots
    with it too: smbd answers an SMB negotiation with dialect 2.1
    (`smoke-source-gnu-linked.samba`, 969 of 1,088 copies compiled
    apart).
  - What it costs: a call of such a name is a jump through memory that
    the kernel's link cannot inline, and where two definitions of an
    object differ in size the storage is the larger. Two files that
    share no slot for a function have two addresses for it, also in a
    program where it is the same function for both, so code that
    compares such addresses across files is not served. A name is left
    as it was, with a copy per way, where some program leaves it
    unbound, where a definition is chosen when the program starts
    (glibc's `memcpy`), where an object has two names, or where two
    files of one program find an object in different files.
- **These changes are to the tools every image is built with**, so the
  musl results above are on the tools as they were before. What the
  changes do to an image that does not set `lateBinding` was checked
  two ways. A scan of every file the musl set has built (5,580) found
  none that either label fix touches. And the shell check's closure,
  projected with the tools before and after late binding, comes out the
  same in every file but for one source-line number in the start code's
  metadata; without the option the binder writes the same bytes as
  before for FRR's closure. `checks.source-shell-late` and FRR are built
  and booted on the current tools; the other musl images have not been
  rebuilt.
- Not rerun on this tree: the compiled-script variants (`compileScripts`
  and the options that build on it), and the 27 further modules that were
  only compiled and projected on glibc.

Before the cut, on the tree of 2026-12-28 and earlier: 21 stock service
modules booted and answered in source form on musl (openssh, dnsmasq,
unbound, lighttpd, haproxy, mosquitto, tor, chrony, knot, memcached and
several Go services among them), redis, vsftpd and PostgreSQL with the fixes
overlay, 12 of 13 modules tried on glibc, and 27 further modules compiled
and projected on glibc without being booted. `docs/record.md` has the
details and the measurements.

Not done: Firecracker on real hardware and measurements under KVM, anything
that connects an image to Kubernetes, and a binary cache.

## Layout

```
nix/module.nix        the NixOS module: options and system.build.nixamura
nix/facts.nix         configuration extractor
nix/default.nix       facts -> projection -> residual -> image
nix/nixpkgs-fixes.nix optional overlay of package fixes (not the compiler's)
source/default.nix    the two package sets: stock nixpkgs, bitcode kept
source/ld.sh, cc.sh   their linker and compiler wrappers
source/unit.sh        one file -> a unit: its module and its names
source/project.sh     a closure's units -> the kernel link's inputs
source/runtime.sh     the helper routines code generation calls by name
tools/                the build-time tool, in Rust
  src/ir.rs           LLVM IR as text: names, definitions, calls, reach
  src/source_bind.rs  the loader's work, once
  src/ir_program.rs   the passes that fit a module to the kernel's link
  src/source_syscalls.rs, source_dlopen.rs   two uses of reach
  src/analyze.rs, callsites.rs   the same question asked of machine code
  src/gen/            generator: closure.c, kernel.config, manifest
mix/                  the specializer behind compileScripts
enforce/              the pass behind nixamura.enforce
kernel/nixamura/      in-kernel code compiled into every image
kernel/patches/       six kernel patches
userland/start.c      where a linked-in program starts
userland/dl.c         dlopen, dlsym and dladdr answered from a table made at build time
appliance/, examples/ the example configurations
tests/                QEMU boot tests and their configurations
docs/record.md        the detailed record, including what was removed
```

## Tests

```sh
nix-build -A checks                       # tool unit tests and the QEMU boot tests
nix-build -A smoke-source.dnsmasq         # one stock module: build, boot, probe
nix-build -A smoke-source-gnu.openssh     # the same in the glibc set
```

The module corpus is `tests/smoke.nix`: stock service modules with a minimal
`enable = true` configuration, each booted and asked for a protocol-level
answer.
