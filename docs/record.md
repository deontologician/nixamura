# nixamura: the record

This is the project's README as it stood before the core was cut down to
source form (commit f792247), kept as the detailed record: how each stage
came to be, what broke, what was measured. It describes things that are no
longer in the tree: the ELF form, specialization levels 1 and 2 on rewritten
executables, snapshot boots, and a glibc cross set. For what the tree does
now, read the README.

---


A compiler from a NixOS configuration to one bootable file. You name the
services an appliance runs; the build produces a `bzImage` holding a Linux
kernel cut down to what those services can call, a generated init in place of
systemd, and the services themselves. The image boots as a virtual machine
and is meant to be shipped the way a container image is.

The idea comes from the document "Futamura projections for the Linux kernel:
project spec": treat the kernel as an interpreter, the fixed closure of
programs as its input, and specialize the one to the other.

## Start here

```sh
nix-build -A image                      # nginx in front of a Python server: result/bzImage
$(nix-build -A run)/bin/nixamura-run    # boot it in QEMU; then: curl http://127.0.0.1:8080/
```

That build takes about five minutes on four cores once the kernel tree is
built, and needs Nix with the default binary cache.

For your own configuration, start from `examples/lighttpd.nix`, a complete
module of about forty lines (the stock lighttpd module, a page, the network
address, and the list of accepted departures):

```sh
nix-build build.nix --arg configuration ./examples/lighttpd.nix -A image
$(nix-build build.nix --arg configuration ./examples/lighttpd.nix -A run)/bin/nixamura-run
curl http://127.0.0.1:8080/              # hello from one file
```

