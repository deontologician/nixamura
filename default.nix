# Plain-Nix entry point; no flakes needed.
#
#   nix-build -A image              the appliance as one bootable image
#   nix-build -A run                script that boots it in QEMU
#   nix-build -A residual           the generated source
#   nix-build -A baseline-vm        the appliance as stock NixOS
#   nix-build -A checks             generator tests and QEMU boot tests
#
# The interface for your own system is the NixOS module ./nix/module.nix; this
# file only applies it to the example appliance and the tests. nixpkgs
# defaults to the revision pinned in flake.lock.
{
  nixpkgs ?
    let
      lock = (builtins.fromJSON (builtins.readFile ./flake.lock)).nodes.nixpkgs.locked;
    in
    builtins.fetchTarball {
      inherit (lock) url;
      sha256 = lock.narHash;
    },
  system ? "x86_64-linux",
}:
let
  pkgs = import nixpkgs { inherit system; };
  evalNixos =
    modules:
    import "${nixpkgs}/nixos/lib/eval-config.nix" {
      inherit system;
      modules = [ ./nix/module.nix ] ++ modules;
    };

  # The example appliance, and the same configuration as an ordinary NixOS
  # system (the unspecialized form), set up to boot as a QEMU guest: the
  # baseline.
  appliance = evalNixos [ ./appliance/configuration.nix ];
  baseline = import "${nixpkgs}/nixos/lib/eval-config.nix" {
    inherit system;
    modules = [
      ./appliance/configuration.nix
      ./nix/baseline-vm.nix
    ];
  };
  nixamura = appliance.config.system.build.nixamura;
  # The appliance on two CPUs.
  smpSource =
    (evalNixos [
      ./appliance/configuration.nix
      { nixamura.cpus = 2; }
    ]).config.system.build.nixamura;
  # The appliance for Firecracker's device set: virtio over MMIO.
  firecracker =
    (evalNixos [
      ./appliance/configuration.nix
      { nixamura.platform = "firecracker-x86_64"; }
    ]).config.system.build.nixamura;
  restartTest = (evalNixos [ ./tests/restart.nix ]).config.system.build.nixamura;
  socketSource = (evalNixos [ ./tests/socket-source.nix ]).config.system.build.nixamura;
  # sshd linked into the kernel, one process of it for each connection; the
  # assumptions it needs are acknowledged as the smoke corpus does.
  socketAcceptSource =
    let
      needed =
        (evalNixos [
          ./tests/socket-accept.nix
          inSourceForm
        ]).config.system.build.nixamura.assumptionIds;
    in
    (evalNixos [
      ./tests/socket-accept.nix
      inSourceForm
      { nixamura.assume = needed; }
    ]).config.system.build.nixamura;
  volumeTest = (evalNixos [ ./tests/volume.nix ]).config.system.build.nixamura;
  stopTest = (evalNixos [ ./tests/stop.nix ]).config.system.build.nixamura;
  secretTest = (evalNixos [ ./tests/secret.nix ]).config.system.build.nixamura;
  volumeFirecracker =
    (evalNixos [
      ./tests/volume.nix
      { nixamura.platform = "firecracker-x86_64"; }
    ]).config.system.build.nixamura;
  forkingTest = (evalNixos [ ./tests/forking.nix ]).config.system.build.nixamura;
  sealedTest = (evalNixos [ ./tests/sealed.nix ]).config.system.build.nixamura;
  benchSource = (evalNixos [ ./tests/bench-source.nix ]).config.system.build.nixamura;
  procsTest = (evalNixos [ ./tests/procs.nix ]).config.system.build.nixamura;
  sourceShell = (evalNixos [ ./tests/source-shell.nix ]).config.system.build.nixamura;
  # The same in the glibc set.
  sourceShellGnu = (evalNixos [ ./tests/source-shell-gnu.nix ]).config.system.build.nixamura;
  sourceShellLate = (evalNixos [ ./tests/source-shell.nix { nixamura.lateBinding = true; } ]).config.system.build.nixamura;
  sourceTls = (evalNixos [ ./tests/source-tls.nix ]).config.system.build.nixamura;
  # A linked-in program with store checks compiled in (nixamura.enforce).
  sourceEnforce = (evalNixos [ ./tests/source-enforce.nix ]).config.system.build.nixamura;
  # A program that races its own threads, forks and signals on four CPUs.
  sourceStress = (evalNixos [ ./tests/source-stress.nix ]).config.system.build.nixamura;
  sourceCxx = (evalNixos [ ./tests/source-cxx.nix ]).config.system.build.nixamura;
  sourcePython = (evalNixos [ ./tests/source-python.nix ]).config.system.build.nixamura;
  sourceAlloc = (evalNixos [ ./tests/source-alloc.nix ]).config.system.build.nixamura;
  # The two benchmarks with store checks compiled in, to see what the
  # checks cost.
  benchSourceEnforced =
    (evalNixos [
      ./tests/bench-source.nix
      { nixamura.enforce = [ "stores" ]; }
    ]).config.system.build.nixamura;
  sourceAllocEnforced =
    (evalNixos [
      ./tests/source-alloc.nix
      { nixamura.enforce = [ "stores" ]; }
    ]).config.system.build.nixamura;
  # And with every check.
  benchSourceChecked =
    (evalNixos [
      ./tests/bench-source.nix
      {
        nixamura.enforce = [
          "stores"
          "loads"
          "calls"
        ];
      }
    ]).config.system.build.nixamura;
  sourceAllocChecked =
    (evalNixos [
      ./tests/source-alloc.nix
      {
        nixamura.enforce = [
          "stores"
          "loads"
          "calls"
        ];
      }
    ]).config.system.build.nixamura;
  sourceAllocLibc =
    (evalNixos [
      ./tests/source-alloc.nix
      { nixamura.allocator = null; }
    ]).config.system.build.nixamura;
  # For stock modules with large closures: the files only dlopen reaches
  # compiled apart from the kernel's link, and the assumptions every image
  # needs.
  inSourceForm =
    {
      nixamura.separatePlugins = true;
      nixamura.assume = [
        "ring0"
        "build-platform-paths"
        "dlopen-order"
      ];
    };
  # Corrections to nixpkgs for packages that do not build in the source-form
  # set (nix/nixpkgs-fixes.nix). Not part of the compiler: a
  # configuration adds the overlay as these tests do.
  withFixes = {
    nixpkgs.overlays = [ (import ./nix/nixpkgs-fixes.nix) ];
  };
  redisSource =
    (evalNixos [
      ./tests/redis.nix
      inSourceForm
      withFixes
    ]).config.system.build.nixamura;
  postgresqlSource =
    (evalNixos [
      ./tests/postgresql.nix
      inSourceForm
      withFixes
    ]).config.system.build.nixamura;
  # The same two in the glibc set, with the packages as nixpkgs has them.
  onGlibc = {
    nixamura.sourceLibc = "gnu";
    nixamura.separatePlugins = true;
  };
  redisSourceGnu =
    (evalNixos [
      ./tests/redis.nix
      inSourceForm
      onGlibc
    ]).config.system.build.nixamura;
  postgresqlSourceGnu =
    (evalNixos [
      ./tests/postgresql.nix
      inSourceForm
      onGlibc
    ]).config.system.build.nixamura;
  # With its JIT, which is LLVM, from source: the fixes overlay gives the
  # server LLVM's library compiled in the set. Bound late, and LLVM (some
  # 270 MB of bitcode) in the image once.
  postgresqlSourceJit =
    (evalNixos [
      ./tests/postgresql.nix
      inSourceForm
      onGlibc
      withFixes
      {
        services.postgresql.enableJIT = true;
        nixamura.lateBinding = true;
        # The server names glibc's `locale` (initdb runs `locale -a`).
        # glibc's programs are machine code, as the library is in this
        # set: they are files of the image.
        nixamura.machineCodePrograms = true;
        nixamura.assume = [ "machine-code-programs" ];
      }
    ]).config.system.build.nixamura;
  # With its JIT, which is LLVM: nixpkgs' own build of the server, carried.
  postgresqlStockJit =
    (evalNixos [
      ./tests/postgresql.nix
      {
        nixamura.sourceLibc = "gnu";
        nixamura.machineCodePrograms = true;
        nixamura.stockPackages = [
          "postgresql"
          "postgresql_17"
        ];
        nixamura.assume = [
          "ring0"
          "build-platform-paths"
          "machine-code-programs"
          "dlopen-order"
        ];
        services.postgresql.enableJIT = true;
      }
    ]).config.system.build.nixamura;

  # Stock modules for the smoke corpus. Each is evaluated twice: once to
  # learn which assumptions it needs, then with all of them acknowledged.
  smokeBase = {
    networking.useDHCP = false;
    networking.usePredictableInterfaceNames = false;
    networking.interfaces.eth0.ipv4.addresses = [
      {
        address = "10.0.2.15";
        prefixLength = 24;
      }
    ];
    networking.defaultGateway = "10.0.2.2";
    networking.firewall.enable = false;
    boot.consoleLogLevel = 7;
    boot.loader.grub.enable = false;
    fileSystems."/".device = "none";
    system.stateVersion = "25.11";
  };
  smokeCorpus = import ./tests/smoke.nix;
  smoke-source = smokeWith [ ];
  # And with each unit script compiled (nixamura.compileScripts). A compiled
  # script says on the console when it leaves the compiled path.
  smoke-source-compiled = smokeWith [
    {
      nixamura.compileScripts = true;
      nixamura.compileScriptsAnnounce = true;
      nixamura.machineCodePrograms = true;
    }
  ];
  # The same for closures too large to link whole on a small machine.
  smoke-source-compiled-separate = smokeWith [
    {
      nixamura.separatePlugins = true;
      nixamura.compileScripts = true;
      nixamura.compileScriptsAnnounce = true;
      nixamura.machineCodePrograms = true;
    }
  ];
  # With the compiled scripts linked into the kernel like the closure's
  # other programs (nixamura.linkCompiledScripts).
  smoke-source-linked-scripts = smokeWith [
    {
      nixamura.separatePlugins = true;
      nixamura.compileScripts = true;
      nixamura.compileScriptsAnnounce = true;
      nixamura.linkCompiledScripts = true;
    }
  ];
  # And with the programs those scripts start specialized to how they are
  # started (nixamura.compileCommands).
  smoke-source-compiled-commands = smokeWith [
    {
      nixamura.separatePlugins = true;
      nixamura.compileScripts = true;
      nixamura.compileScriptsAnnounce = true;
      nixamura.linkCompiledScripts = true;
      nixamura.compileCommands = true;
    }
  ];
  # And with those programs entered as calls in the script's own process
  # (nixamura.callCommands).
  smoke-source-called-commands = smokeWith [
    {
      nixamura.separatePlugins = true;
      nixamura.compileScripts = true;
      nixamura.compileScriptsAnnounce = true;
      nixamura.linkCompiledScripts = true;
      nixamura.compileCommands = true;
      nixamura.callCommands = true;
    }
  ];
  # And with store checks compiled into every program (nixamura.enforce).
  smoke-source-enforced = smokeWith [
    {
      nixamura.enforce = [ "stores" ];
    }
  ];
  # And with read and call checks as well.
  smoke-source-checked = smokeWith [
    {
      nixamura.enforce = [
        "stores"
        "loads"
        "calls"
      ];
    }
  ];
  # And with the files only dlopen reaches compiled apart from the kernel's
  # link, for closures too large to link whole on a small machine.
  smoke-source-separate = smokeWith [
    {
      nixamura.separatePlugins = true;
    }
  ];
  # And in the source-form set on glibc (nixamura.sourceLibc), for the
  # modules whose packages do not build against musl: no corrections to
  # nixpkgs here.
  smoke-source-gnu = smokeWith [
    {
      nixamura.sourceLibc = "gnu";
      nixamura.separatePlugins = true;
    }
  ];
  # And with the corrections to nixpkgs, for the modules whose packages do
  # not build in the source-form set without them (vsftpd, mariadb).
  smoke-source-fixed = smokeWith [
    {
      nixamura.separatePlugins = true;
    }
    withFixes
  ];
  # The glibc set with the corrections, for what stops there in a package
  # and not in the set (kea, in boost's is_signed).
  smoke-source-gnu-fixed = smokeWith [
    {
      nixamura.sourceLibc = "gnu";
      nixamura.separatePlugins = true;
    }
    withFixes
  ];
  # And with only the server linked into the kernel, for a closure whose
  # programs are more than the build machine can merge at once (mariadb).
  # The corpus says which programs those are (`linked`).
  linkedOnly =
    {
      smoke,
      config,
      pkgs,
      ...
    }:
    {
      nixamura.linkedPrograms = smoke.linked { inherit config pkgs; };
    };
  smoke-source-linked = smokeWith [
    withFixes
    linkedOnly
  ];
  # The same on glibc, where the packages need no corrections.
  smoke-source-gnu-linked = smokeWith [
    { nixamura.sourceLibc = "gnu"; }
    linkedOnly
  ];
  # A package the set's compiler does not build, as nixpkgs builds it.
  # The corpus says which packages those are (`stock`).
  smoke-source-gnu-stock = smokeWith [
    (
      { smoke, ... }:
      {
        nixamura.sourceLibc = "gnu";
        nixamura.separatePlugins = true;
        nixamura.machineCodePrograms = true;
        nixamura.stockPackages = smoke.stock;
      }
    )
  ];
  # And with the programs that have no bitcode (Go's, static ones) kept as
  # ordinary executables next to the linked-in ones.
  smoke-source-carried = smokeWith [
    {
      nixamura.machineCodePrograms = true;
    }
  ];
  smoke-source-carried-separate = smokeWith [
    {
      nixamura.machineCodePrograms = true;
      nixamura.separatePlugins = true;
    }
  ];
  smokeWith = extra: builtins.mapAttrs (
    name: spec:
    let
      modules = [
        smokeBase
        spec.module
        {
          networking.hostName = "smoke-${name}";
          nixamura.services = spec.roots or [ name ];
          _module.args.smoke = spec;
        }
      ] ++ extra;
      needed = (evalNixos modules).config.system.build.nixamura.assumptionIds;
      built =
        (evalNixos (modules ++ [ { nixamura.assume = needed; } ])).config.system.build.nixamura;
    in
    pkgs.runCommand "nixamura-smoke-${name}"
      {
        nativeBuildInputs = [
          pkgs.qemu_kvm
          built.tools
        ];
        passthru = built;
      }
      ''
        ${pkgs.lib.optionalString (spec ? memory) "export MEMORY=${toString spec.memory}"}
        bash ${./tests/smoke-test.sh} ${name} ${built.image}/bzImage ${toString spec.port} \
          ${if spec.udp or false then "udp" else "tcp"} '${spec.probe}' | tee $out
      ''
  ) smokeCorpus;

  # QEMU for the machine that stands in for Firecracker. Without KVM, guest
  # time goes by instructions executed, not by the host's clock. Otherwise
  # a busy host makes the kernel's calibration of its clock against the
  # emulated timer fail now and then (about one boot in six while a build
  # ran beside it), and on this machine the kernel then waits in
  # calibrate_delay for a tick that never comes. With KVM the clock's rate
  # comes from the hypervisor and none of this happens.
  microvmQemu = pkgs.writeShellScript "qemu-microvm" ''
    if [ -w /dev/kvm ]; then
      exec qemu-system-x86_64 "$@"
    else
      exec qemu-system-x86_64 -icount shift=auto "$@"
    fi
  '';

  qemuTest =
    name: script: args:
    pkgs.runCommand "nixamura-${name}-test"
      {
        nativeBuildInputs = [
          pkgs.qemu_kvm
          pkgs.curl
        ];
      }
      ''
        bash ${script} ${args} | tee $out
      '';
