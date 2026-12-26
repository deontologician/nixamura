# The pipeline: evaluated NixOS configuration -> facts -> residual source ->
# image. Called by nix/module.nix, which exposes the result as
# config.system.build.nixamura.
#
# pkgs builds the image; hostPkgs is the package set of the configuration,
# whose packages go into it. They differ when the configuration uses the
# source-form set (../source).
{
  pkgs,
  hostPkgs ? pkgs,
  lib,
  config,
  options,
}:
let
  factsAttrs = import ./facts.nix {
    inherit lib config options;
    pkgs = hostPkgs;
  };
  sourceForm = hostPkgs.nixamuraSourceForm or false;

  # The long-term kernel release the project is pinned to.
  kernel = pkgs.linux_6_18;
  llvm = pkgs.llvmPackages;
in
rec {
  # The ids this configuration would have to list in nixamura.assume.
  assumptionIds = import ./facts.nix {
    inherit lib config options;
    pkgs = hostPkgs;
    idsOnly = true;
  };

  # Configuration extractor output. Its string context is the closure: every
  # store path the appliance needs is a reference of this file.
  factsPlain = pkgs.writeText "nixamura-facts.json" (builtins.toJSON factsAttrs);

  # With compileScripts, the same facts with each command that is a script
  # replaced by its compiled form, started under the name and with the
  # arguments the interpreter would have had ("@" before a command gives its
  # file first and then the name it is started under).
  facts =
    if !config.nixamura.compileScripts then
      factsPlain
    else if !(sourceForm && (config.nixamura.machineCodePrograms || config.nixamura.linkCompiledScripts)) then
      throw "nixamura: compileScripts needs sourceForm, and machineCodePrograms or linkCompiledScripts"
    else
      pkgs.runCommand "nixamura-facts.json" { nativeBuildInputs = [ pkgs.jq ]; } ''
        jq -c --slurpfile scripts ${scripts}/scripts.json --arg programs ${scriptPrograms} '
          def compiled($service; $key):
            ($key | sub("^ExecStartPre$"; "pre") | sub("^ExecStartPost$"; "post") | sub("^ExecStart$"; "start")) as $kind
            | type as $shape
            | (if $shape == "array" then . else [.] end) as $list
            | [ range(0; $list | length) as $n
                | ([ $scripts[0][] | select(.name == "\($service).\($kind)\($n)") ] | first) as $s
                | if $s == null then $list[$n]
                  else ($list[$n] | capture("^(?<prefix>[-+!:]*)(?<rest>.*)$")) as $c
                    | if ($c.rest | startswith($s.script)) | not then error("\($s.name): the command does not start with \($s.script)")
                      else "\($c.prefix)@\($programs)/\($s.name) \($s.interpreter)\(if $s.argument then " " + $s.argument else "" end) \($c.rest)"
                      end
                  end ]
            | if $shape == "array" then . else .[0] end;
          .services |= map(
            .name as $service
            | .serviceConfig |= with_entries(
                if (.key | test("^ExecStart(Pre|Post)?$")) then .key as $key | .value |= compiled($service; $key) else . end))
        ' ${factsPlain} > $out
      '';

  # The compiled scripts alone, as the image carries them.
  scriptPrograms = pkgs.runCommand "nixamura-script-programs" { } ''
    mkdir $out
    for d in ${scripts}/*/; do
      cp "$d/program" "$out/$(basename "$d")"
    done
  '';

  closureInfo = pkgs.closureInfo { rootPaths = [ facts ]; };
  plainClosure =
    if !config.nixamura.compileScripts then
      closure
    else
      pkgs.runCommand "nixamura-source-closure" { nativeBuildInputs = [ tools ]; } ''
        nixamura source-closure --store-paths ${pkgs.closureInfo { rootPaths = [ factsPlain ]; }}/store-paths --out $out ${libcFlag}
      '';

  # What the image carries. A source-form closure also names store paths of
  # the machine that built the packages (a package that records the compiler
  # it was built with refers to it, and through it to that machine's C
  # library and shell). They are left out, under the acknowledged assumption
  # `build-platform-paths`; `foreign` lists them, each with the file that
  # decided it.
  closure =
    if !sourceForm then
      closureInfo
    else
      pkgs.runCommand "nixamura-source-closure" { nativeBuildInputs = [ tools ]; } ''
        nixamura source-closure --store-paths ${closureInfo}/store-paths --out $out ${libcFlag}
      '';

  # A source-form set on glibc (source/default.nix, libc = "gnu"): the C
  # library is several files, built by GCC as nixpkgs builds it, so it is
  # linked into the image as machine code. Its store paths (glibc and what
  # it refers to, GCC's runtime library) are told apart from the copy of
  # glibc on the machine that compiled the packages.
  gnu = sourceForm && hostPkgs.stdenv.hostPlatform.isGnu;
  hostLibc = hostPkgs.stdenv.cc.libc;
  libcPaths = "${pkgs.closureInfo { rootPaths = [ (lib.getLib hostLibc) ]; }}/store-paths";
  libcFlag = lib.optionalString gnu "--libc ${libcPaths}";
  libcExports = lib.optionalString gnu ''
    export LIBC_PATHS=${libcPaths}
    export LIBC_LINK=${../source/libc-link.S}
    export LIBC_ARCHIVES=$(echo ${hostLibc.static}/lib/libc.a ${hostLibc.static}/lib/libm-*.a ${hostLibc.static}/lib/libmvec.a ${hostLibc.static}/lib/libresolv.a ${hostLibc.static}/lib/libanl.a | tr ' ' ':')
    export LIBC_SHARED=$(echo ${lib.getLib hostLibc}/lib/{libc.so.6,libm.so.6,libmvec.so.1,libresolv.so.2,libanl.so.1,ld-linux-x86-64.so.2} | tr ' ' ':')
  '';

  # A closure from the source-form package set, projected onto the kernel's
  # link (../source/project.sh): each program and shared library once, the
  # dynamic loader's work done at build time, and all of it as one module.
  # A program in the closure that carries no bitcode fails this build.
  # The pass that compiles checks into the projected programs
  # (nixamura.enforce). A crate of its own, so that the tools every other
  # build step uses do not change with it.
  enforceTool = pkgs.rustPlatform.buildRustPackage {
    pname = "nixamura-enforce";
    version = "0.1.0";
    src = lib.fileset.toSource {
      root = ../enforce;
      fileset = lib.fileset.unions [
        ../enforce/Cargo.toml
        ../enforce/Cargo.lock
        ../enforce/src
      ];
    };
    cargoLock.lockFile = ../enforce/Cargo.lock;
  };
  projected =
    if projectedPlain == null || config.nixamura.enforce == [ ] then
      projectedPlain
    else if config.nixamura.separatePlugins || config.nixamura.machineCodePrograms || config.nixamura.linkedPrograms != null then
      throw "nixamura: enforce cannot be combined with separatePlugins, linkedPrograms or machineCodePrograms: their separately compiled and carried code would run unchecked"
    else if gnu then
      throw "nixamura: enforce cannot be combined with sourceLibc = \"gnu\": glibc is machine code there, and the checks cover bitcode only"
    else
      pkgs.runCommand "nixamura-projected-enforced"
        {
          nativeBuildInputs = [
            enforceTool
            llvm.llvm
          ];
        }
        ''
          set -o pipefail
          mkdir $out
          for f in ${projectedPlain}/*; do
            [ "$(basename "$f")" = module.bc ] || cp -r "$f" $out/
          done
          llvm-dis -o - ${projectedPlain}/module.bc | nixamura-enforce ${lib.concatStringsSep " " (lib.unique config.nixamura.enforce)} | llvm-as -o $out/module.bc
        '';
  projectedPlain =
    if !sourceForm then
      null
    else
      pkgs.runCommand "nixamura-projected"
        {
          nativeBuildInputs = [
            tools
            llvm.llvm
            llvm.clang-unwrapped
            llvm.lld
          ];
          MUSL = "${lib.getLib hostPkgs.stdenv.cc.libc}";
          MUSL_INCLUDE = "${lib.getDev hostPkgs.stdenv.cc.libc}/include";
          # compiler-rt is built before the standard environment that adds
          # bitcode exists, so the projection has its own copy with it.
          BUILTINS =
            let
              # (In a native set compiler-rt is the stock one, built by
              # GCC; built here by the set's compiler.)
              stockRt =
                if hostPkgs ? nixamuraStock then
                  hostPkgs.llvmPackages.compiler-rt.override { stdenv = hostPkgs.stdenv; }
                else
                  hostPkgs.llvmPackages.compiler-rt;
              rt = stockRt.overrideAttrs (old: {
                env = (old.env or { }) // {
                  NIX_CFLAGS_COMPILE = toString (old.env.NIX_CFLAGS_COMPILE or "") + " -flto -ffat-lto-objects";
                };
              });
            in
            "${rt}/lib/linux/libclang_rt.builtins-x86_64.a";
          UNIT = ../source/unit.sh;
          START = ../userland/start.c;
          DL = ../userland/dl.c;
          TARGET = hostPkgs.stdenv.hostPlatform.config;
          SYSCALLS = syscallTable;
        }
        ''
          set -o pipefail
          ${libcExports}
          ${lib.optionalString (config.nixamura.allocator != null) "export ALLOCATOR=${config.nixamura.allocator}"}
          export JOBS=$NIX_BUILD_CORES
          ${lib.optionalString config.nixamura.separatePlugins "export SEPARATE=1"}
          ${lib.optionalString config.nixamura.machineCodePrograms "export CARRY=1"}
          ${lib.optionalString (config.nixamura.linkedPrograms != null) "export LINKED=${pkgs.writeText "nixamura-linked-programs" (lib.concatLines config.nixamura.linkedPrograms)}"}
          bash ${../source/project.sh} ${closure}/store-paths $out
        '';

  # The specializer (../mix) and, with it, each unit script of a
  # source-form closure compiled: the interpreter a service command starts,
  # specialized to the script it is given (../source/scripts.sh). The
  # result names every program the script runs with its arguments. It is a
  # build product beside the image, which uses it with
  # nixamura.compileScripts.
  mix = import ./mix.nix { inherit pkgs; };
  scripts =
    if !sourceForm then
      throw "nixamura: scripts are specialized for a source-form closure only (nixamura.sourceForm)"
    else if config.nixamura.compileCommands && !config.nixamura.linkCompiledScripts then
      throw "nixamura: compileCommands needs linkCompiledScripts"
    else if config.nixamura.callCommands && !config.nixamura.compileCommands then
      throw "nixamura: callCommands needs compileCommands"
    else if gnu then
      throw "nixamura: compileScripts is not there yet for a glibc source-form set (nixamura.sourceLibc)"
    else
      pkgs.runCommand "nixamura-scripts"
        {
          # The specialized commands are an output of their own: the
          # image carries them, and not the modules and logs beside them.
          outputs = [ "out" ] ++ lib.optional config.nixamura.compileCommands "commands";
          nativeBuildInputs = [
            mix
            tools
            pkgs.jq
            llvm.llvm
            llvm.lld
          ];
          MUSL = "${lib.getLib hostPkgs.stdenv.cc.libc}";
          BUILTINS = "${hostPkgs.stdenv.cc}/resource-root/lib/linux/libclang_rt.builtins-x86_64.a";
          TARGET = hostPkgs.stdenv.hostPlatform.config;
          # What /dev/console is: the last console= on the command line,
          # which the generator starts with console=ttyS0.
          SERIAL_CONSOLE =
            let
              consoles = [ "console=ttyS0" ] ++ builtins.filter (p: lib.hasPrefix "console=" p) factsAttrs.kernelParams;
            in
            lib.optionalString (lib.any (k: lib.hasPrefix "console=${k}" (lib.last consoles)) [ "ttyS" "hvc" ]) "1";
        }
        ''
          ${lib.optionalString config.nixamura.compileScriptsAnnounce "export MIX_ANNOUNCE=1"}
          ${lib.optionalString config.nixamura.linkCompiledScripts "export LINK_CC=${hostPkgs.stdenv.cc}/bin/${hostPkgs.stdenv.cc.targetPrefix}cc"}
          ${lib.optionalString config.nixamura.compileCommands "export COMMANDS_DIR=$commands"}
          ${lib.optionalString config.nixamura.callCommands "export CALL_COMMANDS=1 EXEC_CALL_C=${../source/exec-call.c}"}
          ${lib.optionalString (!config.nixamura.shareForks) "export COPY_FORKS=1"}
          mix-units ${factsPlain} > commands.json
          bash ${../source/scripts.sh} commands.json ${plainClosure}/store-paths ${generate "nixamura-etc" factsPlain "${plainClosure}/store-paths" null null}/etc $out
        '';

  # Routines that generated code calls by name, one copy for the image
  # (../source/runtime.sh).
  runtime =
    if !sourceForm then
      null
    else
      pkgs.runCommand "nixamura-runtime.a"
        {
          nativeBuildInputs = [
            llvm.llvm
            llvm.clang-unwrapped
          ];
          TARGET = hostPkgs.stdenv.hostPlatform.config;
          # glibc's mathematics picks its routines when a program starts
          # and reports errors through the thread's errno; these routines
          # must keep no state. For a glibc set they are musl's, as the
          # machine that builds the image has it.
          MUSL = if gnu then "${lib.getLib pkgs.musl}" else "${lib.getLib hostPkgs.stdenv.cc.libc}";
          BUILTINS = "${hostPkgs.stdenv.cc}/resource-root/lib/linux/libclang_rt.builtins-x86_64.a";
        }
        ''
          bash ${../source/runtime.sh} $out
        '';

  # The residual source: everything about the image that depends on the
  # closure, generated once at build time.
  residualFor = generate "nixamura-residual" facts "${closure}/store-paths" syscalls;
  residual = image.residual;

  # The build-time tools: generator, call-site analysis, ELF rewriting, cpio
  # packing. One Rust program; its unit tests run as part of its build.
  tools = pkgs.rustPlatform.buildRustPackage {
    pname = "nixamura-tools";
    version = "0.1.0";
    src = lib.fileset.toSource {
      root = ../tools;
      fileset = lib.fileset.unions [
        ../tools/Cargo.toml
        ../tools/Cargo.lock
        ../tools/src
      ];
    };
    cargoLock.lockFile = ../tools/Cargo.lock;
  };

  generate =
    name: factsFile: storePaths: syscallsFile: specialDir:
    pkgs.runCommand name { nativeBuildInputs = [ tools ]; } ''
      nixamura gen \
        --facts ${factsFile} \
        --store-paths ${storePaths} \
        ${lib.optionalString (syscallsFile != null) "--syscalls ${syscallsFile}"} \
        ${lib.optionalString (specialDir != null) "--special ${specialDir}/special.json"} \
        --out $out
    '';

  # Which system calls the closure's programs can make, with the arguments
  # that are constant at each call site.
  #
  # In a source-form closure every program is projected, and the projection
  # reads each program's calls off its module (tools/src/source_syscalls.rs).
  syscalls =
    if sourceForm then
      pkgs.runCommand "nixamura-syscalls.json" { nativeBuildInputs = [ tools ]; } ''
        # Machine code the projection could not read the calls off, and
        # programs carried as executables: the ELF analysis of the closure
        # answers for those files.
        also=
        cut -f1 ${projected}/native-open | cat - ${projected}/carried > objects
        if [ -s objects ]; then
          nixamura analyze \
            --syscalls ${syscallTable} \
            --facts ${facts} \
            --store-paths ${closure}/store-paths \
            --jobs "$NIX_BUILD_CORES" \
            --out elf.json
          also="--also elf.json --objects objects"
        fi
        nixamura source-syscalls image --projected ${projected} --table ${syscallTable} $also --out $out
      ''
    else
      pkgs.runCommand "nixamura-syscalls.json" { nativeBuildInputs = [ tools ]; } ''
        nixamura analyze \
          --syscalls ${syscallTable} \
          --facts ${facts} \
          --store-paths ${closure}/store-paths \
          --jobs "$NIX_BUILD_CORES" \
          --out $out
      '';

  # Level 1: a kernel entry for every kind of call the closure makes with
  # constant arguments, and copies of the closure's programs whose call
  # sites use those entries.
  specialize =
    extra:
    pkgs.runCommand "nixamura-special" { nativeBuildInputs = [ tools ]; } ''
      nixamura specialize --syscalls ${syscalls} --table ${syscallTable} \
        --store-paths ${closure}/store-paths ${extra} --out $out
    '';
  special1 = specialize "";
  image1 = imageFor special1;

  # Level 2 needs facts that exist only once the system runs: what kind of
  # object each call's descriptor names. So the level-1 image is booted
  # here, in an emulator, with recording switched on; it is given time to
  # start its units, then whatever nixamura.snapshot.exercise does to it,
  # and what it recorded is read off its console.
  # The emulated machine that has the platform's devices: QEMU's microvm
  # carries virtio over MMIO as Firecracker does.
  emulated =
    if factsAttrs.platform == "firecracker-x86_64" then
      {
        machine = "microvm";
        net = "virtio-net-device";
        # Without KVM, guest time by instructions executed: on this machine
        # the kernel's clock calibration fails now and then on a busy host
        # and the boot then hangs (see microvmQemu in ../default.nix).
        time = " $([ -w /dev/kvm ] || echo '-icount shift=auto')";
      }
    else
      { machine = "pc"; net = "virtio-net-pci"; time = ""; };
  snap = config.nixamura.snapshot;
  forwards = lib.imap0 (i: port: {
    guest = port;
    host = 21000 + i;
  }) snap.forwardPorts;
  snapshot =
    pkgs.runCommand "nixamura-snapshot.json"
      {
        nativeBuildInputs = [
          tools
          pkgs.qemu_kvm
          pkgs.curl
        ];
      }
      ''
        console=$PWD/console.log
        qemu-system-x86_64 \
          -machine ${emulated.machine},accel=kvm:tcg -cpu max -m 1024${emulated.time} \
          -nodefaults -no-reboot -display none -serial "file:$console" \
          -kernel ${image1}/bzImage \
          -append "loglevel=7 nixamura.snapshot=${toString snap.period}" \
          -netdev "user,id=n0${
            lib.concatMapStrings (f: ",hostfwd=tcp:127.0.0.1:${toString f.host}-:${toString f.guest}") forwards
          }" \
          -device ${emulated.net},netdev=n0 &
        qemu=$!
        trap 'kill $qemu 2>/dev/null || true' EXIT
        blocks() { grep -c 'nixamura-snapshot: end' "$console" || true; }
        wait_blocks() {
          for _ in $(seq 1 600); do
            [ "$(blocks)" -ge "$1" ] && return 0
            kill -0 $qemu 2>/dev/null || { cat "$console"; echo "the snapshot boot ended early" >&2; exit 1; }
            sleep 1
          done
          cat "$console"; echo "the snapshot boot wrote no snapshot" >&2; exit 1
        }
        # The first block means the kernel is up and recording.
        wait_blocks 1
        sleep ${toString snap.settle}
        ${lib.concatMapStrings (f: "export port_${toString f.guest}=${toString f.host}\n") forwards}
        (
          set -e
          ${snap.exercise}
        ) || { cat "$console"; echo "nixamura.snapshot.exercise failed" >&2; exit 1; }
        # A block that began after the exercise ended holds all of it.
        wait_blocks $(( $(blocks) + 2 ))
        kill $qemu; wait $qemu 2>/dev/null || true
        nixamura snapshot --console "$console" --system-map ${image1}/System.map --out $out
      '';
  special2 = specialize "--snapshot ${snapshot} --level1 ${special1}/special.json";

  # What each specialized entry costs, with and without its specialization.
  # The image is booted twice with per-entry accounting on, under an
  # emulator whose clock advances one nanosecond per instruction, and given
  # nixamura.snapshot.exercise each time; the second boot forces every guard
  # to miss, so each entry runs the ordinary handler.
  measurements =
    pkgs.runCommand "nixamura-measurements"
      {
        nativeBuildInputs = [
          tools
          pkgs.qemu_kvm
          pkgs.curl
        ];
      }
      ''
        mkdir -p $out
        ${lib.concatMapStrings (f: "export port_${toString f.guest}=${toString f.host}\n") forwards}
        boot() {
          console=$PWD/$1.log
          qemu-system-x86_64 \
            -machine ${emulated.machine},accel=tcg -cpu max -m 1024 -icount shift=0 \
            -nodefaults -no-reboot -display none -serial "file:$console" \
            -kernel ${image}/bzImage \
            -append "loglevel=7 nixamura.measure=1 nixamura.report=${toString snap.period} $2" \
            -netdev "user,id=n0${
              lib.concatMapStrings (f: ",hostfwd=tcp:127.0.0.1:${toString f.host}-:${toString f.guest}") forwards
            }" \
            -device ${emulated.net},netdev=n0 &
          qemu=$!
          reports() { grep -c 'nixamura: specialized calls:' "$console" || true; }
          wait_reports() {
            for _ in $(seq 1 1800); do
              [ "$(reports)" -ge "$1" ] && return 0
              kill -0 $qemu 2>/dev/null || { cat "$console"; echo "the measuring boot ended early" >&2; exit 1; }
              sleep 1
            done
            cat "$console"; echo "the measuring boot printed no report" >&2; exit 1
          }
          wait_reports 1
          sleep ${toString snap.settle}
          (
            set -e
            ${snap.exercise}
          ) || { cat "$console"; echo "nixamura.snapshot.exercise failed" >&2; exit 1; }
          wait_reports $(( $(reports) + 2 ))
          kill $qemu; wait $qemu 2>/dev/null || true
        }
        boot specialized ""
        boot generic "nixamura.inject=1"
        nixamura measure --specialized specialized.log --generic generic.log \
          --out $out/measurements.json | tee $out/measurements.txt
      '';

  special =
    {
      "0" = null;
      "1" = special1;
      "2" = special2;
    }
    .${toString config.nixamura.level};
  image = imageFor special;

  kernelBuildInputs = [
    pkgs.bc
    pkgs.bison
    pkgs.flex
    pkgs.perl
    pkgs.python3Minimal
    pkgs.elfutils
    pkgs.zstd
    llvm.lld
    llvm.llvm
  ];
  nativeBuildInputs = kernelBuildInputs ++ [ tools ];

  # Target code is compiled by the unwrapped clang: the kernel is
  # freestanding and must not see the wrapper's libc flags. Host tools
  # (objtool, kconfig) use the wrapped compiler.
  makeFlags = [
    "LLVM=1"
    "ARCH=x86_64"
    "CC=${llvm.clang-unwrapped}/bin/clang"
    "KBUILD_BUILD_TIMESTAMP=1970-01-01"
    "KBUILD_BUILD_USER=nixamura"
    "KBUILD_BUILD_HOST=nixamura"
    # No modules, so nothing is exported: an export would keep its symbol
    # alive through the internalizing link.
    "KCFLAGS=-D__DISABLE_EXPORTS"
  ];

  # Build the image. The LTO link keeps only what the assembly objects and
  # the linker script refer to (`nixamura lto-keep`). A name reached only from
  # inline assembly shows up as an undefined symbol; it is added and the link
  # repeated, so the link succeeding is the proof that nothing needed was
  # dropped.
  buildImage = ''
    cat ${../kernel/lto-keep.txt} > .nixamura-seed
    [ -e .nixamura-keep ] || cat .nixamura-seed > .nixamura-keep
    make $makeFlags -j$NIX_BUILD_CORES nixamura_objects
    nixamura lto-keep llvm-nm .nixamura-seed > .nixamura-keep
    linked=
    for round in 1 2 3 4 5 6; do
      if make $makeFlags -j$NIX_BUILD_CORES bzImage 2> "$TMPDIR/link.err"; then
        linked=1
        break
      fi
      { grep -oE 'undefined (hidden |protected )?symbol: [^ ]+' "$TMPDIR/link.err" || true; } \
        | sed 's/.*: //' | sort -u > "$TMPDIR/more"
      if [ ! -s "$TMPDIR/more" ]; then
        cat "$TMPDIR/link.err" >&2
        exit 1
      fi
      echo "link round $round: keeping $(tr '\n' ' ' < "$TMPDIR/more")"
      cat "$TMPDIR/more" >> .nixamura-seed
      nixamura lto-keep llvm-nm .nixamura-seed > .nixamura-keep
    done
    [ -n "$linked" ] || { echo "the LTO link did not converge" >&2; exit 1; }
    grep -v 'section mismatch' "$TMPDIR/link.err" >&2 || true
  '';

  # Put a closure's residual source into a kernel tree and configure it.
  # Every option the generator asked for must survive Kconfig's dependency
  # resolution; a silently dropped option is a build error.
  enterClosure =
    {
      closureC,
      kernelConfig,
      prepare,
    }:
    ''
    ${prepare}
    ${lib.optionalString (closureC != null) "cp ${closureC} kernel/nixamura/closure.c"}
    make $makeFlags KCONFIG_ALLCONFIG=${kernelConfig} allnoconfig
    grep '^CONFIG_' ${kernelConfig} | while read -r want; do
      grep -qxF -- "$want" .config || { echo "kernel config lost: $want" >&2; exit 1; }
    done
    # Kconfig marks an option as changed by touching include/config/<OPTION>,
    # and here it touches all of them. Undo that, and instead remove exactly
    # the objects whose recorded dependencies name an option whose value
    # differs from the tree this started from.
    if [ -e include/config/auto.conf ]; then
      sort include/config/auto.conf > "$TMPDIR/auto.before"
      make $makeFlags syncconfig
      sort include/config/auto.conf > "$TMPDIR/auto.after"
      comm -3 "$TMPDIR/auto.before" "$TMPDIR/auto.after" \
        | sed -n 's/^\t*CONFIG_\([A-Za-z0-9_]*\)=.*/\1/p' | sort -u > "$TMPDIR/changed"
      echo "options that differ from the shared kernel tree: $(tr '\n' ' ' < "$TMPDIR/changed")"
      find include/config -type f ! -name 'auto.conf*' -exec touch -d @1 {} +
      while read -r option; do
        { grep -rlF --include='.*.cmd' "include/config/$option)" . || true; } | while read -r cmd; do
          object="$(dirname "$cmd")/$(basename "$cmd" .cmd | cut -c2-)"
          echo "  stale: $object (reads CONFIG_$option)"
          rm -f "$object"
        done
      done < "$TMPDIR/changed"
    fi
  '';

  # The part of the build that does not depend on the closure: the kernel,
  # compiled once for a platform with an empty closure in place. The whole
  # build tree is kept, so a real closure only recompiles what its own
  # configuration touches and redoes the LTO link.
  # The residual source of a closure with no services: what the shared tree
  # is configured with. Its files are read back at evaluation time, so the
  # tree depends on their content and not on the version of the tool that
  # wrote them; changing the tool does not recompile the kernel.
  emptyResidual =
    generate "nixamura-residual-empty"
      (pkgs.writeText "nixamura-facts-empty.json" (
        builtins.toJSON {
          schema = "nixamura.closure/v2";
          inherit (factsAttrs) platform;
          hostName = "nixamura";
          kernelParams = [ ];
          network = factsAttrs.network // {
            interface = {
              name = "eth0";
              address = "0.0.0.0";
              prefixLength = 0;
            };
            defaultGateway = "0.0.0.0";
          };
          services = [ ];
          assumptions = [ ];
        }
      ))
      (pkgs.writeText "no-store-paths" "")
      null
      null;
  emptyFile =
    name: pkgs.writeText "nixamura-empty-${name}" (builtins.readFile "${emptyResidual}/${name}");

  # The kernel's system calls: number, argument count, name, entry point.
  syscallTable = pkgs.runCommand "nixamura-syscalls.tsv" { nativeBuildInputs = [ tools ]; } ''
    nixamura syscall-table ${kernelTree}/tree > $out
  '';

  kernelTree = llvm.stdenv.mkDerivation {
    pname = "nixamura-kernel-tree";
    inherit (kernel) version src;
    inherit makeFlags;
    nativeBuildInputs = kernelBuildInputs;

    patches = [
      ../kernel/patches/0001-init-hand-PID-1-to-closure-generated-init.patch
      ../kernel/patches/0002-lto-drop-what-the-closure-does-not-reach.patch
      ../kernel/patches/0003-x86-entry-dispatch-call-site-specialized-system-calls.patch
      ../kernel/patches/0004-x86-run-the-closure-s-programs-in-ring-0.patch
      ../kernel/patches/0005-nixamura-programs-linked-into-the-image.patch
      ../kernel/patches/0006-x86-an-image-of-up-to-1-GiB.patch
      ../kernel/patches/0007-objtool-a-jump-it-cannot-follow-is-a-warning.patch
    ];
    hardeningDisable = [ "all" ];
    enableParallelBuilding = true;
    dontStrip = true;
    dontFixup = true;

    # The tree holds none of nixamura's own kernel code, only the place
    # for it: each image compiles kernel/nixamura itself, so changing that
    # code does not recompile the kernel.
    postPatch = ''
      patchShebangs scripts
      mkdir kernel/nixamura
      cp ${../kernel/nixamura/Kconfig} kernel/nixamura/Kconfig
      echo '# nixamura: the image build supplies this directory.' > kernel/nixamura/Makefile
    '';

    configurePhase = ''
      runHook preConfigure
      ${enterClosure {
        closureC = null;
        kernelConfig = emptyFile "kernel.config";
        # Any archive will do: this tree's kernel is never booted.
        prepare = "zstd -q -f -o nixamura.cpio.zst < /dev/null";
      }}
      runHook postConfigure
    '';

    buildPhase = ''
      runHook preBuild
      make $makeFlags -j$NIX_BUILD_CORES nixamura_objects
      runHook postBuild
    '';

    installPhase = ''
      runHook preInstall
      mkdir -p $out
      pwd > $out/build-dir
      cp -a . $out/tree
      runHook postInstall
    '';
  };

  # One link-time-optimized kernel image holding the residual init and the
  # closure's files.
  imageFor = special: let residual = residualFor special; in llvm.stdenv.mkDerivation {
    pname = "nixamura-image";
    inherit (kernel) version;
    inherit nativeBuildInputs makeFlags;

    hardeningDisable = [ "all" ];
    enableParallelBuilding = true;
    dontStrip = true;
    dontFixup = true;
    dontPatch = true;

    # Back at the path the tree was built in, with its timestamps, so make
    # sees everything as up to date except what the closure changes.
    unpackPhase = ''
      runHook preUnpack
      dir=$(cat ${kernelTree}/build-dir)
      mkdir -p "$(dirname "$dir")"
      cp -a ${kernelTree}/tree "$dir"
      chmod -R u+w "$dir"
      cd "$dir"
      runHook postUnpack
    '';

    configurePhase = ''
      runHook preConfigure
      ${enterClosure {
        closureC = "${residual}/closure.c";
        kernelConfig = "${residual}/kernel.config";
        prepare = ''
          cp ${../kernel/nixamura}/* kernel/nixamura/
          chmod u+w kernel/nixamura/*
          # The system call table for this closure: calls its programs cannot
          # make point at the trap in kernel/nixamura/strict.c.
          tbl=arch/x86/entry/syscalls/syscall_64.tbl
          [ -e $tbl.orig ] || cp -p $tbl $tbl.orig
          rm -f $tbl.new && cp $tbl.orig $tbl.new
          nixamura syscall-table --prune ${residual}/syscalls.keep $tbl.new
          cmp -s $tbl.new $tbl || cp $tbl.new $tbl
          # The closure's programs in bitcode form join the link; a stub
          # takes each one's place in the root filesystem.
          nixamura programs ${
            lib.optionalString (projected != null) "--projected ${projected}"
          } --out "$TMPDIR/programs"
          cp "$TMPDIR"/programs/programs.c "$TMPDIR"/programs/programs.mk "$TMPDIR"/programs/sites.h kernel/nixamura/
          rm -f kernel/nixamura/runtime.a
          ${lib.optionalString (runtime != null) "cp ${runtime} kernel/nixamura/runtime.a"}
          find "$TMPDIR/programs" -maxdepth 1 -name '*.o_shipped' -exec cp {} kernel/nixamura/ \;
          nixamura mkcpio ${residual}/initramfs.list nixamura.cpio ${
            lib.optionalString (special != null) "${special}/replace.tsv"
          } "$TMPDIR/programs/replace.tsv"
          zstd -q -f -19 -T"$NIX_BUILD_CORES" nixamura.cpio -o nixamura.cpio.zst
          # An archive that did not make it into the image whole shows up
          # only at boot, as a panic: check that it decompresses to what was
          # packed.
          [ "$(zstd -dc nixamura.cpio.zst | cksum)" = "$(cksum < nixamura.cpio)" ] \
            || { echo "compressed root filesystem does not match" >&2; exit 1; }
          rm nixamura.cpio
          ${lib.optionalString (special != null) "cp ${special}/special.c kernel/nixamura/special.c"}
        '';
      }}
      runHook postConfigure
    '';

    buildPhase = ''
      runHook preBuild
      ${buildImage}
      runHook postBuild
    '';

    installPhase = ''
      runHook preInstall
      mkdir -p $out
      # The link must contain this closure's configuration, not the shared
      # tree's: look for its command line in the image.
      cmdline=$(sed -n 's/^CONFIG_CMDLINE="\(.*\)"$/\1/p' ${residual}/kernel.config)
      grep -qaF -- "$cmdline" vmlinux || { echo "stale object: command line not in vmlinux" >&2; exit 1; }
      # And this closure's root filesystem, whole.
      # (Shell arithmetic: the addresses are too large for awk's numbers.)
      irf() { llvm-nm vmlinux | awk -v want="$1" '$3 == want { print $1 }'; }
      size=$(( 0x$(irf __irf_end) - 0x$(irf __irf_start) ))
      want=$(stat -c %s nixamura.cpio.zst)
      [ "$size" -eq "$want" ] \
        || { echo "root filesystem in vmlinux is $size bytes, expected $want" >&2; exit 1; }
      # The loader tells each program's C library the alignment of the
      # image's thread-local segment (__nxm_tls_align); the two must agree.
      tls_align=$(llvm-readelf -l --wide vmlinux | awk '$1 == "TLS" { print $NF }')
      if [ -n "$tls_align" ] && [ $((tls_align)) -ne $((0x$(irf __nxm_tls_align))) ]; then
        echo "nixamura: the thread-local segment is aligned to $tls_align, and the loader is told 0x$(irf __nxm_tls_align)" >&2
        exit 1
      fi
      # A section the linker script does not name is placed past the end
      # of the image, where nothing of it is loaded.
      end=$(awk '$3 == "_end" { print $1 }' System.map)
      stray=$(llvm-readelf -S --wide vmlinux | awk -v end="$end" '
        /^ *\[ *[0-9]+\]/ { sub(/^ *\[ *[0-9]+\] /, ""); if ($7 ~ /A/ && $3 >= end && $5 != "000000") n[c++] = $1 }
        END { for (i = 0; i < c && i < 5; i++) print n[i] }')
      if [ -n "$stray" ]; then
        echo "nixamura: sections of the closure's programs that the image has no place for:" $stray >&2
        exit 1
      fi
      # And nothing of the programs may lie after the kernel's own data: a
      # common symbol the projection left without a section would.
      late=$(awk 'NR == FNR { if ($3 == "__bss_stop") stop = $1; next } $1 >= stop && $3 ~ /^nxu[0-9]+_/ { print $3 }' System.map System.map | head -5)
      if [ -n "$late" ]; then
        echo "nixamura: data of the closure's programs lies after the kernel's:" $late >&2
        exit 1
      fi
      cp arch/x86/boot/bzImage $out/bzImage
      cp vmlinux System.map $out/
      cp .config $out/kernel.config
      cp ${residual}/manifest.json $out/manifest.json
      cp ${residual}/closure.c $out/closure.c
      cp ${syscalls} $out/syscalls.json
      ${lib.optionalString (special != null) "cp ${special}/special.json ${special}/special.c $out/"}
      # What specialization bought, for the report.
      {
        echo "system calls kept: $(grep -c . ${residual}/syscalls.keep) (the word all counts as 1 and means every call)"
        echo "kernel functions: $(llvm-nm vmlinux | grep -c ' [tT] ')"
        llvm-size vmlinux
      } > $out/size.txt
      cat $out/size.txt
      runHook postInstall
    '';

    passthru = {
      inherit residual kernel kernelTree syscallTable syscalls special tools;
    } // lib.optionalAttrs (special != null) { inherit measurements; } // lib.optionalAttrs (config.nixamura.level >= 2) { inherit snapshot image1; };
  };

  # Boot the image in QEMU. The guest's port 80 is forwarded to
  # 127.0.0.1:$NIXAMURA_PORT (default 8080).
  run = pkgs.writeShellScriptBin "nixamura-run" ''
    exec ${pkgs.qemu_kvm}/bin/qemu-system-x86_64 \
      -machine ${emulated.machine},accel=kvm:tcg -cpu max -m ''${NIXAMURA_MEM:-1024}${emulated.time} \
      -nodefaults -no-reboot -display none -serial stdio \
      -kernel ${image}/bzImage \
      -netdev user,id=n0,hostfwd=tcp:127.0.0.1:''${NIXAMURA_PORT:-8080}-:80 \
      -device ${emulated.net},netdev=n0 \
      "$@"
  '';

  # What a Firecracker host needs besides the image: the VM's shape, as the
  # configuration fixes it. The image is the kernel; there is no root drive.
  # Each volume is a drive in the order the guest names them (/dev/vda,
  # /dev/vdb, ...), and its file on the host is the launcher's to say.
  firecrackerSpec = {
    kernel = "${image}/vmlinux";
    vcpus = config.nixamura.cpus;
    volumes = map (v: {
      inherit (v) device mountPoint;
      readOnly = lib.elem "MS_RDONLY" v.flags;
    }) (lib.sort (a: b: a.device < b.device) factsAttrs.volumes);
    interface = factsAttrs.network.interface.name;
  };

  # Start the image under Firecracker. SIGTERM or SIGINT to the launcher
  # asks the guest to stop through Firecracker's API socket.
  #   NIXAMURA_API_SOCK where to put that socket (default: a temporary name)
  #   NIXAMURA_ADDRESS  the guest's IPv4 address at this start, with
  #   NIXAMURA_GATEWAY  and NIXAMURA_NETMASK (default 255.255.255.0); without
  #                     them the address is the configuration's
  #   NIXAMURA_BOOT_ARGS further kernel parameters
  #   NIXAMURA_TAP      host tap device for the guest's interface (default tap0)
  #   NIXAMURA_MEM      MiB of memory (default 1024)
  #   NIXAMURA_DISK_vda file or block device behind /dev/vda, one per volume
  #   NIXAMURA_DIR_vda  or a directory to make that disk from at this start
  #                     (for a read-only volume of values known only then)
  # Extra arguments go to firecracker.
  runFirecracker =
    assert lib.assertMsg (factsAttrs.platform == "firecracker-x86_64")
      "nixamura: runFirecracker needs nixamura.platform = \"firecracker-x86_64\"";
    pkgs.writeShellScriptBin "nixamura-firecracker" ''
      set -eu
      conf=$(mktemp)
      made=
      trap 'rm -f "$conf" "''${sock:-}" $made' EXIT
      drives=
      ${lib.concatMapStrings (v: let id = lib.removePrefix "/dev/" v.device; in ''
        if [ -n "''${NIXAMURA_DIR_${id}:-}" ]; then
          # A directory given for this start: make the disk from it.
          path=$(mktemp)
          made="$made $path"
          truncate -s $(( $(du -sk "$NIXAMURA_DIR_${id}" | cut -f1) * 2 + 1024 ))K "$path"
          ${pkgs.e2fsprogs}/bin/mke2fs -q -F -t ext4 -O ^has_journal -d "$NIXAMURA_DIR_${id}" "$path"
        else
          path=''${NIXAMURA_DISK_${id}:?set NIXAMURA_DISK_${id} to the file behind ${v.device} (${v.mountPoint}), or NIXAMURA_DIR_${id} to a directory to make it from}
        fi
        drives="$drives''${drives:+,}{\"drive_id\":\"${id}\",\"path_on_host\":\"$path\",\"is_root_device\":false,\"is_read_only\":${lib.boolToString v.readOnly}}"
      '') firecrackerSpec.volumes}
      # Given no parameters Firecracker adds its own, which turn the serial
      # port off; the image carries the ones it needs, so always give some.
      # A later ip= replaces the address the image was built with.
      args="console=ttyS0''${NIXAMURA_ADDRESS:+ ip=$NIXAMURA_ADDRESS::''${NIXAMURA_GATEWAY:-}:''${NIXAMURA_NETMASK:-255.255.255.0}::${firecrackerSpec.interface}:off}''${NIXAMURA_BOOT_ARGS:+ $NIXAMURA_BOOT_ARGS}"
      cat > "$conf" <<EOF
      {
        "boot-source": { "kernel_image_path": "${firecrackerSpec.kernel}", "boot_args": "$args" },
        "drives": [$drives],
        "network-interfaces": [ { "iface_id": "${firecrackerSpec.interface}", "host_dev_name": "''${NIXAMURA_TAP:-tap0}" } ],
        "machine-config": { "vcpu_count": ${toString firecrackerSpec.vcpus}, "mem_size_mib": ''${NIXAMURA_MEM:-1024} }
      }
      EOF
      sock=''${NIXAMURA_API_SOCK:-$(mktemp -u).sock}
      ''${FIRECRACKER:-firecracker} --api-sock "$sock" --config-file "$conf" "$@" &
      vm=$!
      # Asked to stop, ask the guest: Ctrl-Alt-Del, which the image answers
      # by stopping its units, writing its disks out and resetting.
      stop() {
        ${pkgs.curl}/bin/curl -sS --unix-socket "$sock" -X PUT http://localhost/actions \
          -H 'Content-Type: application/json' -d '{"action_type":"SendCtrlAltDel"}' > /dev/null \
          || kill "$vm"
      }
      trap stop TERM INT
      status=0
      wait "$vm" || status=$?
      while kill -0 "$vm" 2> /dev/null; do
        status=0
        wait "$vm" || status=$?
      done
      exit "$status"
    '';
}