That one is a 20 MB `bzImage` and answers about twenty seconds after QEMU
starts under software emulation. Leave `nixamura.assume` empty and the
build stops with the list of ids to choose from and what each means. Inside
an existing NixOS setup, import `nix/module.nix` and build
`config.system.build.nixamura.image` ([Using it](#using-it)).

### What you get

- **One file to boot.** The example appliance is a 58 MB `bzImage` against
  591 store paths (1.2 GiB) for the same configuration as stock NixOS.
- **A smaller kernel.** 7.2 MB of kernel text against 17.1 MB plus modules,
  and 220 system calls in the table against 383
  ([Results](#results)).
- **Reproducible.** The same configuration built twice on one machine gives
  the same bytes.
- **Strict.** A setting the compiler does not implement is a build error
  that names it. Nothing falls back and nothing is dropped silently.

### Two forms

- **ELF form** (the default) carries the services as ordinary executables,
  with their system calls rewritten to specialized kernel entries. It takes
  packages from nixpkgs as built, and builds in minutes.
- **Source form** (`nixamura.sourceForm = true`) links the programs' LLVM
  bitcode into the kernel, so one LTO link sees the kernel and every program
  together. It needs each package compiled by clang, a build takes hours and
  up to about 12 GB of memory, and it runs the programs in ring 0
  ([Programs in source form](#programs-in-source-form)).

### What it covers

Stock NixOS service modules that have booted and answered a probe: 21 in ELF
form and 21 in source form (openssh, dnsmasq, unbound, lighttpd, haproxy,
mosquitto, tor, chrony, knot, memcached and several Go services among them).
In source form, redis, vsftpd, mariadb and PostgreSQL build only with an
opt-in overlay of package fixes ([Stock modules](#stock-modules)).

"Any module" has a boundary, and it is this:

- **Unit settings.** A fixed list of systemd settings is compiled. Others
  fail the build, or are accepted as a named departure in `nixamura.assume`.
  Sandboxing settings, cgroup limits and journald are departures, not
  features.
- **Packages, in source form.** A package must build in one of nixpkgs' LLVM
  package sets: musl (the default), glibc cross-compiled, or glibc natively
  (in progress). Go programs go through Go's own linker. A package that
  builds only with GCC is outside.
- **Platform.** x86-64, QEMU's `pc` machine or its `microvm` machine, which
  stands in for Firecracker. Firecracker itself has not started one of these
  images: every test here runs under software emulation, without KVM.

### What it gives up

Read this before running one anywhere that matters.

- **Ring 0.** With `nixamura.ring0`, which source form requires, services
  run in the kernel's privilege level. Users, capabilities and file
  permissions then hold only against a service that behaves; a memory-safety
  bug in a service is a kernel bug. CPU vulnerability mitigations are off in
  such an image. The isolation boundary is the virtual machine.
- **No systemd sandboxing.** `ProtectSystem`, `PrivateTmp`, seccomp filters
  and the like are recorded and not enforced.
- **No shell, no logs off the box.** Service output goes to the serial
  console. There is no debug shell and no update path other than building a
  new image.
- **One kernel, seven patches.** Linux 6.18.37 with patches this repository
  carries. Nobody rebases them but this project.
- **Shared-memory children.** With compiled unit scripts, a script's commands
  run in children that share its memory until they exec
  ([A child in its parent's memory](#a-child-in-its-parents-memory)).

### Not done

- Firecracker on real hardware, and measurements under KVM.
- Anything that connects an image to Kubernetes.
- A binary cache, so a first source-form build takes hours.
- A full verification of the tree as it stands: the last complete pass of
  every check and module predates the glibc sets and the shared-memory
  children, and only part has been rerun since.

The rest of this file is the detailed record: how each stage works, what was
measured, and what each check covers.

Three rules shape it:

- **The input language is NixOS modules.** You name root services; the rest is
  read from the evaluated configuration.
- **All or nothing.** Every setting of every unit in the appliance is either
  compiled into the image, covered by an assumption you acknowledged by id, or
  a build error. There is no fallback path and nothing is dropped silently.
- **Source distributions only.** The module sets `nixpkgs.config.allowNonSource
  = false`, so a package that ships prebuilt binaries fails evaluation. The
  only exception is the bootstrap compilers that nixpkgs itself needs to build
  Rust and Go from source.

## The example appliance

`appliance/configuration.nix` is an ordinary NixOS module: the stock nginx
module on port 80 as a reverse proxy in front of a Python hello-world server
on `127.0.0.1:8000`. The nixamura-specific lines name the root services and
the assumptions the author accepts:

```nix
nixamura.services = [ "hello" "nginx" ];
nixamura.assume = [ "services" "logging" "service/nginx/sandboxing" /* ... */ ];
```

## What the pipeline does

```
NixOS configuration
   │  nix/facts.nix            configuration extractor (pure Nix evaluation)
   ▼
facts.json                     services, users, directories, network, platform
   │  nixamura analyze         every ELF in the closure: which system calls,
   ▼                           from where, with which constant arguments
syscalls.json
   │  nixamura specialize      levels 1 and 2: kernel entries per kind of call,
   ▼                           rewritten copies of the closure's programs
special.c, rewritten ELFs
   │  nixamura gen             closure.c, kernel.config, initramfs.list, manifest.json
   ▼
residual source
   │  nix/default.nix          Linux 6.18 + seven patches, clang, full LTO
   ▼
bzImage                        one file: kernel + residual init + the closure
```

The build-time tools are one Rust program, `nixamura` (`tools/`). The code
that runs in the image is C: the generated `closure.c` and `special.c`, and
the hand-written support code in `kernel/nixamura/`.

**Facts.** The extractor reads the evaluated NixOS module tree. Starting from
`nixamura.services` it follows `Wants=`, `Requires=`, `wantedBy`, `requiredBy`
and targets to find every unit the roots pull in, then writes down what is
static about each: command lines, user and group ids, restart policy,
directories, limits, capabilities, credentials, start order and start
conditions, plus the machine's address and gateway. Accounts that NixOS would
give an id at activation time get one here, by a fixed rule.

**Residual init.** The generator plays the part of systemd once, at build
time, and emits `closure.c`: straight-line C in which the unit graph is already
resolved. Command lines are parsed, their `%` specifiers and `$VARIABLES`
substituted, and environment files read, all at build time. What remains at
run time is what depends on run-time state: starting processes, waiting for
readiness, checking `Condition*=` paths, and applying each unit's restart
policy when its process exits.

It is compiled as a built-in kernel object. PID 1 never leaves the kernel: it
starts each service with `kernel_execve()` and supervises from a wait loop.
A `Type=notify` unit gets its own datagram socket, which PID 1 reads directly.
There is no init binary, no unit parser and no shell in the boot path.

**Kernel configuration.** The generator emits a Kconfig fragment applied on top
of `allnoconfig`. Each option carries the fact that requires it, and the build
fails if Kconfig drops any of them. Hardware is specialized: one virtio-net
device, a serial console, no block layer, modules, ACPI or SMP.

**One image.** The closure's files are packed into a cpio archive, compressed,
and linked into the kernel as its root filesystem, and the kernel is built
with clang and full LTO. The output is a single `bzImage` that QEMU boots
directly. The kernel is compiled once (`kernelTree`); each closure recompiles
only the objects its configuration changes and relinks.

**Manifest.** `manifest.json` lists every assumption the image relies on. Those
derived from the configuration or the binaries are `static`. The rest are
`acknowledged`: true only because the author said so in `nixamura.assume`.
They are the debts against the spec's soundness rule (derived, or guarded with
a fallback), and the list is complete because the build refuses anything not
on it.

## Specialization levels

`nixamura.level` chooses how far the kernel is specialized to the closure's
programs. The default is 1; the example appliance uses 2.

### Level 0: remove what cannot be called

`nixamura analyze` disassembles every ELF file in the closure and works out
which system calls the services can reach. It starts from the units' command
lines, follows library dependencies, plugins and programs named in reached
files, and inside each object follows calls from function to function. At
each `syscall` instruction it needs the number; where the number comes from a
caller (a libc wrapper, or `syscall()`), it follows the callers.

Calls nothing can reach are removed from the kernel's table, the options
that exist only for them are turned off, and the link drops the code only
they used. A process that makes a removed call anyway gets `SIGSYS`, and the
console says which call it was.

This is all or nothing. If one reachable call site has a number the analysis
cannot bound, every system call is kept, and the manifest says so.

Two places need more than following calls, and each is handled by a model
that the manifest lists as an assumption (`kernel/syscall-surface/models`):

- **libcap** calls `syscall()` through a table of function pointers. The
  analysis finds the library's private functions that do nothing but jump
  to `syscall`, and treats every indirect call in the library as a call to
  each of them. With that, a redis closure is bounded at 256 of 383 calls.
- **Go** programs make every call through a few assembly stubs that take
  the number on the stack. The analysis keeps a Go function's stack
  arguments across calls, restarts at the stack-growth check, reads
  function names from `.gopclntab` when the symbol table is stripped, and
  models `runtime.runPerThreadSyscall`, which replays a call recorded
  elsewhere. That bounds caddy, coredns, etcd, nats and ntfy. grafana and
  minio keep their numbers in variables the analysis does not follow, so
  those two still keep every call.

### Level 1: one kernel entry per kind of call

The same analysis records which arguments are constants at each call site.
A "kind of call" is a system call together with its constant arguments, for
example `futex(_, FUTEX_WAKE|FUTEX_PRIVATE, 1)` or
`openat(AT_FDCWD, _, O_RDONLY|O_CLOEXEC)`. `nixamura specialize` gives each
kind a number above the ordinary table and generates a kernel entry for it,
in which the handler is inlined with the constants in place so the compiler
can fold what depends on them.

The programs are rewritten to use those numbers. Three cases:

- **In place.** The function that executes `syscall` also loads the number,
  and its arguments are constant there. The immediate that loads the number
  is overwritten.
- **Unwrapped.** The constants are at a call some way above the `syscall`
  instruction: `fopen` calls `_IO_file_open` calls `__open_nocancel`, and
  only the outermost caller knows the flags. The analysis records the whole
  chain of calls between the constants and the instruction. The planner
  copies each function on the chain, so that the copy of the innermost one
  loads the specialized number, each copy calls the next copy, and the call
  that has the constants is redirected to the first. A function is copied
  only where a longer chain tells the planner something a shorter one did
  not, and identical copies are shared. Chains go up to 12 calls deep and
  cross object boundaries.

A copy that itself makes calls needs unwind information, or an exception or
a backtrace passing through it would stop there. The rewriter copies the
function's `.eh_frame` record for the copy, checks that any landing pads
lie inside it, and rebuilds `.eh_frame_hdr`; where it cannot, the copy is
not made. `tests/deep.cc` throws a C++ exception from beneath a chain of
copies and catches it above them.

Each entry compares the registers with its constants first and runs the
ordinary handler on a mismatch, so a wrong plan costs a comparison, not
correctness. Calls whose number or arguments depend on run-time input keep
the ordinary entry.

Limits. Copying is refused when a program uses `pthread_cancel`, when an
object binds lazily, when a name has two providers, when a function has a
computed jump or a short jump that leaves it, and in Go objects for any
function that makes calls (Go's own unwind tables are not rewritten). A
call through `syscall()` whose number the caller supplies keeps the
ordinary entry. Where a copy on a chain is refused, the calls through it
stay on the ordinary wrappers.

**Fixed paths.** PID 1 marks every file in the store immutable before it
starts anything. An open of a constant store path with read-only flags is
then resolved at build time. In the kernel, such an open compares the path
text, the caller's root and mount namespace, and skips the path walk; a path
that does not exist fails at once. Files up to 256 KiB are carried in the
kernel and read from there.

**Folded reads.** Where a function opens a constant store path, reads it
once and closes it, and the function's instructions show the descriptor
goes nowhere else, the three calls are replaced in the program: the read
becomes a copy from the file's bytes, carried in the program, and no system
call is made. This is refused for a closure in which any program can call
`mount`, `chroot` or `pivot_root`, since the path could then name different
files in different processes. Python can call `chroot`, so the appliance
gets none; `tests/fixed.nix` is a closure where it applies.

### Level 2: specialize to what the descriptor is

What a descriptor names (a TCP socket, a pipe, an epoll instance) is not in
any binary. The build boots the level-1 image in QEMU with recording on,
runs `nixamura.snapshot.exercise` against it, and reads off the console
which call sites ran and on what kind of object. Calls seen on a kind the
kernel has a recipe for then try the recipe first: the ordinary handler's
work with the lookups through file, socket and protocol operation tables
replaced by direct calls.

Each recipe looks up the descriptor it is actually given and compares its
operations with the ones it was written for. On a mismatch it has done
nothing and the ordinary handler runs. The snapshot therefore decides only
where a recipe is tried, never whether the image is correct.

There are six recipes, all for a TCP socket over IPv4: `sendto`,
`recvfrom`, `read`, `write`, `readv` and `writev`. `special.json` lists what
else the snapshot saw (in the appliance: `accept4`, `close` and others on
TCP sockets, `epoll_wait`, `fstat` and `read` on tmpfs files), which is the
list of recipes worth writing next.

Booting any image with `nixamura.inject=1` makes every specialization guard
report a miss, so the whole image runs on its fallback paths.
`nixamura.report=<seconds>` prints hit and miss counts.

**Measuring.** `nixamura.measure=1` accounts the calling task's CPU time
inside each specialized entry. `config.system.build.nixamura.image.measurements`
boots the image twice under QEMU with `-icount shift=0`, where the clock
advances one nanosecond per instruction, runs the snapshot's exercise each
time, and forces every guard to miss in the second boot. The result is a
table of instructions per call for each entry, with and without its
specialization. The figure covers the handler, not the entry and exit
assembly, which is the same for both.

## What a module may use

Compiled into the image:

| Area | Supported |
| --- | --- |
| Service types | `simple`, `exec`, `idle`, `notify`, `notify-reload`, `oneshot`, `forking` |
| Commands | `ExecStartPre`, `ExecStart`, `ExecStartPost`, and what NixOS generates from `script`, `preStart`, `postStart`; `-`, `+` and `@` prefixes; `%` specifiers; `$VAR` and `${VAR}` set by the unit |
| Dependencies | `Wants`, `Requires`, `After`, `Before`, `wantedBy`, `requiredBy`, through targets; a failed `Requires` dependency that is also ordered `After` stops its dependents |
| Restart | `no`, `always`, `on-failure`, `on-success`, `on-abnormal`, `on-abort`; `RestartSec`, `SuccessExitStatus`, `RestartPreventExitStatus` |
| Identity | `User`, `Group`, `SupplementaryGroups`, `users.users.*.extraGroups`, `DynamicUser`, capabilities, `NoNewPrivileges`, `UMask` |
| Environment | `Environment`, `EnvironmentFile` (store paths), the unit `path`, `WorkingDirectory` |
| Resources | every `Limit*`, `Nice`, `OOMScoreAdjust` |
| Files | `Runtime`/`State`/`Cache`/`Logs`/`ConfigurationDirectory`, `SetCredential`, `LoadCredential` from the store, `/bin/sh`, `/usr/bin/env`, and the `environment.etc` entries named in `nixamura.etc` |
| Root | `RootDirectory`, `RootDirectoryStartOnly`, `BindPaths`, `BindReadOnlyPaths`, `MountAPIVFS`: a mount namespace per process of the unit, the binds made in it, then a change of root. `/nix/store` must be bound at the same path |
| Firewall | `networking.firewall`: trusted interfaces, established and related connections, allowed TCP and UDP ports and ranges (global and per interface), `allowPing`, IPv6 control messages; everything else dropped. Compiled into one function with the ports as constants, run where NixOS's input chain runs. `rejectPackets`, `pingLimit`, `extraCommands`, nftables and NAT are refused; the reverse-path filter and logging of refused connections are an acknowledged assumption |
| Conditions | `ConditionPathExists`, `ConditionPathIsDirectory`, `ConditionFileNotEmpty` |

Accepted only when acknowledged in `nixamura.assume`, because the image does
not enforce them: sandboxing (`Protect*`, `Private*`, `SystemCallFilter` and
so on), cgroup resource controls, stop and timeout settings, reload hooks,
start rate limits, and the system-wide items the error message lists
(journald, locales, DNS, the rest of `/etc`). `Type=dbus` is in this group
too: the image runs no message bus, so such a unit is started like a
`simple` one and has to work without the bus.

Refused with an error naming the setting: anything else. Known cases are
socket, timer and path activation, `BindsTo=`, `OnFailure=`,
bind mounts without `RootDirectory=`, and credentials or environment files
read from outside the store.

A `forking` unit has no `PIDFile` support and needs none: the thread that
ran the launcher stays behind as the parent of whatever the launcher left
running, and the unit counts as running while any of those processes is
alive, which is what systemd does when it cannot tell which one is the main
process. When the last one exits, the restart policy applies to its exit
status.

When a configuration is refused, the error lists every problem at once, and
prints unacknowledged assumptions as lines you can paste into
`nixamura.assume`.

## Using it

The input language is NixOS modules. The interface is one module,
`nix/module.nix`: import it into a NixOS configuration, set
`nixamura.services`, and the specialized image appears next to the usual
build products:

```nix
{
  imports = [ /path/to/nixamura/nix/module.nix ];
  services.postgresql.enable = true;
  nixamura.services = [ "postgresql" ];
  nixamura.assume = [ /* ids from the first build's error message */ ];
}
# then build: config.system.build.nixamura.image
# also there: .facts, .residual, .run
```

How the module reaches you is up to you. `default.nix` works with plain
`nix-build`; `flake.nix` is a thin wrapper that exports the same module as
`nixosModules.default`, for flakes or flake-parts.

For the example appliance in this repository:

```sh
nix-build -A image          # the specialized image: result/bzImage
$(nix-build -A run)/bin/nixamura-run   # boot it; then: curl http://127.0.0.1:8080/
nix-build -A residual       # just the generated source, to read
nix-build -A baseline-vm    # the same appliance as stock NixOS, for comparison
nix-build -A checks         # tool unit tests plus 26 QEMU boot tests
```

The flake equivalents are `nix build path:.#image`, `nix flake check path:.`
and so on. The `path:` prefix is needed because this repository uses SHA-256
object ids, which Nix 2.34 cannot read through its git fetcher.

Building the image takes about five minutes from scratch on four cores.

## The image as the thing you deploy

The aim this is being pushed toward: the unit you ship is a VM image built
from a configuration, where today it would be a container image, and the
assumed place to run it is Firecracker under Kubernetes. The VM is the
isolation boundary. What is here so far, and what is not:

**A Firecracker platform.** `nixamura.platform = "firecracker-x86_64"`
builds the kernel for Firecracker's device set: virtio over MMIO, found
through ACPI or named on the command line, the 8250 console, the KVM clock,
and the i8042 keyboard controller Firecracker uses to ask a guest to stop.
PCI and the PCI virtio transport stay only on `qemu-x86_64`. The level-2
snapshot boot uses the emulated machine that has the platform's devices.

**Disks.** A `fileSystems` entry on a `/dev/vd*` device, other than `/`,
becomes a volume: the kernel gets a block layer, the virtio block driver and
ext4, and the generated init mounts the disk before any service starts and
gives its root directory the owner and mode the configuration gives the
mount point. Anything else there fails the build (another filesystem type, a
device that is not `/dev/vd[a-z]`, a mount option the init does not carry).
The root filesystem stays in memory and is the image's own; state is only
what a volume holds.

```nix
fileSystems."/var/lib/postgresql" = { device = "/dev/vda"; fsType = "ext4"; };
```

**A launcher.** `config.system.build.nixamura.runFirecracker` is a script
that writes Firecracker's VM configuration (the image's `vmlinux` as the
kernel, no root drive, one drive per volume, one network interface, the
configured CPU count) and starts `firecracker --no-api` with it. The host's
tap device and the file behind each volume come from the environment
(`NIXAMURA_TAP`, `NIXAMURA_DISK_vda`, ...).

**Stopping.** Firecracker asks a guest to stop with Ctrl-Alt-Del on the
keyboard controller. An image built for the Firecracker platform takes that
as a request to its init: each unit, in the reverse of start order, gets its
`KillSignal` (to its main process and everything descended from it) and its
`TimeoutStopSec` to exit, then SIGKILL; what is left is killed, the volumes
are written out, made read-only and unmounted, the console is drained, and
the machine resets through the keyboard controller, which is how Firecracker
learns the guest is done. The launcher keeps Firecracker's API socket and
turns SIGTERM or SIGINT into that request. `KillMode`, `ExecStop` and the
other stop settings are not followed and stay an acknowledged assumption.
Only the Firecracker platform has a way to be asked; a `qemu-x86_64` image
still stops by power cut.

**Values known only at start.** Two things reach an image when it starts.
The guest's address: an `ip=` kernel parameter from the host replaces the
one the image was built with (the launcher takes `NIXAMURA_ADDRESS`,
`NIXAMURA_GATEWAY`, `NIXAMURA_NETMASK`). And files: a read-only
`fileSystems` entry is a volume like any other, and the launcher makes its
disk from a host directory at each start (`NIXAMURA_DIR_vda=/path`), which
is the shape of a Kubernetes Secret or ConfigMap mount. Files keep the
modes they have on the host; a read-only volume's owner is not changed.

```nix
fileSystems."/secrets" = { device = "/dev/vdb"; fsType = "ext4"; options = [ "ro" ]; };
```

The launcher always passes kernel parameters of its own, because given none
Firecracker adds defaults that turn the serial port off.

What has been run: this container has no KVM, so Firecracker itself has
never started one of these images. `checks.firecracker` boots the example
appliance built for the Firecracker platform on QEMU's `microvm` machine,
which has the same kind of devices, once finding them through ACPI and once
from the command line, and requires the baseline's responses.
`checks.volume` formats a disk outside the image, boots a service that
counts its boots in a file on it, cuts the power, boots again and requires
the count to be 2 and the directory to be the service's, on `pc` and on
`microvm`. `checks.stop` boots a service with a volume on `microvm` with a keyboard
controller added, sends Ctrl-Alt-Del through QEMU's monitor, and requires
the service's own stop message, a file it wrote without syncing to be on the
disk at the next boot, the disk to be marked clean with no journal to
replay, and QEMU to exit by itself; once with ACPI and once without. That
check also found that under ACPI the serial port's interrupt was never set
up, so nothing a service wrote to the console came out on that platform; the
kernel now reads it from the ACPI tables. `checks.secret` starts one image
twice, each time with a different value in a disk made from a directory the
way the launcher makes it, and requires the service (not root) to answer
with that value and to find the disk read-only. `checks.firecracker` has a
third boot with an address given on the command line. The launcher's script
has been generated and read, not run, and Firecracker's own Ctrl-Alt-Del
has not been tried.

Not there yet:

- Nothing connects this to Kubernetes. That needs a containerd runtime that
  takes one of these images as a pod and starts it with the pod's network
  and volumes; Kata's Firecracker support runs containers inside a generic
  guest, which is a different shape.
- A volume mounted above a service's state directory starts empty, so a
  directory the service expects inside it is missing on first boot.
- No measurement against a container or a Kata guest: boot time, memory per
  instance and density all need a KVM host.

## The same configuration gives the same image

An image is a function of the configuration and the pinned nixpkgs, so two
builds should give the same bytes. Tried with `nix-build --check`, which
builds a derivation a second time and compares the result with the first:

| Derivation | Second build |
| --- | --- |
| the compiled kernel tree behind the example appliance (956 objects) | identical |
| the example appliance's image (`image`: LTO link, root filesystem, `bzImage` and `vmlinux`) | identical |
| a source-form image (`bench-source-image`: a program and its C library in the kernel's link) | identical |

That is one machine building twice in the same store. A second machine has
not been tried, and neither have the packages the images are made from
(nixpkgs' own builds, and the source-form set's).

## More than one CPU

`nixamura.cpus` (default 1) is how many CPUs the image is built for. With
1 the kernel has no multiprocessor support at all, as in every image
measured in this document. A larger number turns it on for at most that
many.

These images have no ACPI, so the kernel learns of the processors from the
firmware's legacy table, which lists one per socket: QEMU has to be started
with `-smp N,sockets=N`. With its default layout (one socket, N cores) the
kernel brings up one CPU.

`checks.smp` boots the example appliance on two CPUs as ordinary binaries,
and `checks.smp-source` with every program linked into the kernel and
running in ring 0. Each requires the kernel to report both CPUs up and 40
responses identical to the baseline. Both pass. Under emulation QEMU runs
the two CPUs on two host threads, so this does exercise real concurrency,
but one appliance answering sequential requests is a light load.

`checks.smp-stress` and `checks.smp-stress-source` run one program
(`tests/stress.c`) on four CPUs, as a ring-3 program and linked into the
kernel in ring 0. Eight threads share counters, a lock and the allocator;
mappings are made, protected and removed while the other threads run in
the same address space; pipes carry data between threads; 64 children are
forked while threads spin; 400 signals go from one thread to another. Each
phase has one right answer, and the check also fails on a kernel fault or
if the program stayed on one CPU. Both pass, and each image passed ten further
runs out of ten. A run is a couple of seconds of work, so this finds gross
faults and frequent races and would miss a rare one.

## Ring 0

`nixamura.ring0 = true` runs the services in ring 0, on the kernel's own
segments (`kernel/patches/0004`). It is separate from `nixamura.level` and
combines with any level. The build fails unless `nixamura.assume` lists
`ring0`, because this gives up the hardware boundary between each service
and the kernel: a service can read and write kernel memory, so users,
capabilities and file permissions hold only against a service that makes
system calls and does nothing else to the kernel. CPU vulnerability
mitigations are off in such an image; they guard a boundary that is gone.

What changes in the kernel:

- The privilege bits of a saved code segment no longer say whose code was
  interrupted, so a per-CPU flag does: it is set on every way into the
  kernel and cleared on every way out. An interrupt or exception that
  arrives while it is clear has its saved frame marked as a user frame, and
  the kernel's own tests then work as written. The flag is used, where an
  address test would be simpler, so that program code may live inside the
  kernel image (see "Programs in source form").
- Nothing swaps GS on the way in or out, and a system call returns with a
  jump.
- A ring-0 program gets no stack switch when an interrupt arrives, and its
  stack may hold live data below the stack pointer, so every interrupt and
  exception uses a dedicated stack and the entry code moves the frame off it
  at once. This is what lets the closure's binaries run unchanged.
- The checks that keep the kernel from executing or touching user pages
  (SMEP, SMAP) are off.

The binaries still execute the `syscall` instruction. `tests/bench.nix`
times loops of three cheap calls with the timestamp counter under
`-icount shift=0`, where a tick is one executed instruction
(`nix-build -A bench-image -A bench-ring0-image`, then boot each):

| Call | Ring 3 | Ring 3, `mitigations=off` | Ring 0 |
| --- | --- | --- | --- |
| `getppid` | 186 | 186 | 167 |
| `read`, 1 byte from `/dev/zero` | 362 | 359 | 340 |
| `write`, 1 byte to `/dev/null` | 324 | 321 | 300 |

Instructions per call, round trip from the program. Two cautions. The
emulated CPU is not affected by the bugs the mitigations address, and an
instruction count gives `swapgs`, `sysret` and a page-table switch the
weight of one instruction each, so the table understates what real hardware
would show. And most of a call's cost is untouched: a `getppid` whose work
is about ten instructions still takes 167, spent saving and restoring
registers, in the generic entry and exit work, and in dispatch. Removing
that needs the program and the kernel compiled as one program; the next
section is the first slice of it.

Not handled: a service that loads the GS segment register or calls through
the legacy vsyscall page (the assumption says so).

## Programs in source form

With `nixamura.sourceForm = true` every program of the closure is compiled
into the kernel's own link. Nothing about a package is written for this:
packages are built by their stock nixpkgs definitions, and the projection
works on what those builds leave behind.

**The package set** (`source/default.nix`). The configuration's `pkgs`
becomes nixpkgs' own musl-and-LLVM cross set with two changes made in one
place, the standard environment. The compiler wrapper adds `-flto
-ffat-lto-objects`, so every object holds machine code and LLVM bitcode
side by side; the linker is a wrapper (`source/ld.sh`). Package checks are
switched off set-wide, `-Wno-error=sign-compare` is added after each
package's own flags (musl's `CMSG_NXTHDR` trips it under clang, which
stops nginx), and the linker accepts a version script that names an undefined
symbol as GNU ld does (linux-pam needs it; nixpkgs gives the flag to
packages one at a time). The C library and the C++ runtime (libc++, libunwind) are built
before that standard environment exists, so the same two changes are
applied to the compilers nixpkgs builds them with; their definitions are
otherwise untouched. The wrapper links as asked, so a build can run what
it builds, and then links the same inputs a second time, stopping at the
merged LLVM module. It stores the module in a section of the output
(`.nxm_bitcode`), and next to it the objects that had no bitcode, which is
hand-written assembly for the most part (`.nxm_native`). It does this for
executables and for shared libraries, and it never fails a build: an
output without bitcode is found later, when an image needs it.

**The projection** (`source/project.sh`, run once per image). It does
what the dynamic loader would do every time a program starts, once, at
build time, in three steps.

1. *Each file by itself* (`source/unit.sh`). Every executable and every
   shared library of the closure is projected once, however many programs
   use it. `nixamura ir-program prepare` rewrites its module for its new
   surroundings:
   - musl's inline `syscall` instructions become calls to `nxm_sys()`;
   - writable data is sent to sections that are private to each address
     space (below);
   - constructors and destructors become arrays, with a descriptor that
     says whether they have run in this process;
   - position-independent code becomes fixed-address code, stack
     protectors are removed.

   What the loader would read from the file is written down: the names it
   exports, the names it needs, the libraries it names and where it looks
   for them, and which of its own exported names it reaches through the
   loader, so that another file's definition can take their place. Each
   file also gets its own copy of the compiler-rt helpers it uses, as its
   own link gave it.
2. *The loader's work* (`nixamura source-bind`). For each program: its
   `NEEDED` libraries through each file's `RUNPATH`, in the loader's order,
   then the allocator, then the C library; the shared objects it could
   `dlopen` (below); and for every name a file needs, the first file in
   that order that exports it. A needed name nothing exports stops the
   build, unless the reference is weak, and then it is null. Where a file
   ahead in the order exports a name that a later file both defines and
   reaches through the loader, the later file's definition gives way: this
   is how mimalloc's `malloc` replaces the C library's, and how bash's own
   replaces both.
3. *One module.* A file is in the image once for all the programs that
   bind its names the same way. Where programs differ (bash brings its own
   `malloc`, so every library bash can reach binds `malloc` differently
   there), the file has one copy per way. Each copy gets names of its own
   with the bindings written in (`nixamura ir-program bind`): a kernel call
   to `memset` would otherwise bind to a program's. Each program gets a
   small start module (`userland/start.c`) that runs the constructors of
   its files in the loader's order and calls its `main`. All of it is
   linked into one module in which only the programs' entry points are
   visible, and what no program can reach is dropped.

The C library is one of those files, with one difference: it is the
members of `libc.a` that the image's files refer to, with what those need
in turn, as a static link of all of them at once would take. musl is
written for that. In an image where nothing cancels a thread there are no
cancellation points, and a blocking call is then an ordinary system call
with a constant number, which is what lets the build see which calls the
image makes.

A closure with a full systemd shows why files are shared: 232 programs
and 436 files project in about eight minutes on four cores. Built one
module per program, as this was at first, the same closure was heading for
some fifteen hours.

**`dlopen`.** `nixamura source-dlopen` reads the bitcode of a program and
its libraries and follows every argument that can reach `dlopen`'s name
parameter, through wrapper functions and across libraries. Where every
such argument is a string constant, only the named objects are built in; a
bare name such as `libkmod.so.2` is searched for on the run paths of the
program and its libraries, and resolved through a name table at run time.
Where any name is computed, or the address of `dlopen` or of a wrapper is
taken, the set is not knowable, and the binder applies the loader's own
test to every shared object in the closure: one whose undefined names the
program's files, the object's own libraries and the C library can supply
could be loaded, and is built in, with the libraries only it names. Its
names bind as the loader would bind them on opening it: after the
program's files, among itself and those libraries, and visible to nobody
else, as with `RTLD_LOCAL`. An object that could be loaded and carries no
bitcode stops the build. `dlopen` (`userland/dl.c`) then looks a path up
in a table the start module hands it, runs the constructors of the object
and its libraries the first time, and `dlsym` reads the object's export
table. This is how Python reaches its C extension modules. It is also why
a closure that holds bash and Python gives bash a way to every library
that could be loaded as a bash builtin.

One thing a loader decides at run time is decided here at build time. A
library that several of those objects bring along is bound when the first
of them is opened, so its bindings can depend on the order of `dlopen`
calls. The binder binds it as for the first object in the order it
considers them, names each such library in the build log, and the
configuration has to acknowledge this as `dlopen-order`. In the systemd
closure it applies to one library, the small `libudev`, whose functions
the large systemd library also carries.

Two limits: `dlopen` of a library the program already links returns null,
and a handle finds the object's own names, not its libraries'.

**The closure.** A package that records the compiler it was built with
(Python's `sysconfig` does) drags that compiler into the closure, and
behind it the build machine's C library and shell. `nixamura
source-closure` leaves out every store path that holds a file linked
against another C library, and the configuration has to acknowledge that
as `build-platform-paths`. `config.system.build.nixamura.closure` has the
list (`foreign`), each path with the file that decided it. Nothing else is
left out: a musl program without bitcode still stops the build.

**System calls.** The call numbers the projected programs can issue are
read off the one module after everything unreachable is gone (`nixamura
source-syscalls`): the constant first argument of each `nxm_sys()` call,
with musl's few forwarding functions inlined first so their callers'
constants are visible, and the `syscall` instructions left in assembly. A
number that is computed at run time makes the image keep every call. The
set prunes the kernel's table exactly as level 0 does for ordinary
binaries.

A shared library that can also be executed (libcap's prints its version)
counts as a library and stays a file; running it is not something an image
supports.

Each file's module is reduced to the names in that file's dynamic symbol
table before anything else is done with it. Anything else was bound inside
the file when it was linked, and the loader would never let another file's
definition stand in; gnutls and OpenSSL both carry a private
`aesni_ecb_encrypt`, for instance. Template instantiations in C++ libraries
come in groups of which a linker keeps one copy among all modules; here
every copy of a file is bound for good, so each group gets its file's
prefix too.

A name the module refers to but defines only as a label in a function's
inline assembly (libpsx's signal restorer) is found in the assembly text
and given the file's prefix there too.

`__start_X` and `__stop_X`, which a linker defines around a section for
code that gathers records from every object (systemd's error maps), have
no linker to define them here. The section's variables become the fields
of one variable, each old name an alias of its field, and the two symbols
its start and end. Code placed in such a section stops the build.

A library without bitcode can only be left out, which is accepted exactly
when nothing it defines is needed. Anything else the projection cannot do
(an `ifunc`, constructors in assembly) stops the
image build with the program's path and the reason.

**The image** (`nixamura programs`). Each program's module joins the
kernel's LTO link and its native object the final link; a stub naming the
program is left at its path, and a binary format handler
(`kernel/nixamura/builtin.c`) starts the linked-in entry point when the
stub is executed, scripts with `#!` lines included. Calls the code
generator emits by plain name (`modf`, `__multi3`) resolve to one shared
archive of the C library's math routines and compiler-rt
(`source/runtime.sh`). It needs `nixamura.ring0`.

`nxm_sys()` (`kernel/nixamura/direct.c`) is inlined into the program by
the link. With a constant call number what remains at the call site is:
mark the CPU as in the kernel, switch to the task's kernel stack, call
that one handler, switch back, test for pending work. The stack switch
stays because kernel code that sleeps leaves entries on its stack for
other tasks to follow, and a program's stack is mapped in its own address
space only. Calls that need the caller's saved registers (`clone`,
`execve`, `exit`, signal return and a few more), and the path that
delivers signals or reschedules after a call, still go through the
`syscall` instruction.

That last path comes in under a number of its own, 1023, which is no call:
it hands the kernel's exit code the call that just finished. It used to
pass through the kernel's entry work like a call, and so a seccomp filter
was asked about number 1023 whenever the call that installed the filter
ended with a reschedule pending. OpenSSH's `sshd-auth` died of SIGSYS that
way, now and then, and the corpus did not see it for as long as the probe
got its banner first, because the banner comes from another process. The
entry now skips entry work for that number, and the smoke test boots with
`print-fatal-signals` and fails if any process in the guest dies of a
crash signal, answered probe or not.

**Call sites.** A call that passes constants gets a kernel entry of its
own. After musl's forwarding functions are inlined, `nixamura ir-sites`
looks at every `nxm_sys()` call in the module: where the number and at
least one argument the call actually takes are literal constants, the call
is renamed after them (`nxm_s72_d_c2_c1_d_d_d` is `fcntl(fd, F_SETFD,
FD_CLOEXEC)`). `nixamura programs` collects those names over the closure
and generates, for each, a function that runs on the kernel stack with the
handler inlined and the constants in place of the arguments
(`kernel/nixamura/sites.h`); the compiler folds what follows from them. In
the image of the small test program that `fcntl` entry is: look the
descriptor up, `set_close_on_exec(fd, 1)`, release it, with the handler's
dispatch on the command gone. Programs that pass the same constants share
an entry.

This sees the constants that are in the module when it is projected: the
program's own link has inlined the C library's wrappers where it chose to,
and no further. A wrapper it kept (musl's `fcntl()` is variadic and cannot
be inlined into callers) is one call site with a run-time argument.
Addresses are not taken as constants, so a fixed path does not yet reach
the handler; and what each entry saves has not been measured.

A program's code and constants sit in the kernel image and are shared.
Its writable data cannot be: two processes of one program each need their
own. The kernel's linker script gathers that data into one range, what the
image holds there is only the initial contents, and each address space
that runs such a program maps private pages over the same addresses
(`kernel/nixamura/pdata.c`). User-pointer checks accept that range, and a
futex in it is keyed as a private one.

**Thread-local variables.** The image has one thread-local segment for
all its programs, so the linker can turn each access into a fixed offset
from the thread pointer. The handler passes each program a program header
describing that segment, and the program's own musl copies it for each
thread exactly as in a static executable.

**C++ exceptions.** The programs' unwind tables are loaded with the image
(the kernel's own code has none), and a program linked against an unwinder
hands it their start before its constructors run; the loader an unwinder
would normally ask describes no such file. Code that passes an exception
on after its cleanup calls `_Unwind_Resume`, a call the compiler writes
only when it generates code, after every other name was bound to one
program's copy of a library. So the image has one function of that name
(`userland/start.c`), which jumps to the running program's own unwinder
through a pointer in the data each process has its own copy of.

**Checks in place of the boundary.** `nixamura.enforce` takes any of
`"stores"`, `"loads"` and `"calls"`, and compiles into the programs three
of the things ring 3 enforced: that a program cannot write the kernel's
memory, read it, or jump into its code through a pointer. Stores first. A
pass over the projected module
(`enforce/`, a small crate of its own) puts a test before every
instruction that writes through a pointer: `store`, `atomicrmw`,
`cmpxchg`, the copy and fill intrinsics, masked vector stores, and calls of
the C library's `memcpy`, `memmove` and `memset`, which are assembly in
musl. The whole write has to lie in the lower half of the address space
(stack, heap, mappings) or in the image's range of program data; otherwise
the program runs into an invalid instruction and gets SIGILL before it
writes. An intrinsic that writes memory and has no test here stops the
build. In the image of the small test program the pass placed tests before
244,112 stores, 2,116 atomic updates and 9,167 copies and fills.

`checks.source-enforce` runs a linked-in program that writes its stack,
heap, static and thread-local data and then, in child processes, tries a
store, a fill, a copy and an atomic update on a kernel address and a fill
that runs off the end of the address space: each child is killed by SIGILL
and the rest goes on. It passes.

`"loads"` tests every read through a pointer the same way (`load`, the
source of a copy, the C library's string and memory readers). A read may
touch the lower half, the program's data, its constants or its
thread-local image. The test for the lower half is inline and the rest is
a cold call. `"calls"` tests the target of every call through a pointer:
it has to lie in the programs' own code. For both, the pass gives every
function of the programs the section `.nxm_ptext` and every constant
`.nxm_prodata`, which the linker script keeps together and bounds. The
constants need the section spelled out: without it the kernel's link
merges a program's constant with an equal one of the kernel's (mimalloc's
option name "verbose" was the first), and the program then reads kernel
memory by the letter. In the test program's image 316,058 reads and
18,791 calls through a pointer are tested, and 18,419 functions and
34,275 constants placed. `checks.source-enforce` covers these too: a read
and a copy from kernel memory and a call of a kernel function through a
pointer each end in SIGILL.

The checks are narrow. Inline assembly is not
tested (2,631 uses in that image, most of them musl's atomics and system
calls), nor is code that was machine code when its package was built
(OpenSSL's assembly, a Go program), nor a program carried as an executable
or a file compiled apart from the kernel's link, which is why the option
refuses `machineCodePrograms` and `separatePlugins`. Returns and jumps
are not tested, so a return address overwritten on the stack still goes
anywhere. A read of a global the module itself defines is taken on trust.
And a constant the kernel's link creates after the pass (from a variable
it finds is never written, say) can land among the kernel's, where a read
of it would be stopped wrongly; I have not seen that happen. So the
checks stop a stray pointer in C or C++, and would not stop code written
to get past them.

Five stock modules with the tests in (`nix-build -A
smoke-source-enforced.haproxy`, and likewise lighttpd, memcached, chrony
and dnsmasq) boot and answer as they do without them; haproxy's image has
578,846 stores tested. haproxy's first run did not: every haproxy process was
stopped at a store in OpenSSL's `OPENSSL_cpuid_setup`, and the test was
right. `OPENSSL_ia32cap_P` is a common symbol of OpenSSL's assembly, and
the kernel's link had put it after the kernel's own bss, outside the range
each process has a copy of. That was so in every image with OpenSSL in it,
and nothing had shown it. The projection now gives common symbols a place
in program data (`source/unit.sh`), and an image whose program data lies
after the kernel's fails to build.

What the tests cost, in instructions per operation under emulation, for
the two benchmarks below built with and without them
(`bench-source-enforced-image`, `source-alloc-enforced-image`):

| | Without | Stores | Stores, reads and calls |
| --- | --- | --- | --- |
| `getppid` | 65 | 68 | 68 |
| `read`, 1 byte | 253 | 256 | 256 |
| `write`, 1 byte | 212 | 215 | 215 |
| `malloc` + `free`, 64 bytes (mimalloc) | 112 | 188 | 488 |
| replace one of 4096 live objects | 202 | 325 | 655 |
| `calloc` + `realloc` + `free` | 692 | 822 | 1,070 |

The system-call loops store one value per turn and gain 3 instructions,
which is the test for one store whose address the compiler knows nothing
about; they read nothing through a pointer, so the other two checks add
nothing. The allocator's paths are mostly stores and reads: store tests
add 19 to 68 per cent, and all three make `malloc` + `free` cost over four
times as much. I have not looked at where that goes. The likely place is
reads of the program's static data, which fail the inline test and take
the cold call.

**The allocator.** `nixamura.allocator` names a shared library from the
same package set whose `malloc` family replaces the C library's in every
program; it is merged like any other library, ahead of the C library. The
default is mimalloc, as nixpkgs builds it. `null` keeps musl's.

**Measured.** Instructions per call or operation under emulation
(`-icount shift=0`), for the benchmark programs built by the stock
definitions (`tests/bench-source.nix`, `tests/source-alloc.nix`):

| Call | Ring 3 | Ring 0 | Linked into the kernel |
| --- | --- | --- | --- |
| `getppid` | 186 | 167 | 65 |
| `read`, 1 byte from `/dev/zero` | 362 | 340 | 253 |
| `write`, 1 byte to `/dev/null` | 324 | 300 | 212 |

| Allocator operation | musl | mimalloc |
| --- | --- | --- |
| `malloc` + `free`, 64 bytes | 2321 | 112 |
| replace one of 4096 live objects, mixed sizes | 442 | 202 |
| `calloc` + `realloc` + `free` | 1048 | 692 |

The saving per system call is the entry and exit path, about 100
instructions; the work inside `read` and `write` is unchanged. The ring-3
and ring-0 columns are the same benchmark as an ordinary glibc binary.

Where the 65 instructions of the linked-in `getppid` go, read from the
image's disassembly: the handler itself, with nothing left of its
`pt_regs` frame, is 24 on its common path (the parent's pid looked up in
the caller's pid namespace). The other 40 or so are around it: the test
for entry work, the arguments, the switch to the kernel stack and the
mark, the call, the switch back, the tests for exit work and for a
restart, and the C library's wrapper. So a handler inlined into its call
site, which the stack switch in assembly prevents, would save a call and a
return for a call like this one. What costs is the bracket around the
handler, and that is there for the reasons given above; a call without it
would need a kernel that can sleep and take interrupts on a program's
stack, which this one cannot (that stack can be unmapped or write-protected
by another thread, or by a fork, while kernel code is on it).

**Tested** (each boots an image in QEMU): `checks.source` (the benchmark),
`checks.source-shell` (a script in which stock bash and coreutils fork,
exec and pipe into each other, with GMP's assembly and mimalloc in the
link), `checks.source-tls` (thread-local variables across four threads
and a fork), `checks.source-cxx` (a C++ program that throws through four
frames with destructors, rethrows, and catches what libc++ itself throws),
`checks.source-python` (stock CPython 3.13 running a script
that imports `math`, `struct`, `zlib`, `hashlib`, `json`, `sqlite3`,
`threading` and `socket`: every C extension module is a `dlopen` answered
from the build-time table, with OpenSSL, SQLite and the C++ runtime in the
link; the image keeps 230 system calls), and `checks.appliance-source`:
the example appliance itself (`appliance/configuration.nix`, unchanged)
with nginx, CPython, bash and every other program of its closure linked
into the kernel. It answers byte for byte as the stock NixOS baseline
does; first response 7.9 s after QEMU starts under emulation.

The small images keep 167 system calls, the appliance keeps 223.
On the current tree (the one with the corrections to the tools, the unit
step, the projection and the kernel's image size that the larger closures
needed), in one run:

- The tools' unit tests and the whole check set pass, through
  `nix-build -A checks` and through `nix flake check path:.`.
- All 19 source-form modules below pass.
- The stock PostgreSQL, vsftpd, redis and mariadb modules pass in source
  form with the corrections in `nix/nixpkgs-fixes.nix`.
- All 21 modules of the ELF-form corpus (`smoke`) pass.

Boots on QEMU's `microvm` machine hung now and then during this run (the
check of start-time values once, the recording boot of the
Firecracker-platform image once). Under emulation on a busy host the
kernel's calibration of its clock against the emulated timer fails in
about one boot in six (7 of 33 by hand), and on that machine the kernel
then waits in `calibrate_delay` for a tick that never comes. The checks
and the recording boot now run that machine with guest time counted in
instructions when there is no KVM (`-icount`); 24 of 24 boots by hand then
reached their end, and the Firecracker-platform, stop, volume and
start-time-values checks pass that way. With KVM the clock's rate comes
from the hypervisor. Whether earlier trees were hit less often or only by
luck is not known.

Of the variants with checks compiled in (`nixamura.enforce`), memcached,
lighttpd, haproxy, chrony and dnsmasq pass with store checks alone and
again with all three checks. dnsmasq with all three checks passed on its
second build: in the first its kernel link was killed for memory (see
below).

knot, like openssh, unbound, mosquitto and tor, is built with
`separatePlugins`. Without it, its kernel link was killed at 12.5 GB by the
memory limit of the machine this is developed on, twice.

dnsmasq with all three checks is the largest link here and sits at the edge
of the 15 GB machine this is developed on. Its kernel link was killed for
memory twice on the earlier tree before it passed; the build that passed was
watched at 12.5 GB, with a swap file added to the machine (which it was not
seen to use) and nothing else running. On the current tree it was
killed once at about 11 GB and passed when built again, alone, with a swap
file added that again showed no use. `nixamura.enforce` cannot be
combined with `separatePlugins`, which is what brings the larger closures'
links down, so a machine with less memory cannot build this one.

Stock modules in source form, each as nixpkgs ships it and with every
program of its closure linked into the kernel. All 19 pass the same
protocol probe as in ELF form, on this tree, in one run after the full
check set.

| Module | Programs in the closure | Built with |
| --- | --- | --- |
| memcached | 15 | `smoke-source` |
| lighttpd | 16 | `smoke-source` |
| haproxy | 17 | `smoke-source` |
| chrony | 18 | `smoke-source` |
| dnsmasq | 111 | `smoke-source` |
| unbound | 233 | `smoke-source-separate` |
| tor | 237 | `smoke-source-separate` |
| mosquitto | 232 | `smoke-source-separate` |
| openssh | 241 | `smoke-source-separate` |
| knot | 239 | `smoke-source-separate` |
| coredns | 15 | `smoke-source` |
| nats | 15 | `smoke-source-carried` |
| caddy | 15 | `smoke-source-carried` |
| etcd | 14, and 3 carried as executables | `smoke-source-carried` |
| prometheus | 16 | `smoke-source-carried` |
| minio | 14, and 1 carried as an executable | `smoke-source-carried` |
| ntfy-sh | 17 | `smoke-source-carried-separate` |
| gitea | 121 | `smoke-source-carried-separate` |
| grafana | 15, and 2 carried as executables | `smoke-source-carried-separate` |

unbound, tor, mosquitto and openssh pull in all of systemd (about 875
copies of 435 files).
Linking that with the kernel as one module took 12 GB and was killed on
the 15 GB machine this was developed on, hence `separatePlugins` (below).

Four packages do not build in nixpkgs' musl and LLVM package set as they
are: redis, vsftpd, mariadb and PostgreSQL. The compiler patches no
package. The corrections are in an overlay beside it,
`nix/nixpkgs-fixes.nix`, which a configuration adds itself
(`nixpkgs.overlays = [ (import .../nix/nixpkgs-fixes.nix) ]`) and which
changes nothing outside that package set. Each entry is a correction to
nixpkgs that could go upstream:

| Package | What stops it | With the overlay |
| --- | --- | --- |
| vsftpd | Its Makefile adds stand-in headers with `-idirafter`; the compiler wrapper names musl's headers the same way and later, so the empty stand-ins win. musl also has no `WTMPX_FILE`. | The stock module passes (`smoke-source-fixed.vsftpd`). |
| redis | Its test modules are built by a hard-coded `gcc`, and its link names libstdc++. | The stock module passes (`source-tests.redis`: PING, SET, GET). |
| PostgreSQL | PL/Perl needs a shared libperl that nixpkgs does not build for a prefixed compiler; the server is linked without exporting its names, so no extension loads. | The stock module passes (`source-tests.postgresql`) with the package as the module takes it: PL/Perl built against a perl with a shared libperl, JIT off as `services.postgresql.enableJIT` is by default. The test enables the PL/Perl extension (`services.postgresql.extensions`) and calls a function written in it, so the plugin and libperl run as part of the kernel's link; that image is 356 MB unpacked and the test gives its guest 2 GB. The variant with JIT is not supported with the overlay: the overlay builds the package without JIT, so `services.postgresql.enableJIT = true` fails at evaluation (`attribute 'jit' missing`). Supporting it means building LLVM in the source-form set and carrying it in the image, which has not been tried. |
| mariadb | wsrep-lib uses `ssize_t` without its header; the install step strips the bitcode from every tool. | The stock module passes with only the server linked into the kernel (`smoke-source-linked.mariadb`): see below. |

mariadb's closure has 270 programs carrying about 180 MB of bitcode before
any library is counted (the server and `mariadb-backup` are about 40 MB
each). Putting all of its modules into one was killed by the memory limit
of the 15 GB machine this is developed on, with and without the trim
before the merge. Its image is built with `nixamura.linkedPrograms`
(below), naming `mariadbd`: 14 of the closure's 1354 copies are linked with
the kernel and the other 1340 are compiled apart. The kernel's link then
stays under 3 GB, and the image is 586 MB before compression, most of it
the machine code of programs the service never runs (the package's 270
tools are in the closure because the module's package holds them).

These packages turned up things that were the compiler's, fixed for every
closure:

- A definition that a file ahead in the search order replaces is set aside
  under a name of its own. C++ type information is such a definition and
  says `comdat` without naming one; its comdat was renamed a second time
  and the module did not assemble (mariadb).
- A shared library that is only data (ICU's libicudata, whose object file a
  tool writes) was taken for one that only names other libraries, and its
  symbol was exported by nothing. Its read-only sections now go in as an
  object under the names it exports (`source/unit.sh`).
- Each bound copy now loses what no other module names before all are
  merged (`source/project.sh`), which lowers the memory the merge needs and
  the size of the copies compiled apart from the kernel's link.
- A copy compiled apart took the stack to be aligned to 16 bytes at a
  call. The kernel's code, and so every program linked with it, keeps 8,
  and calls those copies. The first aligned store in a C library compiled
  apart faulted. They are now compiled for the kernel's alignment.
- libc++ keeps `operator new` in a section of its own name, which the
  kernel's link put in the part of the image that is freed after boot.
  Code in a section a package named now goes into the text
  (`nixamura ir-program`).
- An object with several sections of one name (one for each COMDAT group)
  could not be given its place in the image.
- An image of more than 512 MiB did not link. The kernel takes up to 1 GiB
  (`kernel/patches/0006`); it loads no modules, whose address space that
  comes out of.

That is fourteen C and C++ services tried: ten pass as nixpkgs builds them
and the other four with the overlay, mariadb with a list of linked
programs besides. All nine Go services of the corpus pass.

knot stopped one package short in an earlier run: its dependency xdp-tools
embeds BPF objects with a link in `--format=binary`, the set's compiler
driver adds `-lunwind` to every link after the package's arguments, and
the linker embeds that library as data too, twice, under one symbol name.
The set's linker (`source/ld.sh`) now reads a library asked for by name in
the default format whatever the format in force, for every package alike.
knot also has a thread-local variable aligned to 128 bytes where the image
assumed 64 at most; the alignment now comes from the linker. With both,
knot builds from the tree, boots and answers.

The largest link, dnsmasq with all three checks, is at the edge of the
15 GB machine: see the status above.

A set-wide rule for redis's case was tried twice and taken out again: with
`gcc` and `g++` on every package's PATH as names for the set's compiler,
redis builds, but Meson then takes `gcc` for a build-machine compiler and
stops for want of a build-machine `ar` (argp-standalone was the first to
fail). The names do more harm across the set than the one package they
help, which is why redis's correction is in the overlay.

Two other corrections in the overlay have a set-wide form that was not
adopted, because each changes every package's hash and so costs a rebuild
of the whole set: moving a package's own `-idirafter` directories after the
C library's in the compiler wrapper (vsftpd), and adding libc++'s directory
to the run path where the linker wrapper takes `-lstdc++` as `-lc++`
(redis).

The knot module did not evaluate for a cross package set, for a reason
that is not knot's: NixOS takes `nixpkgs.pkgs` through `appendOverlays`,
which returns nixpkgs' inner set, without the splicing that picks the
build-machine variant of `nativeBuildInputs = [ pkgs.makeWrapper ]`. The
module here keeps the spliced set through that call, which leaves the
derivations of modules that already evaluated as they were.

One fault of this kind is common to many packages and is handled in the
set's linker (`source/ld.sh`), for every package alike: build systems
written for GCC pass `-lstdc++` and `-latomic`. The set has libc++ and no
libatomic (the compiler emits atomics inline), so a name the link cannot
find is taken as that. Node.js, which ntfy-sh's build needs, links with
it.

### The same on glibc

`nixamura.sourceLibc = "gnu"` takes nixpkgs' glibc-and-clang set in place
of the musl one, for packages that do not build against musl. Programs and
libraries are compiled by the same wrappers and carry bitcode as before.
glibc itself is built by GCC, as nixpkgs builds it, and has none, so the
projection treats it the way it treats any machine code: the members of
its static archives that the image's files need are linked into the kernel
as they are. What that took:

- **Indirect functions.** glibc picks `memcpy` and some forty other
  routines when a program starts; in a static link each is a slot the
  start code fills by calling a resolver. The kernel's link has no such
  slots. Each of these functions becomes a jump through a pointer in the
  data every process has its own copy of, and the projection writes the
  table glibc's start code walks to fill the pointers (`nixamura
  native-ifunc`, `source/unit.sh`).
- **What a linker provides.** The bounds of the constructor arrays, `_init`
  and the like come from `source/libc-link.S`. glibc's own members'
  constructors lie between two of those bounds, so glibc runs them itself.
  Its code to relocate a static position-independent program is replaced
  by a return.
- **A program's own copy of a libc variable.** gnulib brings its own
  `error_message_count` and obstack handler; under a dynamic loader those
  take the place of glibc's. Here glibc's definition is made a reference
  to the program's in that program's copy of the library (`nixamura
  native-undefine`).
- **System calls.** They stay `syscall` instructions, so none is
  specialized by call site and no kernel handler is inlined into one: that
  is the price of this set against the musl one. For the image's set of
  calls, the numbers are read off the machine code, through the register
  copies GCC makes. Where a number cannot be read that way (`syscall()`
  itself, a number passed between functions), the analysis of the
  closure's ELF files answers, as it does for a Go program; the build
  checks that each such function is in glibc's shared libraries by name
  and stops otherwise.
- **The routines generated code calls** (`floor`, `__udivti3`) are musl's
  in these images too: glibc's mathematics picks routines at start and
  sets `errno`, and that archive must keep no state.

Not there for this set: compiled unit scripts (`compileScripts` stops the
build), the allocator option (glibc's own malloc is used), and anything
glibc itself loads with `dlopen` (character-set converters, name-service
modules other than files and DNS): the image has no loader, and such a
call fails at run time where the musl set has no equivalent feature at
all. `nixamura.enforce` refuses machine code, so it refuses this set.

`checks.source-shell-gnu` runs the shell test's script with bash and
coreutils built this way.

Three stock modules have booted in this set, each as nixpkgs ships it
(`nix-build -A smoke-source-gnu.<name>`, 2026-12-25): vsftpd answers
`220 (vsFTPd 3.0.5)`, dnsmasq answers a DNS query (its start script run
by this set's bash and coreutils, and D-Bus's library in its closure),
and lighttpd answers over HTTP. In the musl set vsftpd builds only with the
project's corrections to nixpkgs; here it builds as nixpkgs ships it,
after one change to the set's compiler and none to the package. vsftpd
carries stand-in headers for systems that lack the real ones and names
their directory with `-idirafter`. GCC has the C library's include
directory built in ahead of every `-idirafter`; nixpkgs' clang wrapper
names it with `-idirafter` itself, after the package's flags, so the
stand-ins won and `prctl` was undeclared. The set's compiler now names
the C library's directory first (`source/cc-libc-first.sh`), which is
the order GCC gives.

A wider pass compiles and projects, without linking a kernel, the
closure of each further module that `tests/accept/` found the front end
to accept (`--argstr libc gnu -A projected` there). It was begun on
2026-12-25 and stopped by this machine's disk after nine modules:

- **Compile and project as shipped (8):** tinyproxy, iperf, atd, cron,
  radvd, ngircd, privoxy, sslh.
- **Does not compile (1):** endlessh. Its Makefile runs `cc`, and this
  set, like every LLVM set in nixpkgs, is a cross set, where compilers
  have the platform's prefix and there is no plain `cc`. redis fails the
  same way on `gcc`. It is one class, and it is a property of how the
  set is made, not of glibc: a set built as a native one would have the
  plain names. That has not been tried.

### A native set on glibc

`nixamura.sourceNative = true` (with `sourceLibc = "gnu"`) builds the
set as a native one: nixpkgs' ordinary package set, taken whole from
the binary cache, with one more stage on top whose standard environment
has this project's compiler and linker (`config.replaceStdenv`; in
`source/default.nix`, `native = true`). Compilers there have their plain
names, build and host platform are the same, and package definitions
take the paths nixpkgs itself builds and tests, where a cross set takes
their cross-compilation paths. The cost is build time: what packages are
built with (perl, python, cmake) is compiled by this set too, so
dnsmasq's closure is about 340 builds here against about 50 in the
cross set. LLVM, GCC, Go and Rust are not built again, and sources are
fetched by the stock set.

The toolchain is arranged as in the cross sets (libc++, compiler-rt,
LLVM's unwinder, lld). That took eight corrections to what nixpkgs gives
a native clang at first. Each was found by a build or a projection that failed,
and each is made once for the whole set:

- **Base tools.** nixpkgs' standard environment hands the package set the
  bash, coreutils, grep and so on that it was itself made from, which are
  GCC's and carry no bitcode. They are built again here.
- **The unwinder.** A native C program is linked against it only if it
  uses it, and the C library linked into the image with it does. Every
  program is linked against it, as in the cross sets.
- **libc++** is built on GCC's runtime library unless the platform says
  useLLVM; its definition is shown a platform that does.
- **GCC's library directories** are on every link the stock wrapper makes,
  where a link naming `libatomic` then finds GCC's. They are taken off.
- **`windres`.** LLVM's tools include a Windows resource compiler under
  that plain name, and boost's build tool takes its presence to mean a
  Windows target. It is left out.
- **`as`.** LLVM has an assembler only inside clang, and kexec-tools'
  configure script stops without the command. The stock GNU one is there.
- **`-lgcc`.** graphite2 names GCC's runtime libraries itself. Those names
  lead to compiler-rt and LLVM's unwinder.
- **`gcc` and `g++`.** systemd's build runs `gcc` by name. The names lead
  to this compiler, unless the build brings a GCC of its own (glibc's
  locale tools do), which then gets them.

Three more corrections came from the first closure with systemd's
programs in it (redis is linked against systemd's library):

- **Two steps.** A script a package installs takes its `#!` line from
  the shell builds run with, which was the stock bash, without bitcode
  (jemalloc's `jemalloc.sh`). The set is made in two steps, as nixpkgs
  makes its own: the first builds the shell and the basic tools, and
  the second runs every build with those.
- **LLVM as tools only.** The stock LLVM hands whoever takes it its own
  zlib, and natively a tool's libraries are on the link line: systemd,
  which takes `llvm-strip`, was linked against the stock zlib. The set
  gets LLVM's programs and nothing else of it.
- **`__nss_disable_nscd`.** systemd's programs call this function, which
  glibc has only as a shared library. The static library an image links
  never asks the cache daemon, so the function is there and does nothing
  (`source/libc-link.S`).

And two that are not about the package set, found by the same closure
and fixed for every image:

- **16-byte stacks on glibc.** The kernel's link compiles everything for
  a stack aligned to 8 bytes, while glibc is GCC's machine code and
  assumes 16. redis faulted in `__pthread_attr_copy` on an aligned store,
  and sshd in `vsprintf`, reached from `getnameinfo`: with an odd number
  of arguments on the stack, a call laid out by the 8-byte rule starts
  its callee 8 bytes off, whatever the caller did with its own frame. On
  a glibc set the projected module now carries a flag that overrides the
  kernel's, so the whole image is linked for 16 bytes, and every function
  of a program aligns its own frame as well (`stack16` in the tools). The
  cross-compiled glibc images that passed before this had the same fault
  waiting in them.
- **objtool.** util-linux's `lscpu` probes for Xen with data inside
  inline assembly, and objtool stopped the kernel link on a jump it
  could not follow there. That is now a warning (`kernel/patches/0007`).

Two packages come from the stock set by name, as the compilers do:
`bpftools` and `systemtap-sdt`. Both only run while systemd and glib are
built, leave nothing in what is built, and are written for GCC alone.
That is a list of two package names in the set's definition, and the one
place it has one.

Results on this set, each built as nixpkgs ships it, every program linked
into the kernel, booted, probed:

| | Result | On |
| --- | --- | --- |
| `checks.source-shell-native` (bash, coreutils, a test script) | passes | 2026-12-28, the rebuilt set |
| dnsmasq | answers a DNS query after 7 s | 2026-12-28, the rebuilt set |
| openssh (251 programs with systemd's) | answers with its banner | 2026-12-28, the rebuilt set |
| vsftpd | answers `220 (vsFTPd 3.0.5)`; on musl it needs the fixes overlay | 2026-12-28, the rebuilt set |
| lighttpd | answers over HTTP after 7 s | 2026-12-28, the rebuilt set |
| redis (233 programs with systemd's, a 210 MB image, 4 GB machine) | PING, SET, GET after 19 s; on musl it needs the fixes overlay | 2026-12-28, the rebuilt set |
| unbound | answers a DNS query after 31 s | 2026-12-28, the rebuilt set |
| mosquitto | answers an MQTT connect after 12 s | 2026-12-28, the rebuilt set |
| tor | answers after 19 s | 2026-12-28, the rebuilt set |
| haproxy | answers over HTTP after 7 s | 2026-12-28, the rebuilt set |
| chrony | answers an NTP query after 6 s | 2026-12-28, the rebuilt set |
| knot | answers a DNS query after 12 s | 2026-12-28, the rebuilt set |
| mariadb | builds as shipped (on musl it needs the fixes overlay) and its 315 programs pass every check of the projection; merging their bitcode was then killed for lack of memory on this 15 GB machine, as on musl. Not tried on a larger one | 2026-12-27, this tree |
| PostgreSQL | does not build: natively nixpkgs builds its JIT plugin, which needs LLVM as a library, and this set has LLVM's tools only. Not rerun on this tree | 2026-12-26 |
| memcached | does not build without the fixes overlay: cyrus-sasl calls undeclared functions, which nixpkgs lets through for GCC only | 2026-12-27, this tree |

"This tree" is the set with the six corrections described below.

A wider pass (`tests/accept/accept.nix` with `libc = "gnu"` and `native =
true`: compile the closure and project it, without the kernel link) went
over 28 more stock modules before the disk ran short. Fourteen compiled
and projected as shipped: endlessh, tinyproxy, iperf, cron, radvd, ngircd,
privoxy, sslh, stubby, atftpd, monit, bird, icecast, nginx. The other
fourteen gave the causes below, which the table's three failures share:

| Cause | Modules | What was done |
| --- | --- | --- |
| a call of an undeclared function is an error for clang; nixpkgs relaxes it for GCC | memcached, postfix, dovecot, squid, httpd (all through cyrus-sasl) | nothing: made a warning for the whole set, it turned configure tests for a declaration into a yes (unbound then called a function glibc lacks), so it was taken out again |
| what links keeps debug information that names the compiler's directories, so the toolchain is in the closure | openntpd, bind, mariadb, and probably ntpd (a stock library in its closure; not traced to the file) | nothing this set links carries debug information |
| a plain `strip` at install removes the bitcode | mariadb | the set's `strip` keeps the two sections |
| ld.lld accepts a shared library whose undefined names nothing on the line defines, where GNU ld refuses; configure then picks a library that cannot load | atd (libfl without `yylex`) | the set's linker makes GNU ld's check (`source/lld-shlib-undefined.sh`) |
| C++17 took `std::binary_function` out and libstdc++ keeps it | dovecot (clucene) | libc++ is asked to keep what C++17 and C++20 removed. The first attempt used one macro for all of it, which libc++ 21 no longer has, and did nothing; the per-feature macros replaced it on 2026-12-28 |
| an ifunc, which a loader resolves | rsyncd | lowered to a constructor and indirect calls when a unit is prepared (every set) |
| glibc loads its unwinder by name; a program linked `--as-needed` has none | opensmtpd | the binder gives such a program the closure's unwinder; opensmtpd's closure projects with it |
| a comdat named only by its definition lost its name in the bind rename | i2pd | the name is written out first (every set) |
| the manual needs pandoc, and the set would build GHC | pgbouncer | Haskell comes from the stock set, as the other compilers |

kea is not fixed: it does not compile against boost 1.87 with clang 21
(an enum value outside its range in a constant expression, which clang
makes an error and GCC does not).

The rest of the list was run on 2026-12-28, on the set with the six
corrections described below, the four cyrus-sasl modules with the fixes
overlay:

| Module | Result | Cause |
| --- | --- | --- |
| zabbix-agent | compiles and projects as shipped | |
| postfix, squid, httpd | compile; the projection refuses them | the toolchain is in the closure through openldap's `slapd`. This project's linker wrapper asked lld to strip debug information from a file's machine-code inputs, and lld does not in a relocatable link (every set) |
| dovecot | clucene does not compile | the libc++ macro above |
| samba, frr | do not link | nixpkgs gives them the libunwind of nongnu.org, the set's compiler put LLVM's `libunwind.h` first, and they were compiled against one and linked against the other |
| rspamd | vectorscan and doctest do not build | vectorscan runs `nm -f p`, GNU's short form, which LLVM's nm refuses; doctest builds with `-Werror` and clang has a warning GCC lacks |
| murmur | zeroc-ice and qtbase do not build | zeroc-ice: `-Werror` and a clang-only warning (nixpkgs marks it broken on Darwin); Qt 5's qmake cannot read the library search path from this linker |
| transmission | libutp and fmt 9 do not build | libutp: `-Werror` and a clang-only warning; fmt 9's tests specialize a standard trait, which libc++ 21 refuses |

Four of those causes are the set's or this project's and were corrected
on 2026-12-28: the linker wrapper strips that object itself, the libc++
macros, the unwinder is no longer given to the compiler as a package
with headers (a GCC set has no `libunwind.h` but nongnu's), and the
set's `nm` takes a format's first letter. The first of the four changes
the musl and cross-glibc sets too, which are not rebuilt yet.

On the native set rebuilt with them (2026-12-28), the twelve boots of
the table above pass again (the shell check and eleven modules; the
times in it are from the day before). Compile and project only:

- postfix, dovecot, squid and httpd pass, with the fixes overlay for
  cyrus-sasl.
- zabbix-agent and the 22 modules of the earlier pass (ntpd through
  nginx) pass again.
- samba and frr compile and link, and after two corrections to the
  projection their closures pass every check of it; neither fits this
  machine. The corrections, for every set: python's `libpython3.so` has
  no code of its own but, with LLVM's runtime, the two start-file
  functions every shared object gets, and the rule for a library without
  code now allows those (`source/unit.sh`); FRR names the bounds of its
  `xref_array` section in module-level assembly, which now follows the
  definition the projection gives them (`asm_own` in
  `tools/src/ir_program.rs`). What stops both is what stops mariadb:
  merging the bitcode is killed for memory on 15 GB. samba's closure is
  381 programs in 7,429 bound copies of 1,013 files, frr's 136 programs
  in 5,218 copies of 513 files; openssh's 251 programs take 1,021 copies.
  The binder now says where copies go (`source-bind: N copies of ...`).
  In frr's closure the C library is bound 26 ways: programs carry their
  own definitions of names it also exports and reaches through the
  loader (gnulib's `obstack_alloc_failed_handler` is the first it
  names), so the library gives way differently from program to program,
  as it would in a process, and every file that calls it is copied once
  per way. One copy of the code with the overridden variable reached per
  process would end that; it is not built.
- rspamd: vectorscan builds, doctest does not.

The others are a package's own flags or sources against clang 21
(doctest, libutp, zeroc-ice, fmt 9, Qt 5, boost for kea). nixpkgs handles
these package by package where it builds with clang, and this project
does not: turning `-Werror` off for the whole set would make configure
tests pass that should fail, as relaxing undeclared functions did. So
rspamd, murmur, transmission and kea do not build in this set.

The four corrections to the set itself rebuild every package in it. On
the set rebuilt with them (2026-12-27), no package failed, and:

- atd, openntpd, rsyncd, pgbouncer, opensmtpd, bind and i2pd, which had
  failed, compile and project as shipped.
- The shell check, dnsmasq, openssh, vsftpd, lighttpd and redis were
  linked into the kernel, booted and probed again, and pass.
- mariadb's client programs kept their bitcode and its PAM plugins no
  longer name the compiler. It was then refused for the stock coreutils,
  and ntpd for compiler-rt's sanitizer runtimes, both through perl, which
  records what its build saw: where `pwd`, `ln` and `uname` were found,
  and the compiler's include path. The compiler wrapper put the coreutils
  it was made with ahead of the set's on every build's PATH, and listed
  compiler-rt among its packages for the sake of its headers.

Two more corrections followed, both to the wrapper and so two more
rebuilds: the second step's wrapper is made with the set's own coreutils,
and natively it is given compiler-rt's headers alone.

On the set with all six (2026-12-27), no package failed, and the wider
pass was run again over 22 modules: ntpd, atd, openntpd, rsyncd,
pgbouncer, opensmtpd, bind and i2pd, which had failed, and endlessh,
tinyproxy, iperf, cron, radvd, ngircd, privoxy, sslh, stubby, atftpd,
monit, bird, icecast and nginx. All 22 compile and project as nixpkgs
ships them. That pass stops before the kernel link: of the 22 only
those in the table further up have been booted. The table is from this
set.

About 630 packages are built by the set for these closures, systemd among
them, with none failing on the last pass before those corrections. endlessh, which does not
compile in the cross set for want of a plain `cc`, compiles here.

None of these nine has been linked into an image or booted. mariadb's
build stopped at jemalloc, whose configure script links a test program
with `-lstdc++` and runs it: the linker of the set took that name as
libc++ but left libc++'s directory off the run path, the program did not
start, and configure took that for a pointer size of 0. The directory is
now added where the name is changed (`source/ld-libcxx-rpath.sh`);
mariadb has not been rebuilt since, and the three modules above booted
on the linker as it was before.

### Programs from other compilers

The projection takes a program by the bitcode of its link, and a Go
program has none for its Go code. What it does have depends on how its
package links it:

- Through the package set's linker (a Go program that uses cgo: coredns,
  nats, caddy). The linker wrapper stores the Go code as the machine-code
  part of the program, beside the bitcode of its C parts, and the
  projection links both into the kernel. The Go runtime then runs as part
  of the kernel image: its code is not recompiled, its system calls stay
  system-call instructions, and nothing is inlined into it. Two things
  had to hold for any compiler's output, not Go's in particular: symbol
  names the kernel's symbol table cannot hold are renamed (`nixamura
  elf-names`; coredns has 114,671 of them), and read-only sections under
  names the kernel's linker script does not know are placed in the image.
  The image build now fails if any allocated section is left past the
  image's end, where the link puts a section nobody named.
- By its own linker, statically (etcd's three programs, minio). Such a file
  never met the package set's linker, and the projection has nothing to
  take. It stops the build unless `nixamura.machineCodePrograms = true`,
  which keeps it as an ordinary executable in the image: the kernel loads
  it as it loads any ELF file, in ring 0, next to the linked-in programs.
  The image's system calls are then those of the projected programs plus
  what the ELF analysis finds in the closure's files. The assumption
  `machine-code-programs` states this, and the projection's `carried`
  file lists the programs.

The Go runtime makes its system calls through one routine that takes the
number as an argument, so the projection cannot read a Go program's calls
off its machine code the way it reads hand-written assembly. For such a
file, and for a carried program, the analysis built for ordinary binaries
(`nixamura analyze`, which follows Go's calling convention) is run over
the closure's files, and what it finds at call sites inside that file is
added to the calls read off everyone's bitcode. coredns keeps 191 system
calls that way. prometheus keeps every call: one caller in it passes a
number that analysis cannot bound. The images of nats, caddy and etcd
above were built before this and keep every call.

### Closures too large to link whole

`nixamura.separatePlugins = true` gives the kernel's link only the copies
of files that some program starts with. A copy that programs reach only
through `dlopen` is compiled to machine code in the projection, on its own,
and linked in as such. It is still part of the image and still loaded from
the build-time table; what it loses is the inlining of kernel handlers
into its code, so its system calls are function calls into the kernel.
For unbound's closure that is 559 of 875 copies, and the kernel's link
then peaks near 4 GB. The image is large: tor's kernel has 178 MB of text. Off by default: for the Python check it would move
every C extension module out of the link.

`nixamura.linkedPrograms = [ "/nix/store/...-mariadb-server/bin/mariadbd" ]`
goes further, for a closure whose programs are too many to hold in one
module at all. Only what the listed programs start with is linked with the
kernel; every other program and shared object is compiled apart from its
source form in the same way. The module of all programs is then never
made, so nothing can say which functions pass a system call number on, and
such an image keeps every system call. A path in the list that is not a
program of the closure fails the build. Like `separatePlugins`, it cannot
be combined with `nixamura.enforce`.

What it does not do yet:

- C++ exceptions work in a linked-in program (`checks.source-cxx`), with
  two limits. The unwinder searches the image's unwind tables one entry
  after another, for every frame it passes, and each process reads all of
  them in when it starts: fine for the test, slow for an image with
  hundreds of thousands of functions. And a C program that opens a C++
  shared object with `dlopen` has no unwinder of its own to hand the
  tables to, so an exception in that object ends the program.
- Constructors in a native object and `ifunc`s stop the build. Default
  symbol versions are resolved (libxcrypt has them); a name that is both
  defined and the default version of something else stops it.
- The private data pages are not in any VMA. The few calls that pin user
  pages (direct I/O, `vmsplice`, `process_vm_readv`) fail on a pointer
  into a program's static data. `fork` copies the pages eagerly, all
  programs' data at once, and the range is rounded up to 2 MiB. Every
  thread's thread-local block holds every program's variables.
- Levels 1 and 2 as built for ordinary binaries do not apply to a
  projected program's calls: those rewrites work on machine code. Its call
  sites with constant arguments get their own entries (above); fixed paths
  and level 2's recipes by kind of descriptor have no counterpart yet.
- The handle of the main program (`dlopen(NULL)`, `RTLD_DEFAULT`) finds
  the names the program's own file exports and those of opened objects,
  not those of the libraries it was linked against. An object is never
  unloaded.
- A library without bitcode that a program names is left out when nothing
  binds to it (libunwind under a C program); its constructors, if it had
  any, do not run.
- Retpolines a package asks for are dropped from its code, and stack
  protectors are compiled out.
- Compiled-in checks replace part of the hardware boundary, and only
  when asked for (`nixamura.enforce`, above): stores, reads and calls
  through a pointer, written in bitcode. Returns, jumps, inline assembly
  and machine code are unchecked, so apart from stray pointers a linked-in
  program is trusted as ring 0 is.
- More than one CPU has had the appliance and one short stress program in
  each form, eleven runs each (see "More than one CPU"). Nothing has run
  for long, no stock
  multi-threaded service has been run under load on several CPUs, and no
  race detector has been used.

## Unit scripts compiled ahead of time

A unit's `script =`, `preStart` and the like are bash scripts, and bash
decides at run time which programs to start. With
`nixamura.compileScripts = true` (source form only) each such script is
specialized at build time: [`mix/`](mix/README.md), a partial evaluator
over LLVM bitcode, runs bash's own bitcode on the script with what the
configuration fixes (the script's text, `PATH`, the sealed store, the
user) and writes out what is left. For dnsmasq's `preStart` that is the
four programs it starts, each with its path and arguments as constants,
and a check at every point where the build assumed something about the
running system. A check that fails goes on from there as bash was
written, so the result is right either way. The build fails if a script
cannot be followed to its end or starts a command it cannot name.

Four stock modules boot with their scripts compiled and answer their
probe: dnsmasq, unbound and mosquitto run the whole script on the
compiled path; openssh's key generation left it at its first `$(...)`
and finished as bash wrote it, until the SIGCHLD hold described below. Either option is off by default and changes no image that does not set
it.

A compiled script can be in the image in two forms. By default it is a
statically linked program the image carries as machine code (which needs
`machineCodePrograms`). With `nixamura.linkCompiledScripts = true` it is
built as a program of the source-form package set, by the set's own
compiler driver, and the projection links it into the kernel with the
closure's other programs: the dnsmasq, unbound, mosquitto and openssh
images boot that way and answer their probes, with the scripts behaving
as described above, and the kernel's symbol table holds the script's
code (`nix-build -A smoke-source-linked-scripts.dnsmasq`). The
specialized module brings its own private copy of the C library, as the
build left it.

With `nixamura.compileCommands = true` as well, each program a compiled
script starts with a file, arguments and environment known at build time
is itself specialized to them: `mkdir -m 755 -p /var/lib/dnsmasq` becomes
a program that does that, with the option parsing already done, and the
script starts that program. It checks at its start that it was given
what it was built for, and is the program as written where it was not.
It is built from the program's own bitcode and that of the shared
libraries it names, and is linked into the kernel like the script.
A program the specializer does not get through in fifteen minutes (or a
script, or a file without bitcode) is started as before, and the build
says which. dnsmasq's image boots this way with `mkdir`, `touch` and
`chown` specialized and `dnsmasq --test` as before
(`nix-build -A smoke-source-compiled-commands.dnsmasq`). openssh's image
boots this way too and answers with its banner: all eight commands of
its key script are specialized, both `ssh-keygen` runs among them, and
since the SIGCHLD hold described below the whole script stays on the
compiled path. The dnsmasq result is from the tree before socket units
were added.

With `nixamura.callCommands = true` on top of that, a specialized
command is also made a part of the compiled script, and the script
enters it as a call: after its fork, where it would have called
`execve`, it does by hand what `execve` does to a process
(`source/exec-call.c`: close-on-exec descriptors closed, caught signals
back to their defaults, a new stack with the arguments, environment and
auxiliary vector) and jumps to the command's specialized start. The
script's memory stays mapped and the process keeps its name. A command
that was not specialized is started as a file as before. dnsmasq's image
boots this way and answers its probe
(`nix-build -A smoke-source-called-commands.dnsmasq`), with no line on
the console about leaving the compiled path. Booted once more with the
system-call record on (`nixamura.snapshot=`), the script's process tree
made four `fork` calls and one `execve`: `mkdir`, `touch` and `chown`
ran without one, and the one is `dnsmasq --test`, which was not
specialized. The result is from the tree before socket units were
added.

### A child in its parent's memory

What a fork costs is the copy of the address space, and for these
scripts that copy is made only to be thrown away at the next
instruction. `nixamura.shareForks` (on by default with
`compileScripts`) makes such a fork with vfork: the child is still a
process of its own, with its own id, descriptors, signal actions,
directory and umask, and its `exit` ends only itself, but it runs in the
script's memory while the script waits in the call. Nothing is copied.

Dropping the process altogether was looked at first and cannot be made
exact. A specialized `mkdir` still reaches almost every function of the
program through its give-up paths, so no check over the system calls
left in it passes anything; and a command that asks for its process id
would be given the shell's. A vfork child keeps every per-process answer
true and removes the copy. How much time that saves has not been
measured.

The specializer marks a fork for this where it saw the child come to
start a program while holding no pipe of the script, and the script do
nothing the child could notice before it waits for that child
(`mix --vfork`, `mix/src/vfork.rs`, `mix/src/hold.c`). Three things make
the shared memory safe:

- Every store on the child's side is preceded by a call that notes the
  bytes it replaces, and the script puts them back when it goes on.
  Memory the child allocates comes from pages of its own, which the
  script unmaps.
- The child's side may make only system calls that touch what is its
  own and can be made twice. Before anything else there, the child
  ends, the script puts its memory back and makes the child again with
  an ordinary fork. That site is not tried again.
- The child has every signal blocked until its program starts, so no
  handler of the shell's runs in it.

With `callCommands` the specialized command itself runs in that memory.
It has its own variables, which the script puts back from a constant
copy afterwards, and each of its system calls goes through a tracker so
that what it maps is unmapped and its `brk` is moved back
(`mix-part --share`). A command keeps the copying fork where that
cannot be done: where objects without bitcode in it have variables,
where a system-call number in them cannot be read, or where it asks
for something that holds for a whole address space and cannot be put
back (`mlockall`, `shmat`, `userfaultfd` and a few more). A command
that comes to such a call anyway through a number not known when the
image was built is stopped with a line on the console.

dnsmasq's image, rebuilt this way on 2026-12-24
(`nix-build -A smoke-source-called-commands.dnsmasq`), boots and answers
its probe with nothing on the console about leaving the compiled path.
Booted once more with the system-call record on, the script's process
tree made four `vfork` calls, one `execve` and no `fork`: `mkdir`,
`touch` and `chown` each ran in a child that shared the script's
memory, and the fourth child is `dnsmasq --test`, which is started as a
file. The same script run outside an image under `strace` shows the
same. That is the only image booted with it so far; the other
compiled-script variants have not been rebuilt since.

What is different from the script as bash runs it:

- The command runs in the shell's address space, so a memory-safety bug
  in the command can damage the shell, where before it could not.
- A signal sent to the child between its creation and its program's
  start acts on the program, as one sent a moment later would.
- The kernel shows the shell's arguments for the command's process
  (`/proc/<pid>/cmdline`); its name is the command's.
- A child that ended early to be made again was a process for that
  moment: a process id is used up, and its time is counted in the
  script's child times.

After `$(...)` a compiled script used to go back to bash as written:
bash reads the child's output and only then waits for it, its SIGCHLD
handler has usually collected the child by then, and the wait the
specializer had taken to find the child found none. Compiled scripts are
now built with `mix --hold-sigchld`: from a fork to the wait for that one
child SIGCHLD stays blocked, so the child's end is noticed at the wait,
which is one of the orders the original program could have run in. Every
change the program makes to its signal mask goes through a helper that
keeps the signal blocked meanwhile and shows the program the mask it
asked for; the hold ends at the wait, at an exec, at a wait for a signal,
and wherever the program goes on as written. A CHLD trap therefore runs
no earlier than the next wait. openssh's image, rebuilt this way on
2026-12-24 (`smoke-source-compiled-commands.openssh`), answers with its
banner and its console shows no hand-over at all, where it showed one
before. The other compiled-script variants were then rebuilt with it,
one at a time, on 2026-12-24, and all boot and answer their probe:
scripts compiled for dnsmasq, unbound and mosquitto; dnsmasq with its
commands specialized, and with them entered as calls; and the compiled
script linked into the kernel for dnsmasq, unbound, mosquitto and
openssh.

## Results

Measured in QEMU 10.1 with software emulation (TCG, no KVM), one vCPU and
1024 MB. Everything runs Linux 6.18.37.

The example appliance, built at level 2, against the same configuration
booted as stock NixOS:

| | Stock NixOS | nixamura image |
| --- | --- | --- |
| Time from QEMU start to first HTTP 200 | 102 s | 10 s |
| Kernel text (`_stext` to `_etext`) | 17.1 MB, plus 133 MiB of modules on disk | 7.2 MB |
| System calls in the table | 383 | 220 |
| Store paths needed to boot | 591 (1.2 GiB) | 93, inside the image |
| Files to boot | kernel, initrd, root filesystem | one 58 MB `bzImage` |
| HTTP response | reference | byte-identical, `Date` header aside |

What the planner did for the appliance:

| | |
| --- | --- |
| ELF objects in the closure / loaded by the services | 867 / 174 |
| Reachable `syscall` instructions | 446 |
| Kinds of call with their own kernel entry | 583 |
| Call sites patched in place | 147 |
| Calls unwrapped through function copies | 2,112 of 2,169 candidates |
| Function copies made, deepest chain | 1,051, 10 calls |
| Entries with a descriptor-kind recipe | 5 |
| Fixed paths | 2, both resolved to "does not exist" |

Other images:

| Image | System calls kept | Kernel text | `bzImage` | First answer |
| --- | --- | --- | --- | --- |
| `tests/fixed.nix` (one C program) | 142 | 6.2 MB | 48 MB | |
| `tests/restart.nix` (Python) | 206 | | 57 MB | |
| redis | 256 | | | 6 s |
| PostgreSQL | 260 | | | 12 s |

Some cautions about these numbers.

- The per-entry measurement below is the only performance evidence, and
  it says levels 1 and 2 buy almost nothing in this appliance.
- TCG magnifies the boot-time gap: under KVM both numbers shrink and the ratio
  will differ. The baseline figure is also a first boot, which includes
  one-time activation work.
- Most of each image is the closure, not the kernel. Carrying each unit's
  default `PATH` as NixOS defines it brings in coreutils, findutils, grep,
  sed and the systemd package, and `/bin/sh` brings in bash. That is why a
  one-program closure is still 87 store paths. Nothing prunes it yet.
- "Byte-identical" covers one request path of one appliance. It is a smoke
  test, not the spec's differential replay harness.

## Stock modules

`tests/smoke.nix` is a corpus of 21 service modules as nixpkgs ships them,
each with a minimal `enable = true` configuration. For each one the corpus
builds an image at level 1, boots it, and requires a protocol-level answer
from the service: an HTTP response, an SSH banner, a DNS reply, an MQTT
CONNACK, an NTP reply.

- **Boot and answer (21):** openssh, caddy, haproxy, lighttpd, memcached,
  unbound, coredns, knot, chrony, mosquitto, nats, etcd, minio, mariadb,
  prometheus, grafana, gitea, ntfy-sh, dnsmasq, vsftpd, tor. Together with
  nginx, redis and PostgreSQL, which have their own checks.
- **Refused at build time:** none of the corpus. dnsmasq (`Type=dbus`),
  vsftpd (a forking service with a restart policy) and tor (`RootDirectory=`
  with bind mounts) were refused until those settings were carried.

### Socket units

A service with a socket unit of its own name (`systemd.sockets.<name>`,
`Accept=false`) is carried: PID 1 opens what the unit listens on once,
before any unit starts, and the service's main process gets the sockets
as descriptors 3 and up with `LISTEN_FDS` and `LISTEN_PID` set. The
sockets outlive the process, so connections made during a restart wait.
The departure from systemd is that the service is started at boot, not
at the first connection (assumption `service/<name>/socket`). A unit that
orders itself after the socket or requires it gets the service. Only
`ListenStream=` and `ListenDatagram=` with a port, an address and a
port, or a path are taken; any other `socketConfig` key fails the build.
`tests/socket.nix` is the check (`checks.socket`): three requests to one
port answered by three processes. It passes. (Its first two runs failed
for a reason worth knowing about a socket that outlives its service: a
request the client had given up on was still waiting, and the next
process answered that one, to nobody.)

A socket unit with `Accept=true` starts a process for each connection.
The unit to name in `nixamura.services` is then the template
(`sshd@` for `services.openssh.startWhenNeeded`, `rsync@` for
`services.rsyncd.socketActivated`), which must take the connection as
`StandardInput=socket`. PID 1 is woken by the listening socket, accepts
every waiting connection and starts a thread that runs the unit with the
connection as its standard input and output. What systemd adds and this
does not: an instance name (`%i` is empty), `REMOTE_ADDR` and
`REMOTE_PORT`, and limits on connections (assumption
`service/<name>@/socket`). `tests/socket-accept.nix` is the check
(`checks.socket-accept`): an SSH banner from sshd started that way. It
passes, over two boots with one connection each; two connections in one
boot have not been tried.

Both of those are images in ELF form. `checks.socket-source` is the first
one again with its service in source form: CPython linked into the
kernel, in ring 0, serving on the socket PID 1 opened, across restarts.
It passes. `checks.socket-accept-source` is the second one in source
form: sshd linked into the kernel, one process of it for each
connection. It passes too, with the same thin test (one connection per
boot, over two boots).

After the generator and the kernel helper changed for socket units, all
29 of `checks` were rebuilt on that tree, one at a time, on 2026-12-23,
and all pass, as does `checks.socket-source`. The 21 source-form stock
modules were then rebuilt on it the same way, on 2026-12-23 and 24, each
in the variant it was verified in before (plain, `separatePlugins`, the
fixes overlay, carried Go programs with or without `separatePlugins`, or
`linkedPrograms` for mariadb), and all 21 boot and answer their probe.
The ELF-form corpus and the variants with checks compiled in have not
been rebuilt since that change.

### Seventy more, evaluated only

To see how far "a stock module as nixpkgs ships it" goes beyond the
corpus, `tests/accept/` runs seventy more service modules through the
extractor in source form, each with `enable = true` and whatever options
the module insists on. This is evaluation only: nothing was built and
nothing booted, so it says the module's systemd settings are within what
the generated init carries, and nothing about whether its packages build
in the source-form set or whether the service then works.

- **Accepted as they are (51):** adguardhome, httpd, atd, atftpd, bind,
  bird, blocky, couchdb, cron, dnscrypt-proxy, dovecot, endlessh,
  forgejo, frr, gotify, headscale, i2pd, icecast, influxdb, iperf3, kea,
  loki, miniflux, monit, murmur, nginx, ngircd, ntp, ntfy-sh, openntpd,
  opensmtpd, pgbouncer, postfix, privoxy, rabbitmq, radvd, redis, rspamd, rsyncd, samba, squid,
  sslh, stubby, telegraf, tinyproxy, traefik, transmission, vector,
  victoriametrics, yggdrasil, zabbix-agent. (blocky, dnscrypt-proxy and
  miniflux after two more `serviceConfig` keys were classified:
  `NonBlocking`, `WatchdogSignal`.)
- **Refused by the extractor (0):** rsyncd was refused because its
  disabled socket unit was taken for an active one, and rabbitmq for its
  `epmd.socket`, until socket units were carried (above).
- **Cannot be source form (4):** vaultwarden, zookeeper, collectd and
  jellyfin need a compiler nixpkgs itself takes as a binary (Dart, a JDK,
  .NET).
- **Refused by nixpkgs in this package set (2):** varnish (marked
  insecure) and netdata (marked broken).
- **Not determined (13):** tailscale, static-web-server, smartdns, nfs,
  pdns-recursor, powerdns, mpd, fail2ban and syncthing need a package
  built before they can be evaluated, which was not done; for postgresql
  and keepalived the script does not find which unit to name (PostgreSQL
  has its own check above); nsd and the node
  exporter failed on the test's own configuration.

Whether those results held for the tree as it was before socket units
were added was checked without rebuilding, on 2026-12-23: a Nix derivation names all of its inputs, so
if the derivation the current tree gives for a check is one whose output
is already in the store, that check has passed on exactly these inputs.
That is so for all 27 of `checks`, all 21 ELF-form modules, all 21
source-form modules (each in the variant it was verified in: plain,
`separatePlugins`, `machineCodePrograms`, the two together, the fixes
overlay, or `linkedPrograms` for mariadb), and the redis and PostgreSQL
source tests. The variants with checks compiled in were not looked at.

One answer is a shallow test. It shows the service started with the files,
directories, accounts and privileges it needs; it does not show that every
feature of the service works without what the acknowledged assumptions
leave out (sandboxing, DNS, journald and so on).

Running the corpus is how most of the extractor's gaps were found. What a
stock module relies on beyond its unit's own settings, and what is now
carried for it:

- a unit file shipped by the package (`systemd.packages`), which systemd
  merges with the module's settings; caddy's capabilities and `Type=notify`
  come from there;
- `/etc` entries the module adds, including ones only a config file in the
  store names;
- directories from `systemd.tmpfiles` rules for the service's user, with
  quoted paths, created parents first;
- home directories with `createHome`;
- the `/var/run` link.

### What specialization saves per call

`image.measurements` for the appliance: instructions spent in the handler
of each specialized entry during the snapshot's exercise (boot plus 21
proxied requests), against the same image with every guard forced to miss.
The rows with the most total cost, and a few with the largest change:

| Calls | Generic | Specialized | Change | Entry |
| --- | --- | --- | --- | --- |
| 515 | 3,734 | 3,728 | -0.2% | `newfstatat(AT_FDCWD, _, _, 0)` |
| 142 | 6,851 | 7,013 | +2.4% | `mmap(_, _, _, 0x812, _, _)` |
| 206 | 4,093 | 4,093 | 0.0% | `openat(AT_FDCWD, _, _, _)` |
| 42 | 10,983 | 10,873 | -1.0% | `sendto(_, _, _, _, 0, 0)` (recipe) |
| 42 | 7,975 | 7,883 | -1.1% | `writev(_, _, _)` (recipe) |
| 21 | 1,428 | 1,227 | -14.1% | `readv(_, _, _)` (recipe) |
| 21 | 1,904 | 1,678 | -11.8% | `setsockopt(_, IPPROTO_TCP, TCP_NODELAY, _, 4)` |
| 132 | 294 | 267 | -9.1% | `ioctl(_, TCGETS, _)` |
| 46 | 484 | 436 | -10.0% | `futex(_, FUTEX_WAKE\|PRIVATE, INT_MAX, 0, _, _)` |
| 5 | 14,698 | 10,308 | -29.9% | `mremap(_, _, _, MREMAP_MAYMOVE, _)` |

Weighted by calls, all 77 measured entries together cost 0.4% fewer
instructions specialized than generic. Short handlers that branch on a
constant argument save around a tenth; the handlers where the time goes
(path lookup, memory mapping, the TCP send path) do work that no argument
constant removes, and replacing three indirect calls with direct ones in a
10,000-instruction send path is about 1%. Some entries cost slightly more,
which is the guard. Two caveats: the count is of the handler only, so a
saving here is a larger share of the handler than of the whole call, and
instruction counts under TCG say nothing about indirect-branch
misprediction, which is where devirtualization is supposed to pay.

By the spec's stop rule this is a result against going further along
this path for this workload: the removal of code (level 0) is what shows
up in the image, and per-call specialization does not show up in cost.

## How this maps to the spec

Done:

- M0 in part: a baseline guest and a boot test that compares the image's
  response with the baseline's. No replay harness or performance metrics.
- The configuration extractor and closure schema, over arbitrary NixOS
  modules.
- The call-site extractor, over x86-64 ELF.
- Level 0: Kconfig derived from facts, system calls removed on the strength
  of the closure, an LTO build that drops what they alone used.
- Level 1: the planner, per-call-site kernel entries, call-site rewriting
  (mode A; one table for the image, not one per process).
- Level 2 in part: the snapshot boot, descriptor-kind recipes with guards,
  guard injection.
- The manifest, with the static/acknowledged split enforced by the build.

Beyond the spec's table: the init system is treated as an interpreter and
specialized away, and reads of build-time-constant files are folded into the
programs that make them.

Where this departs from the spec, or stops short:

- **Guards are on the fast path.** The spec puts a descriptor binding's
  guard in the calls that can rebind it (`close`, `dup2`, `fcntl`, `fork`,
  `exec`) and replugs on change. Here a recipe checks the descriptor on
  every call, three pointer comparisons, and there is no replugging. It is
  simpler and needs no per-process state, and it costs what the spec's risk
  table warns about.
- **The firewall is compiled, routes are not.** The firewall is the
  options' rule set as one generated function behind the kernel's
  connection tracking, not a specialization of the route and rule lookup
  on the packet path as the spec describes. The image has one static
  address and a default route, set from the command line.
- **Six recipes.** Each is hand-written against one kernel release and has
  to be kept in step with the function it replaces.
- **Measurements are instruction counts for one workload.** There is no
  replay harness, no cycle counts on real hardware, and none of the spec's
  other workloads (Redis, DNS, compression) has been measured.
- **Function pointers defeat the analysis** except where a model covers
  them (libcap, Go's replayed call). Stripped Go programs that keep system
  call numbers in variables keep every call.
- **Acknowledged assumptions.** Each one is a place where the image differs
  from stock NixOS: sandboxing, cgroup controls, journald,
  stop behaviour, name resolution, locales.
- **Persistent state.** There is no block layer; `StateDirectory` lives in
  memory and is empty at every boot.
- **Projection 2.** The kernel is compiled once and each closure relinks,
  a few minutes on four cores. The LTO link itself is not cached, and
  the offline analysis and recipe instantiation the spec describes are not
  separated from the build.

A note on "single binary". The kernel and the generated init are one LTO unit.
The services are in the same file but as ELF programs in the embedded root
filesystem; they are not part of the LTO link and still cross the system call
boundary, through entries specialized for them. Linking them into the kernel
is the spec's mode B, which it treats as an upper bound to measure and which
needs a libc port and a way to run several programs in one address space.

## Layout

```
appliance/           the example appliance and its hello-world server
nix/module.nix       the NixOS module: options and system.build.nixamura
nix/facts.nix        configuration extractor
nix/default.nix      facts -> analysis -> plan -> residual -> image
nix/nixpkgs-fixes.nix  optional overlay: corrections to nixpkgs for packages that
                     do not build in the source-form set (not the compiler's)
enforce/             the pass behind nixamura.enforce: tests before a program's stores, reads and pointer calls
source/default.nix   the source-form package set: stock nixpkgs, bitcode kept in every output
source/ld.sh         its linker wrapper: links as asked, then once more to bitcode
source/unit.sh       one stock-built file (program or shared library) -> its module and its names
source/project.sh    a closure's files -> one module and one native object for the kernel link
source/runtime.sh    the archive of helper routines the code generator calls by name
default.nix          plain-Nix entry point for the example and tests
flake.nix            optional wrapper around default.nix
nix/baseline-vm.nix  stock NixOS guest used as the baseline
tools/               the build-time tool, in Rust
  src/gen/           generator: closure.c, kernel.config, manifest
  src/callsites.rs   call-site extractor and ELF rewriter
  src/callsites/fold.rs   proof that an open/read/close can be folded
  src/analyze.rs     reachability over the closure
  src/specialize.rs  planner for levels 1 and 2
  src/snapshot.rs    reads a snapshot boot's record
kernel/nixamura/     in-kernel code compiled into every image
  nixamura.h         helpers the generated init calls
  strict.c           what a removed system call does
  seal.c, fixed.c    sealing the store; opens of fixed paths
  trace.c            the snapshot boot's recording; guard injection
  recipes.c          level-2 recipes
  report.c           hit and miss counters
  direct.c, builtin.c   system calls as function calls; starting a linked-in program
userland/start.c     where a linked-in program starts: compiled per program with what the binder found
userland/dl.c        dlopen and dlsym answered from the table made at build time
kernel/patches/      five kernel patches: PID 1 hook, LTO keep list,
                     dispatch of specialized entries, ring 0, linked-in programs
tests/               QEMU boot tests and their closures
```

## Tests

`nix-build -A checks` runs all of these; each boots an image in QEMU.

- `checks.tools`: the Rust tool's unit tests.
- `checks.boot`: the example appliance, built at level 2. Requires three
  responses identical to `tests/expected-response.txt`, which was captured
  from the stock NixOS baseline, and no use of a removed system call.
- `checks.level2`: the same image twice. As built, its counters must show
  calls taking recipes and no entry missing its argument guard. With
  `nixamura.inject=1`, they must show that nothing specialized ran. Twenty
  responses identical to the baseline each time.
- `checks.fixed`: a C program that reads a store file through a path fixed
  at compile time, in a function that reads once (folded into the program)
  and one that reads in a loop (opened in the kernel without a path walk,
  read from bytes carried there). It also asks for a missing file and tries
  to write to and unlink the file; the answers must be an ordinary kernel's.
- `checks.deep`: a C++ program whose `pwrite` length and offset are fixed
  two and three calls above libc's wrapper. Requires the calls to arrive at
  the kernel entries made for exactly those constants, and an exception
  thrown beneath the copied functions to unwind through them.
- `checks.firecracker`: the example appliance built for the Firecracker
  platform, on QEMU's `microvm` machine with ACPI and without. Requires the
  baseline's responses both times.
- `checks.volume`: a service that counts its boots in a file on a disk,
  booted twice with a power cut between, on `pc` and on `microvm`. Requires
  the count to carry over and the mounted directory to have the owner and
  mode the configuration gives it.
- `checks.stop`: a service with a volume, asked to stop by Ctrl-Alt-Del on
  `microvm`'s keyboard controller, with and without ACPI. Requires the
  service's stop message, its unsynced file on the disk at the next boot, a
  clean disk, and the machine ending by itself.
- `checks.secret`: one image started twice with different values on a
  read-only disk made from a directory. Requires the service to answer with
  each value.
- `checks.restart`: a closure whose only service exits after every request.
  Requires three answers from three different pids plus the supervisor's
  restart messages on the console.
- `checks.redis`: the stock redis module. Requires PING, SET and GET to work,
  the unit's `LimitNOFILE` to have reached the process, and readiness to have
  arrived over the notify socket.
- `checks.postgresql`: the stock PostgreSQL module. One root pulls in three
  units; the test queries a database that only exists if the setup oneshot ran
  after the server announced readiness.

- `checks.forking`: a service that daemonizes and then exits after every
  request. Requires the supervisor to follow the daemon, not the process it
  started, and to restart it.
- `checks.firewall`: the example appliance again. A port the firewall allows
  answers; a port it does not allow is silent, and the image's own counters
  show packets dropped.
- `checks.ring0`: the example appliance with `nixamura.ring0`. Requires the
  same answer as the stock baseline.
- `checks.source`: the benchmark program, built by the stock package set
  and linked into the kernel. Requires its entry point in the kernel's
  symbol table, a clean run, and a `getppid` cheap enough that it can only
  have been a direct call.
- `checks.source-enforce`: see "Checks in place of the boundary".
- `checks.source-shell`, `checks.source-tls`, `checks.source-cxx`, `checks.source-python`,
  `checks.appliance-source`: see "Programs in source form".
- `checks.smp`, `checks.smp-source`, `checks.smp-stress`,
  `checks.smp-stress-source`: see "More than one CPU".
- `checks.procs`: a linked-in program that forks and exits under
  `Restart=always`. Requires each process to have its own copy of the
  program's data.

`nix-build -A smoke.<module>` boots one module of the stock-module corpus in
`tests/smoke.nix`. The corpus is not part of `checks` because it takes a few
hours, and it is run one module per invocation: evaluating all 21
configurations in one `nix-build` needs more than 5 GB of memory.
