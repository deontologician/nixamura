# The nixamura NixOS module. This is the project's interface: import it into
# any NixOS configuration, name the appliance's services, and build
# config.system.build.nixamura.image.
{
  config,
  options,
  lib,
  pkgs,
  modulesPath,
  ...
}:
{
  options.nixamura = {
    services = lib.mkOption {
      type = lib.types.listOf lib.types.str;
      example = [
        "hello"
        "nginx"
      ];
      description = ''
        The systemd services that make up the appliance. These are "the
        program". Every other unit in the NixOS system is treated as part of
        the init system being specialized away, and is listed in the image
        manifest as not carried.
      '';
    };

    assume = lib.mkOption {
      type = lib.types.listOf lib.types.str;
      default = [ ];
      example = [
        "services"
        "service/nginx/sandboxing"
      ];
      description = ''
        Assumptions the author vouches for. The image may rely on a fact only
        if it is derived from the configuration, protected by a guard, or
        listed here by id. The build fails and prints every unacknowledged
        assumption, and also fails for ids that no longer apply.
      '';
    };

    etc = lib.mkOption {
      type = lib.types.listOf lib.types.str;
      default = [ ];
      example = [
        "ssl/certs/ca-certificates.crt"
        "services"
      ];
      description = ''
        Names under `environment.etc` to carry into the image, as the symlinks
        NixOS would create. Everything else under /etc is not carried, which
        is what the `system-options` assumption states.
      '';
    };

    sourceForm = lib.mkOption {
      type = lib.types.bool;
      default = false;
      description = ''
        Build the configuration with the source-form package set
        (../source): nixpkgs compiled from source by clang against musl,
        every program carrying the LLVM bitcode of its link. Each program of
        the closure is then merged with its libraries and compiled into the
        kernel image; a program without bitcode fails the build. Needs
        `ring0`.
      '';
    };

    sourceLibc = lib.mkOption {
      type = lib.types.enum [
        "musl"
        "gnu"
      ];
      default = "musl";
      description = ''
        The C library of the source-form package set. "musl" is nixpkgs'
        musl-and-clang set, in which the C library is compiled to bitcode
        like everything else. "gnu" is nixpkgs' glibc-and-clang set, for
        packages that do not build against musl: programs and libraries
        carry bitcode as before, but glibc is built by GCC, as nixpkgs
        builds it, and is linked into the image as machine code. Its system
        calls stay `syscall` instructions, so they are not specialized by
        call site and kernel code is not inlined into them.
      '';
    };

    compileScripts = lib.mkOption {
      type = lib.types.bool;
      default = false;
      description = ''
        With sourceForm: compile every service command that is a script.
        The script's interpreter (the closure's own, from the bitcode of
        its package build) is specialized to the script and to what the
        image's init gives the command: its arguments, environment, user,
        working directory and descriptors. What is left has the script's
        parsing, expansion and command lookup done, and goes straight to
        the programs the script runs. The image starts that in place of
        the interpreter. Each fact the result relies on is checked when it
        runs, and where one does not hold it goes on as the interpreter
        would have. A script that cannot be followed to its end fails the
        build.

        The compiled script is a statically linked program: it needs
        `machineCodePrograms`.
      '';
    };

    linkCompiledScripts = lib.mkOption {
      type = lib.types.bool;
      default = false;
      description = ''
        With compileScripts: a compiled script is built as a program of the
        source-form package set and linked into the kernel with the
        closure's other programs. Without it the compiled script is a
        statically linked program the image carries as machine code,
        which needs machineCodePrograms.
      '';
    };

    compileCommands = lib.mkOption {
      type = lib.types.bool;
      default = false;
      description = ''
        With linkCompiledScripts: each program a compiled script starts
        with a file, arguments and environment known when the image is
        built is specialized to them as well, and the script starts that
        form of it. The specialized program checks that it was started
        as expected and is the program as written where it was not. A
        program the specializer does not get through is started as
        before.
      '';
    };

    callCommands = lib.mkOption {
      type = lib.types.bool;
      default = false;
      description = ''
        With compileCommands: a specialized command is also made a part of
        the compiled script that starts it, and the script enters it in
        its own process (after its fork, where it would have called
        execve) with the changes execve makes to a process done by hand:
        close-on-exec descriptors closed, caught signals back to their
        defaults, a new stack with the arguments, environment and
        auxiliary vector. The memory of the script stays mapped and the
        process keeps its name. A command that was not specialized is
        started as a file as before.
      '';
    };

    shareForks = lib.mkOption {
      type = lib.types.bool;
      default = true;
      description = ''
        With compileScripts: where a compiled script forks a child that
        only starts a program, and itself only waits for that child, the
        fork is made with vfork. The child is a process of its own in
        the script's memory, so no address space is copied; what the
        child's side of the script changes there before the program
        starts is put back when the script goes on. With callCommands
        a specialized command is entered in that shared memory too,
        where the script can put back all the command changes in it.
        A fork that does not fit is made as before. False: every fork
        copies.
      '';
    };

    compileScriptsAnnounce = lib.mkOption {
      type = lib.types.bool;
      default = false;
      description = ''
        With compileScripts, for tests: a compiled script writes a line to
        its standard error where it leaves the compiled path and goes on
        as the interpreter.
      '';
    };

    machineCodePrograms = lib.mkOption {
      type = lib.types.bool;
      default = false;
      description = ''
        With sourceForm: keep the programs the projection cannot take as
        ordinary executables in the image, where without this they fail the
        build. Those are programs without bitcode: what a compiler other
        than the package set's C and C++ compiler produced (Go, Rust
        without LLVM bitcode, hand-written assembly) and statically linked
        programs. They run in ring 0 as machine code that the kernel loads,
        make system calls through the system-call instruction, and nothing
        of the kernel is inlined into them. Stated by the assumption
        `machine-code-programs`.
      '';
    };

    separatePlugins = lib.mkOption {
      type = lib.types.bool;
      default = false;
      description = ''
        With sourceForm: compile the files that programs reach only through
        dlopen on their own, to machine code, and give the kernel's link
        only what some program starts with. Calls into the kernel from the
        separately compiled files are function calls and not inlined
        handlers. For closures whose programs and plugins together are
        more than the build machine can link with the kernel at once; the
        link of a closure that carries all of systemd needs more than
        15 GB of memory without this.
      '';
    };

    linkedPrograms = lib.mkOption {
      type = lib.types.nullOr (lib.types.listOf lib.types.str);
      default = null;
      example = lib.literalExpression ''[ "''${config.services.mysql.package}/bin/mariadbd" ]'';
      description = ''
        With sourceForm: the programs, by path, whose code is linked into
        the kernel. Every other program of the closure, and every shared
        object the listed ones do not start with, is still compiled from
        its source form, but apart, to machine code that calls into the
        kernel by function call. All of it runs the same way; the list
        says where the kernel's link spends its memory. With a list, the
        programs are never held in one module, so the image keeps every
        system call. For closures with more programs than the build
        machine can merge at once (mariadb's 270). A path that is not a
        program of the closure fails the build.
      '';
    };

    enforce = lib.mkOption {
      type = lib.types.listOf (
        lib.types.enum [
          "stores"
          "loads"
          "calls"
        ]
      );
      default = [ ];
      description = ''
        With sourceForm: checks compiled into the programs, in place of
        what the hardware boundary enforced before `ring0` gave it up.

        `stores`: before every instruction of a program's bitcode that
        writes memory through a pointer, a test that all of the write lies
        in the lower half of the address space or in the image's range of
        program data; a write anywhere else stops the program with an
        invalid instruction (SIGILL).

        `loads`: the same before every instruction that reads memory
        through a pointer, where a read may also be of the programs' own
        code and constants and of the initial values of their thread-local
        variables.

        `calls`: before every call through a pointer, a test that the
        target is in the image's range of program code.

        Inline assembly and code that was machine code when the package
        was built are not checked, and neither are returns and jumps: this
        stops a stray pointer in C or C++, not code that sets out to get
        around it. It cannot be combined with
        `separatePlugins` or `machineCodePrograms`, whose separately
        compiled and carried code would run unchecked.
      '';
    };

    sourceNative = lib.mkOption {
      type = lib.types.bool;
      default = false;
      description = ''
        With `sourceLibc = "gnu"`: build the source-form package set as a
        native one, nixpkgs' ordinary package set with its compiler and
        linker replaced, where the default is nixpkgs' LLVM cross set. A
        cross set has no plain `cc`, `gcc` or `ar`, and package definitions
        take their cross-compilation paths in it, which nixpkgs builds
        less often than the native ones; packages that stop on either
        build here. The price is that the tools packages are built with
        (perl, python, cmake) are compiled by this set as well.
      '';
    };

    allocator = lib.mkOption {
      type = lib.types.nullOr lib.types.path;
      default =
        if config.nixamura.sourceForm && config.nixamura.sourceLibc == "musl" then
          "${pkgs.mimalloc}/lib/libmimalloc.so"
        else
          null;
      defaultText = lib.literalExpression ''"''${pkgs.mimalloc}/lib/libmimalloc.so" with sourceForm'';
      description = ''
        With `sourceForm`: a shared library, built by the same package set,
        whose malloc, free and the rest replace the C library's in every
        program of the image, as if it were preloaded. musl's allocator is
        slow under threads; the default is mimalloc. `null` keeps the C
        library's.
      '';
    };

    ring0 = lib.mkOption {
      type = lib.types.bool;
      default = false;
      description = ''
        Run the services in ring 0, on the kernel's own segments. A system
        call is then a transfer inside one privilege level: no GS swap, no
        speculation barriers, and the return is a jump. The hardware no
        longer keeps a service from reading or writing kernel memory, so
        what the kernel enforces holds only against a service that goes
        through its entry points. The `ring0` assumption states this and
        must be acknowledged.
      '';
    };

    level = lib.mkOption {
      type = lib.types.enum [
        0
        1
        2
      ];
      default = 1;
      description = ''
        How far the kernel is specialized to the closure's programs.

        0: system calls the programs cannot make are removed, with the kernel
        code only they reached.

        1: also, every kind of call the programs make with constant arguments
        gets its own kernel entry with the constants folded in, and the
        programs' call sites are rewritten to use it. Each entry checks its
        constants and falls back to the ordinary handler.

        2: also, the level-1 image is booted once in an emulator during the
        build and records what kind of object each call's descriptor names
        (see nixamura.snapshot). Calls seen on a kind the kernel has a
        recipe for try that recipe first: the same work with the lookups
        through operation tables replaced by direct calls. Each recipe
        checks the descriptor it is given and falls back to the ordinary
        handler.
      '';
    };

    snapshot = {
      settle = lib.mkOption {
        type = lib.types.ints.unsigned;
        default = 20;
        description = "Seconds the snapshot boot is left alone before the exercise runs.";
      };
      period = lib.mkOption {
        type = lib.types.ints.positive;
        default = 10;
        description = "Seconds between the records the snapshot boot writes to its console.";
      };
      forwardPorts = lib.mkOption {
        type = lib.types.listOf lib.types.port;
        default = [ ];
        description = ''
          Guest TCP ports the exercise can reach. Port N is forwarded from a
          port on 127.0.0.1 whose number the exercise finds in $port_N.
        '';
      };
      exercise = lib.mkOption {
        type = lib.types.lines;
        default = "";
        example = "curl -fsS --retry 60 --retry-delay 1 --retry-all-errors http://127.0.0.1:$port_80/";
        description = ''
          Shell commands run on the build machine against the snapshot boot,
          with curl on PATH. A call site is specialized at level 2 only if
          the snapshot saw it run, so this should make the services do their
          ordinary work. It decides what is specialized, never whether the
          image is correct: every recipe checks what it is given.
        '';
      };
    };

    cpus = lib.mkOption {
      type = lib.types.ints.between 1 64;
      default = 1;
      description = ''
        How many CPUs the image is built for. With 1 the kernel has no
        multiprocessor support at all; a larger number is the most it will
        bring up.
      '';
    };

    platform = lib.mkOption {
      type = lib.types.enum [
        "qemu-x86_64"
        "firecracker-x86_64"
      ];
      default = "qemu-x86_64";
      description = ''
        The machine the image runs on. It fixes the device set: for
        qemu-x86_64, one virtio-net PCI device and a 16550 serial console;
        for firecracker-x86_64, virtio devices over MMIO (found through
        ACPI, or named on the command line), the same serial console, the
        KVM clock and the keyboard controller Firecracker uses to ask the
        guest to stop. QEMU's `microvm` machine has that device set too.
      '';
    };
  };

  # Source only. Nothing in the image may be a prebuilt binary, so the package
  # set refuses packages that are not built from source. The exception is
  # compilers that bootstrap themselves from an earlier binary of their own:
  # those are build tools, and the generator refuses to put one in an image.
  config.nixpkgs.config = {
    allowNonSource = false;
    allowNonSourcePredicate =
      pkg:
      lib.hasSuffix "-bootstrap" (pkg.name or "")
      || builtins.elem (lib.getName pkg) [
        "cargo-bootstrap"
        "rustc-bootstrap"
        "rustc-bootstrap-wrapper"
        "ghc-binary"
      ];
  };

  # NixOS takes `nixpkgs.pkgs` through `appendOverlays`, which for an empty
  # list returns nixpkgs' inner package set, without the splicing that the
  # set `import nixpkgs` returns has. In a cross set that makes a module's
  # `nativeBuildInputs = [ pkgs.makeWrapper ]` fail to evaluate (the knot
  # module's wrappers do this). Keep the spliced set through that call.
  config.nixpkgs.pkgs = lib.mkIf config.nixamura.sourceForm (
    let
      keep =
        p:
        p
        // {
          appendOverlays = overlays: if overlays == [ ] then keep p else keep (p.appendOverlays overlays);
        };
    in
    keep (
      import ../source {
        nixpkgs = modulesPath + "/../..";
        inherit (config.nixpkgs) config;
        libc = config.nixamura.sourceLibc;
        native = config.nixamura.sourceNative;
      }
    )
  );

  # Like system.build.vm or system.build.toplevel: another way to realise
  # this configuration. Attributes: facts, residual, image, run.
  #
  # The configuration's own package set decides what goes into the image; it
  # may be the source-form set (../source), which is a cross set. What builds
  # the image (kernel toolchain, tools, QEMU) always comes from the native
  # set behind it.
  config.system.build.nixamura = import ./default.nix {
    inherit lib config options;
    # (A native source-form set is its own build set; nixpkgs' stock one
    # is kept beside it.)
    pkgs = pkgs.nixamuraStock or pkgs.pkgsBuildBuild;
    hostPkgs = pkgs;
  };
}