in
{
  inherit appliance baseline;
  stop-image = stopTest.image;
  secret-image = secretTest.image;
  secret-run = secretTest.runFirecracker;
  firecracker-image = firecracker.image;
  volume-image = volumeTest.image;
  volume-firecracker-image = volumeFirecracker.image;
  firecracker-run = firecracker.runFirecracker;
  volume-firecracker-run = volumeFirecracker.runFirecracker;
  smp-source-image = smpSource.image;
  bench-source-image = benchSource.image;
  benchSourceHost = (evalNixos [ ./tests/bench-source.nix ]).pkgs;
  bench-source-projected = benchSource.projected;
  procs-image = procsTest.image;
  source-shell-image = sourceShell.image;
  source-shell-gnu-image = sourceShellGnu.image;
  source-shell-gnu-projected = sourceShellGnu.projected;
  source-tls-image = sourceTls.image;
  source-enforce-image = sourceEnforce.image;
  source-stress-image = sourceStress.image;
  source-cxx-image = sourceCxx.image;
  source-python-image = sourcePython.image;
  appliance-source-image = nixamura.image;
  source-python-projected = sourcePython.projected;
  source-alloc-image = sourceAlloc.image;
  bench-source-enforced-image = benchSourceEnforced.image;
  source-alloc-enforced-image = sourceAllocEnforced.image;
  bench-source-checked-image = benchSourceChecked.image;
  source-alloc-checked-image = sourceAllocChecked.image;
  source-alloc-libc-image = sourceAllocLibc.image;
  inherit (nixamura)
    facts
    residual
    image
    run
    ;
  baseline-vm = baseline.config.system.build.vm;
  restart-test-image = restartTest.image;
  socket-source-image = socketSource.image;
  inherit
    smoke-source
    smoke-source-compiled
    smoke-source-compiled-separate
    smoke-source-linked-scripts
    smoke-source-compiled-commands
    smoke-source-called-commands
    smoke-source-enforced
    smoke-source-checked
    smoke-source-separate
    smoke-source-fixed
    smoke-source-gnu
    smoke-source-linked
    smoke-source-gnu-linked
    smoke-source-gnu-stock
    smoke-source-gnu-fixed
    smoke-source-carried
    smoke-source-carried-separate
    ;
  sealed-test = sealedTest;
  # Not among the checks until they pass.
  source-tests = {
    redis = pkgs.runCommand "nixamura-redis-source-test" {
      nativeBuildInputs = [
        pkgs.qemu_kvm
        pkgs.redis
      ];
    } "bash ${./tests/redis-test.sh} ${redisSource.image}/bzImage | tee $out";
    postgresql = pkgs.runCommand "nixamura-postgresql-source-test" {
      nativeBuildInputs = [
        pkgs.qemu_kvm
        pkgs.postgresql
      ];
    } "bash ${./tests/postgresql-test.sh} ${postgresqlSource.image}/bzImage | tee $out";
  };
  source-tests-gnu = {
    redis = pkgs.runCommand "nixamura-redis-source-gnu-test" {
      nativeBuildInputs = [
        pkgs.qemu_kvm
        pkgs.redis
      ];
    }
      # (On glibc redis is linked against systemd's library, and all of
      # systemd's programs come into the closure with it: a 210 MB image,
      # more than a 1 GB machine can unpack.)
      "MEM=4096 bash ${./tests/redis-test.sh} ${redisSourceGnu.image}/bzImage | tee $out";
    postgresql = pkgs.runCommand "nixamura-postgresql-source-gnu-test" {
      nativeBuildInputs = [
        pkgs.qemu_kvm
        pkgs.postgresql
      ];
    } "bash ${./tests/postgresql-test.sh} ${postgresqlSourceGnu.image}/bzImage | tee $out";
    postgresql-jit-source = pkgs.runCommand "nixamura-postgresql-source-jit-test" {
      nativeBuildInputs = [
        pkgs.qemu_kvm
        pkgs.postgresql
      ];
    } "JIT=1 MEMORY=8192 bash ${./tests/postgresql-test.sh} ${postgresqlSourceJit.image}/bzImage | tee $out";
    postgresql-jit = pkgs.runCommand "nixamura-postgresql-stock-jit-test" {
      nativeBuildInputs = [
        pkgs.qemu_kvm
        pkgs.postgresql
      ];
    }
      # (LLVM comes into the image as machine code: some 200 MB, which a
      # 2 GB machine cannot unpack. Its console stays empty.)
      "JIT=1 MEMORY=4096 bash ${./tests/postgresql-test.sh} ${postgresqlStockJit.image}/bzImage | tee $out";
  };

  checks = {
    # A benchmark of cheap system calls, with every program in its closure
    # built by the stock package definitions and projected from the bitcode
    # they carry.
    source = qemuTest "source" ./tests/builtin-test.sh "${benchSource.image}";
    # Stock bash and coreutils, linked into the kernel, run a script.
    source-shell = qemuTest "source-shell" ./tests/source-shell-test.sh "${sourceShell.image}";
    source-shell-gnu = qemuTest "source-shell-gnu" ./tests/source-shell-test.sh "${sourceShellGnu.image}";
    # The same closure with the names that bash and the other programs
    # bind differently bound when a process starts.
    source-shell-late = qemuTest "source-shell-late" ./tests/source-shell-test.sh "${sourceShellLate.image}";
    # Thread-local variables and threads in such a program.
    source-tls = qemuTest "source-tls" ./tests/source-tls-test.sh "${sourceTls.image}";
    # The Firecracker platform on QEMU's microvm machine, which has the same
    # devices and runs without KVM: found through ACPI, then the older way,
    # named on the command line.
    firecracker = pkgs.runCommand "nixamura-firecracker-test" { nativeBuildInputs = [ pkgs.qemu_kvm pkgs.curl ]; } ''
      export QEMU=${microvmQemu}
      MACHINE=microvm NET_DEVICE=virtio-net-device bash ${./tests/boot-test.sh} ${firecracker.image}/bzImage ${./tests/expected-response.txt} | tee $out
      MACHINE=microvm,acpi=off NET_DEVICE=virtio-net-device PORT=18081 bash ${./tests/boot-test.sh} ${firecracker.image}/bzImage ${./tests/expected-response.txt} | tee -a $out
      # An address given at start replaces the one the image was built with.
      MACHINE=microvm NET_DEVICE=virtio-net-device PORT=18082 GUEST=10.0.2.77 APPEND="ip=10.0.2.77::10.0.2.2:255.255.255.0::eth0:off" bash ${./tests/boot-test.sh} ${firecracker.image}/bzImage ${./tests/expected-response.txt} | tee -a $out
    '';
    secret = pkgs.runCommand "nixamura-secret-test" { nativeBuildInputs = [ pkgs.qemu_kvm pkgs.curl pkgs.e2fsprogs ]; } ''
      export QEMU=${microvmQemu}
      bash ${./tests/secret-test.sh} ${secretTest.image}/bzImage | tee $out
    '';
    stop = pkgs.runCommand "nixamura-stop-test" { nativeBuildInputs = [ pkgs.qemu_kvm pkgs.curl pkgs.e2fsprogs pkgs.socat ]; } ''
      export QEMU=${microvmQemu}
      bash ${./tests/stop-test.sh} ${stopTest.image}/bzImage | tee $out
      MACHINE=microvm,acpi=off bash ${./tests/stop-test.sh} ${stopTest.image}/bzImage | tee -a $out
    '';
    volume = pkgs.runCommand "nixamura-volume-test" { nativeBuildInputs = [ pkgs.qemu_kvm pkgs.curl pkgs.e2fsprogs ]; } ''
      bash ${./tests/volume-test.sh} ${volumeTest.image}/bzImage | tee $out
      MACHINE=microvm NET_DEVICE=virtio-net-device BLK_DEVICE=virtio-blk-device QEMU=${microvmQemu} \
        bash ${./tests/volume-test.sh} ${volumeFirecracker.image}/bzImage | tee -a $out
    '';
    # The appliance on two CPUs.
    smp-source = pkgs.runCommand "nixamura-smp-source-test" { nativeBuildInputs = [ pkgs.qemu_kvm pkgs.curl ]; } ''
      SMP=2 REQUESTS=40 APPEND="loglevel=7" bash ${./tests/boot-test.sh} ${smpSource.image}/bzImage ${./tests/expected-response.txt} | tee $out
    '';
    # Threads, mappings, pipes, forks and signals racing on four CPUs.
    smp-stress-source =
      qemuTest "smp-stress-source" ./tests/stress-test.sh
        "${sourceStress.image} linked-in";
    # Store checks compiled into a linked-in program stop its writes to
    # kernel memory.
    source-enforce = qemuTest "source-enforce" ./tests/source-enforce-test.sh "${sourceEnforce.image}";
    # A C++ program in that form throws and catches exceptions.
    source-cxx = qemuTest "source-cxx" ./tests/source-cxx-test.sh "${sourceCxx.image}";
    # Stock CPython with its extension modules, which it loads with dlopen.
    source-python = qemuTest "source-python" ./tests/source-python-test.sh "${sourcePython.image}";
    # The example appliance answers exactly as the stock NixOS baseline
    # does.
    appliance-source =
      qemuTest "appliance-source" ./tests/boot-test.sh
        "${nixamura.image}/bzImage ${./tests/expected-response.txt}";
    # Such a program forks and is restarted: each process has its own data.
    procs = qemuTest "procs" ./tests/procs-test.sh "${procsTest.image}";
    # The appliance's image: networking.firewall, compiled into it.
    firewall = qemuTest "firewall" ./tests/firewall-test.sh "${nixamura.image}/bzImage";
    # A different closure; exercises the supervisor's restart path.
    restart = qemuTest "restart" ./tests/restart-test.sh "${restartTest.image}/bzImage";
    # The socket outlives the service, so a request the client gives up on
    # is still answered by the next process, to nobody: the client waits
    # longer than the service takes to come back.
    socket-source = qemuTest "socket-source" (pkgs.writeShellScript "socket-test" ''
      REQUEST_TIMEOUT=120 TIMEOUT=900 exec bash ${./tests/restart-test.sh} "$@"
    '') "${socketSource.image}/bzImage";
    socket-accept-source =
      pkgs.runCommand "nixamura-socket-accept-source-test"
        {
          nativeBuildInputs = [
            pkgs.qemu_kvm
            socketAcceptSource.tools
          ];
        }
        ''
          for round in 1 2; do
            bash ${./tests/smoke-test.sh} sshd-per-connection ${socketAcceptSource.image}/bzImage 22 tcp \
              'banner:SSH-2.0' | tee -a $out
          done
        '';
    # The same service behind a launcher that forks and exits.
    forking = qemuTest "forking" ./tests/restart-test.sh "${forkingTest.image}/bzImage";
    # A program reads a store file and tries to change the store: the sealed
    # store answers as an ordinary kernel's read-only one would.
    sealed = qemuTest "sealed" ./tests/sealed-test.sh "${sealedTest.image}/bzImage";
    # The build-time tools; their unit tests run in the package's check phase.
    tools = nixamura.tools;
  };
}
