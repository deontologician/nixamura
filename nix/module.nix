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

    sourceLibc = lib.mkOption {
      type = lib.types.enum [
        "musl"
        "gnu"
      ];
      default = "musl";
      description = ''
        The C library of the source-form package set. "musl" is nixpkgs'
        musl-and-clang set, in which the C library is compiled to bitcode
        like everything else. "gnu" is nixpkgs' ordinary package set with
        its compiler and linker replaced, for packages that do not build
        against musl or in a cross set: programs and libraries carry
        bitcode as before, but glibc is built by GCC, as nixpkgs builds
        it, and is linked into the image as machine code. Its system calls
        stay `syscall` instructions, so they are not specialized by call
        site and kernel code is not inlined into them. The tools packages
        are built with (perl, python, cmake) are compiled by this set as
        well.
      '';
    };

    compileScripts = lib.mkOption {
      type = lib.types.bool;
      default = false;
      description = ''
        Compile every service command that is a script.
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
        Keep the programs the projection cannot take as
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

    stockPackages = lib.mkOption {
      type = lib.types.listOf lib.types.str;
      default = [ ];
      example = [ "kea" ];
      description = ''
        Packages, by their name in nixpkgs, that are taken as nixpkgs
        builds them and not compiled by the source-form set's compiler.
        For a package that compiler does not build (kea against this
        boost, a package with `-Werror` and a warning only clang has).
        Their programs carry no bitcode, so nothing of them is linked
        into the kernel: they and the shared objects they load are files
        of the image, as under `machineCodePrograms`, which has to be set
        as well. With `sourceLibc = "gnu"` only, where nixpkgs' own set
        has the same C library as the image.
      '';
    };

    separatePlugins = lib.mkOption {
      type = lib.types.bool;
      default = false;
      description = ''
        Compile the files that programs reach only through
        dlopen on their own, to machine code, and give the kernel's link
        only what some program starts with. Calls into the kernel from the
        separately compiled files are function calls and not inlined
        handlers. For closures whose programs and plugins together are
        more than the build machine can link with the kernel at once; the
        link of a closure that carries all of systemd needs more than
        15 GB of memory without this.
      '';
    };

    lateBinding = lib.mkOption {
      type = lib.types.bool;
      default = false;
      description = ''
        A file of the closure is in the image once for each way its
        names are bound: where one program has a getenv of its own and
        another uses the C library's, every library both use is there
        twice, each bound for its program. In a closure of many programs
        that multiplies (FRR's 514 files come to 5,482 copies). With this
        set, a name that binds differently from program to program (to
        another file, or to another copy of the same file) is bound when
        a process starts instead: a function is called through a
        pointer, an object lives in one place, and each program's start
        code fills them in from the definition that program's files
        find. Files then differ only where a name cannot be bound that
        way. The calls of those names are no longer direct, and the
        kernel's link cannot inline them. Two files may be given
        different pointers for one function, so its address can differ
        between them even in a program where it is the same function.
      '';
    };

    linkedPrograms = lib.mkOption {
      type = lib.types.nullOr (lib.types.listOf lib.types.str);
      default = null;
      example = lib.literalExpression ''[ "''${config.services.mysql.package}/bin/mariadbd" ]'';
      description = ''
        The programs, by path, whose code is linked into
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
        Checks compiled into the programs, in place of
        what the hardware boundary enforced before ring 0 gave it up.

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

    allocator = lib.mkOption {
      type = lib.types.nullOr lib.types.path;
      default =
        if config.nixamura.sourceLibc == "musl" then
          "${pkgs.mimalloc}/lib/libmimalloc.so"
        else
          null;
      defaultText = lib.literalExpression ''"''${pkgs.mimalloc}/lib/libmimalloc.so" on musl'';
      description = ''
        A shared library, built by the same package set,
        whose malloc, free and the rest replace the C library's in every
        program of the image, as if it were preloaded. musl's allocator is
        slow under threads; the default is mimalloc. `null` keeps the C
        library's.
      '';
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
  # Applied in every stage of the set; only the last knows the stock set.
  config.nixpkgs.overlays = lib.optional (config.nixamura.stockPackages != [ ]) (
    final: prev:
    if !config.nixamura.machineCodePrograms || config.nixamura.sourceLibc != "gnu" then
      throw "nixamura: stockPackages needs machineCodePrograms and sourceLibc = \"gnu\": a package nixpkgs built is machine code for nixpkgs' own C library"
    else if prev ? nixamuraStock then
      lib.genAttrs config.nixamura.stockPackages (name: prev.nixamuraStock.${name})
    else
      { }
  );

  config.nixpkgs.pkgs =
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
      }
    );

  # Like system.build.vm or system.build.toplevel: another way to realise
  # this configuration. Attributes: facts, residual, image, run.
  #
  # The configuration's own package set decides what goes into the image: the
  # source-form set (../source), which may be a cross set. What builds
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
