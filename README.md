# nixamura

Futamura projections for the Linux kernel: specialize the kernel to one fixed
NixOS closure, then build the compiler that does the same for any closure. The
project spec is the document "Futamura projections for the Linux kernel:
project spec".

This repository holds the first vertical slice: a small NixOS appliance, the
pipeline that turns it into a single bootable image, and tests that boot that
image in QEMU and compare it against stock NixOS.

## The appliance

`appliance/configuration.nix` is an ordinary NixOS module: nginx on port 80 as a reverse
proxy in front of a Python hello-world server on `127.0.0.1:8000`. The only
nixamura-specific line names the services that make up the appliance:

```nix
nixamura.services = [ "hello" "nginx" ];
```

## What the pipeline does

```
NixOS configuration
   │  nix/facts.nix            configuration extractor (pure Nix evaluation)
   ▼
facts.json                     services, users, directories, network, platform
   │  gen/nixamura_gen.py      generator
   ▼
residual source                closure.c, kernel.config, initramfs.list, manifest.json
   │  nix/default.nix          Linux 6.18 + one patch, clang, full LTO
   ▼
bzImage                        one file: kernel + residual init + the closure
```

**Facts.** The extractor reads the evaluated NixOS module tree and writes down
what is static: each service's command line, user and group ids, restart
policy, runtime/log/cache directories, capabilities, start order, and the
machine's address and gateway. It is strict: a unit setting the generator does
not understand is an evaluation error. Settings that are understood but not
carried (sandboxing, for instance) are recorded so they reach the manifest.

**Residual init.** The generator plays the part of systemd once, at build
time, and emits `closure.c`: straight-line C in which ordering, users,
directories and restart policy are already resolved. It is compiled as a
built-in kernel object. PID 1 never leaves the kernel: it starts each service
with `kernel_execve()` and supervises them from a wait loop. There is no init
binary, no unit parser and no shell in the boot path. `kernel/nixamura/nixamura.h`
holds the inline helpers the generated code calls, and
`kernel/patches/` holds the one kernel patch (a hook in `kernel_init()`).

**Kernel configuration.** The generator emits a Kconfig fragment applied on top
of `allnoconfig`. Each option carries the fact that requires it, and the build
fails if Kconfig drops any of them. The result has one virtio-net device, a
serial console, IPv4/IPv6, tmpfs, and no block layer, modules, ACPI or SMP.

**One image.** The closure's files (26 store paths, about 94 MB) are linked
into the kernel as its initial root filesystem, and the kernel is built with
clang and full LTO. The output is a single `bzImage` that QEMU boots directly.

**Manifest.** `manifest.json` lists every assumption the image relies on. Those
derived from the closure are marked `static`. Those that are merely declared
true of this appliance are marked `asserted`; they do not yet meet the spec's
soundness rule (derived, or guarded with a fallback) and are listed so each can
be discharged.

## Using it

The input language is NixOS modules. The interface is one module,
`nix/module.nix`: import it into a NixOS configuration, set
`nixamura.services`, and the specialized image appears next to the usual
build products:

```nix
{
  imports = [ /path/to/nixamura/nix/module.nix ];
  nixamura.services = [ "hello" "nginx" ];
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
nix-build -A checks         # generator tests plus two QEMU boot tests
```

The flake equivalents are `nix build path:.#image`, `nix flake check path:.`
and so on. The `path:` prefix is needed because this repository uses SHA-256
object ids, which Nix 2.34 cannot read through its git fetcher.

Building the image takes about five minutes from scratch on four cores.

## Results

Measured in QEMU 10.1 with software emulation (TCG, no KVM), one vCPU, 512 MB
for the image and 1024 MB for the baseline. Both run Linux 6.18.37.

| | Stock NixOS | nixamura image |
| --- | --- | --- |
| Time from QEMU start to first HTTP 200 | 102 s | 12 s |
| Kernel text (`_stext` to `_etext`) | 17.1 MB, plus 133 MiB of modules on disk | 7.0 MB |
| Store paths needed to boot | 591 (1.2 GiB) | 26 (94 MB), inside the image |
| Files to boot | kernel, initrd, root filesystem | one 36 MB `bzImage` |
| HTTP response | reference | byte-identical, `Date` header aside |

Two cautions about the boot time. TCG magnifies the gap: under KVM both
numbers shrink and the ratio will differ. And the baseline figure is a first
boot, which includes one-time activation work.

## How this maps to the spec

Done:

- M0 in part: a baseline guest and a boot test that compares the image's
  response with the baseline's. No replay harness or performance metrics yet.
- The configuration extractor and closure schema v1.
- Level 0 in part: a Kconfig derived from facts and an LTO build.
- The manifest, with the static/asserted split.
- Mode A: services stay ordinary ring-3 processes behind the system call
  boundary.

One thing here goes beyond the spec's table: the init system itself is treated
as an interpreter and specialized away. The spec lists the unit graph as a
static fact; this is what folding it looks like.

Not done, in rough order:

- **Call-site extractor.** The optional system call groups in the kernel
  config (futex, epoll, AIO and so on) are a curated list, flagged as such in
  the manifest. Nothing removes individual system calls yet.
- **Levels 1 and 2**, guards, replugging, and the differential replay harness.
- **Firewall.** The NixOS firewall is not carried. Open ports are the same, but
  a closed port answers with a reset where the baseline drops the packet.
- **Sandboxing.** systemd hardening settings on a unit are recorded and not
  enforced.
- **Projection 2.** Every closure change rebuilds the kernel from scratch.
  Splitting the build so the kernel is compiled to bitcode once and each
  closure only pays for generation and the LTO link is the natural next step
  in that direction.

A note on "single binary". The kernel and the generated init are one LTO unit.
nginx and Python are in the same file but as ELF programs in the embedded root
filesystem; they are not part of the LTO link and still cross the system call
boundary. Linking them into the kernel is the spec's mode B, which it treats as
an upper bound to measure and which needs a libc port and a way to run two
programs in one address space.

## Layout

```
appliance/           the NixOS appliance and its hello-world server
nix/module.nix       the NixOS module: options and system.build.nixamura
nix/facts.nix        configuration extractor
nix/default.nix      facts -> residual -> image -> run script
default.nix          plain-Nix entry point for the example and tests
flake.nix            optional wrapper around default.nix
nix/baseline-vm.nix  stock NixOS guest used as the baseline
gen/nixamura_gen.py  generator
kernel/nixamura/     in-kernel helpers, Kconfig and Makefile for closure.c
kernel/patches/      the kernel patch
tests/               generator unit tests, QEMU boot test, restart test
```

## Tests

- `checks.generator`: unit tests for the generator's parsing and ordering.
- `checks.boot`: boots the appliance image in QEMU and requires three
  responses identical to `tests/expected-response.txt`, which was captured
  from the stock NixOS baseline.
- `checks.restart`: boots a second closure (`tests/restart.nix`) whose only
  service exits after every request, and requires three answers from three
  different pids plus the supervisor's restart messages on the console.
