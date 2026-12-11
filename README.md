# nixamura

Futamura projections for the Linux kernel: specialize the kernel to one fixed
NixOS closure, then build the compiler that does the same for any closure. The
project spec is the document "Futamura projections for the Linux kernel:
project spec".

This repository holds a compiler from NixOS modules to single bootable images,
and tests that boot those images in QEMU. It started as one hand-picked
appliance; the same pipeline now takes stock NixOS service modules as they
ship in nixpkgs.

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
   │  gen/nixamura_gen.py      generator
   ▼
residual source                closure.c, kernel.config, initramfs.list, manifest.json
   │  nix/default.nix          Linux 6.18 + one patch, clang, full LTO
   ▼
bzImage                        one file: kernel + residual init + the closure
```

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
`kernel/nixamura/nixamura.h` holds the inline helpers the generated code calls,
and `kernel/patches/` holds the one kernel patch (a hook in `kernel_init()`).

**Kernel configuration.** The generator emits a Kconfig fragment applied on top
of `allnoconfig`. Each option carries the fact that requires it, and the build
fails if Kconfig drops any of them. Hardware is specialized: one virtio-net
device, a serial console, no block layer, modules, ACPI or SMP. The system call
surface is not: since the services are arbitrary programs, every optional
system call group is enabled, and the manifest says so.

**One image.** The closure's files are packed into a cpio archive
(`gen/mkcpio.py`) and linked into the kernel as its root filesystem, and the
kernel is built with clang and full LTO. The output is a single `bzImage` that
QEMU boots directly.

**Manifest.** `manifest.json` lists every assumption the image relies on. Those
derived from the configuration are `static`. The rest are `acknowledged`: true
only because the author said so in `nixamura.assume`. They are the debts
against the spec's soundness rule (derived, or guarded with a fallback), and
the list is complete because the build refuses anything not on it.

## What a module may use

Compiled into the image:

| Area | Supported |
| --- | --- |
| Service types | `simple`, `exec`, `idle`, `notify`, `notify-reload`, `oneshot`; `forking` when `Restart=no` |
| Commands | `ExecStartPre`, `ExecStart`, `ExecStartPost`, and what NixOS generates from `script`, `preStart`, `postStart`; `-` and `+` prefixes; `%` specifiers; `$VAR` and `${VAR}` set by the unit |
| Dependencies | `Wants`, `Requires`, `After`, `Before`, `wantedBy`, `requiredBy`, through targets; a failed `Requires` dependency that is also ordered `After` stops its dependents |
| Restart | `no`, `always`, `on-failure`, `on-success`, `on-abnormal`, `on-abort`; `RestartSec`, `SuccessExitStatus`, `RestartPreventExitStatus` |
| Identity | `User`, `Group`, `SupplementaryGroups`, `users.users.*.extraGroups`, `DynamicUser`, capabilities, `NoNewPrivileges`, `UMask` |
| Environment | `Environment`, `EnvironmentFile` (store paths), the unit `path`, `WorkingDirectory` |
| Resources | every `Limit*`, `Nice`, `OOMScoreAdjust` |
| Files | `Runtime`/`State`/`Cache`/`Logs`/`ConfigurationDirectory`, `SetCredential`, `LoadCredential` from the store, `/bin/sh`, `/usr/bin/env`, and the `environment.etc` entries named in `nixamura.etc` |
| Conditions | `ConditionPathExists`, `ConditionPathIsDirectory`, `ConditionFileNotEmpty` |

Accepted only when acknowledged in `nixamura.assume`, because the image does
not enforce them: sandboxing (`Protect*`, `Private*`, `SystemCallFilter` and
so on), cgroup resource controls, stop and timeout settings, reload hooks,
start rate limits, and the system-wide items the error message lists
(journald, the firewall, locales, DNS, the rest of `/etc`).

Refused with an error naming the setting: anything else. Known cases are
`Type=dbus`, `Type=forking` with a restart policy, socket, timer and path
activation, `BindsTo=`, `OnFailure=`, `RootDirectory=` and bind mounts, and
credentials or environment files read from outside the store.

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
nix-build -A checks         # generator tests plus four QEMU boot tests
```

The flake equivalents are `nix build path:.#image`, `nix flake check path:.`
and so on. The `path:` prefix is needed because this repository uses SHA-256
object ids, which Nix 2.34 cannot read through its git fetcher.

Building the image takes about five minutes from scratch on four cores.

## Results

Measured in QEMU 10.1 with software emulation (TCG, no KVM), one vCPU and
1024 MB. Everything runs Linux 6.18.37.

The example appliance against the same configuration booted as stock NixOS:

| | Stock NixOS | nixamura image |
| --- | --- | --- |
| Time from QEMU start to first HTTP 200 | 102 s | 11 s |
| Kernel text (`_stext` to `_etext`) | 17.1 MB, plus 133 MiB of modules on disk | 8.5 MB |
| Store paths needed to boot | 591 (1.2 GiB) | 92 (226 MB), inside the image |
| Files to boot | kernel, initrd, root filesystem | one 83 MB `bzImage` |
| HTTP response | reference | byte-identical, `Date` header aside |

The stock modules, which have no baseline measurement yet:

| Image | Units | Closure | `bzImage` | First answer | Acknowledged assumptions |
| --- | --- | --- | --- | --- | --- |
| redis | 1 | 88 paths, 205 MB | 76 MB | 6 s | 6 |
| PostgreSQL | 2 and a target | 96 paths, 266 MB | 100 MB | 15 s | 10 |

Some cautions about these numbers.

- TCG magnifies the boot-time gap: under KVM both numbers shrink and the ratio
  will differ. The baseline figure is also a first boot, which includes
  one-time activation work.
- The images grew when the compiler became general. The first slice carried
  26 store paths (94 MB) in a 36 MB image with 7.0 MB of kernel text. Carrying
  each unit's default `PATH` as NixOS defines it brings in coreutils,
  findutils, grep, sed and the systemd package, and `/bin/sh` brings in bash.
  That is faithful to what the unit would see under systemd, and most of it is
  dead weight for a given service. Nothing prunes it yet.
- "Byte-identical" covers one request path of one appliance. It is a smoke
  test, not the spec's differential replay harness.

## Stock modules

"Compiles" below means the extractor and generator accept the module as
nixpkgs ships it, with a minimal `enable = true` configuration and its
assumptions acknowledged. Only the ones marked booted have been run.

- **Booted in QEMU and exercised by a test:** nginx, redis, PostgreSQL.
- **Compiles, not booted:** openssh, caddy, haproxy, lighttpd, memcached,
  unbound, coredns, knot, chrony, mosquitto, nats, etcd, minio, mariadb,
  prometheus, grafana, gitea, ntfy-sh.
- **Refused:** dnsmasq (`Type=dbus`), vsftpd (`Type=forking` with
  `Restart=always`), tor (`RootDirectory=` and bind mounts).

A module that compiles can still fail at run time for a reason the
acknowledged assumptions cover, for example a program that needs DNS or a
file under `/etc` that was not listed in `nixamura.etc`. That is what
acknowledging the assumption means, and it is the main gap between "compiles"
and "works".

## How this maps to the spec

Done:

- M0 in part: a baseline guest and a boot test that compares the image's
  response with the baseline's. No replay harness or performance metrics yet.
- The configuration extractor and closure schema v2, over arbitrary NixOS
  modules.
- Level 0 in part: hardware-side Kconfig derived from facts, and an LTO build.
- The manifest, with the static/acknowledged split enforced by the build.
- Mode A: services stay ordinary ring-3 processes behind the system call
  boundary.

One thing here goes beyond the spec's table: the init system itself is treated
as an interpreter and specialized away. The spec lists the unit graph as a
static fact; this is what folding it looks like.

Not done, in rough order:

- **Call-site extractor.** Nothing removes system calls or optional kernel
  subsystems on the strength of the closure. Generality made this worse in
  the short term: the first slice used a hand-picked list of system call
  groups, and that list is now simply everything.
- **Discharging the acknowledged assumptions.** Each one is a place where the
  image differs from stock NixOS: sandboxing, cgroup controls, the firewall,
  journald, stop behaviour, name resolution, locales.
- **Levels 1 and 2**, guards, replugging, and the differential replay harness.
- **Persistent state.** There is no block layer; `StateDirectory` lives in
  memory and is empty at every boot.
- **Projection 2.** Every closure change rebuilds the kernel from scratch.
  Splitting the build so the kernel is compiled to bitcode once and each
  closure only pays for generation and the LTO link is the natural next step
  in that direction.

A note on "single binary". The kernel and the generated init are one LTO unit.
The services are in the same file but as ELF programs in the embedded root
filesystem; they are not part of the LTO link and still cross the system call
boundary. Linking them into the kernel is the spec's mode B, which it treats as
an upper bound to measure and which needs a libc port and a way to run several
programs in one address space.

## Layout

```
appliance/           the example appliance and its hello-world server
nix/module.nix       the NixOS module: options and system.build.nixamura
nix/facts.nix        configuration extractor
nix/default.nix      facts -> residual -> image -> run script
default.nix          plain-Nix entry point for the example and tests
flake.nix            optional wrapper around default.nix
nix/baseline-vm.nix  stock NixOS guest used as the baseline
gen/nixamura_gen.py  generator
gen/mkcpio.py        packs the image's root filesystem
kernel/nixamura/     in-kernel helpers, Kconfig and Makefile for closure.c
kernel/patches/      the kernel patch
tests/               generator unit tests and four QEMU boot tests
```

## Tests

- `checks.generator`: unit tests for the generator's parsing and ordering.
- `checks.boot`: boots the example appliance in QEMU and requires three
  responses identical to `tests/expected-response.txt`, which was captured
  from the stock NixOS baseline.
- `checks.restart`: boots a closure (`tests/restart.nix`) whose only service
  exits after every request, and requires three answers from three different
  pids plus the supervisor's restart messages on the console.
- `checks.redis`: the stock redis module. Requires PING, SET and GET to work,
  the unit's `LimitNOFILE` to have reached the process, and readiness to have
  arrived over the notify socket.
- `checks.postgresql`: the stock PostgreSQL module. One root pulls in three
  units; the test queries a database that only exists if the setup oneshot ran
  after the server announced readiness.
