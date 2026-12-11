# Plain-Nix entry point; no flakes needed.
#
#   nix-build -A image              the specialized appliance image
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

  # The appliance as an ordinary NixOS system (the unspecialized form), set up
  # to boot as a QEMU guest so it doubles as the baseline.
  appliance = evalNixos [
    ./appliance/configuration.nix
    ./nix/baseline-vm.nix
  ];
  nixamura = appliance.config.system.build.nixamura;
  restartTest = (evalNixos [ ./tests/restart.nix ]).config.system.build.nixamura;
  redisTest = (evalNixos [ ./tests/redis.nix ]).config.system.build.nixamura;
  postgresqlTest = (evalNixos [ ./tests/postgresql.nix ]).config.system.build.nixamura;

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
  inherit appliance;
  inherit (nixamura)
    facts
    residual
    image
    run
    ;
  baseline-vm = appliance.config.system.build.vm;
  restart-test-image = restartTest.image;
  redis-test = redisTest;
  postgresql-test = postgresqlTest;

  checks = {
    # The image answers exactly as the stock NixOS baseline does.
    boot =
      qemuTest "boot" ./tests/boot-test.sh
        "${nixamura.image}/bzImage ${./tests/expected-response.txt}";
    # A different closure; exercises the supervisor's restart path.
    restart = qemuTest "restart" ./tests/restart-test.sh "${restartTest.image}/bzImage";
    # A stock NixOS module, unmodified: notify readiness, privileged
    # ExecStartPre, resource limits, build-time uid allocation.
    redis = pkgs.runCommand "nixamura-redis-test" {
      nativeBuildInputs = [
        pkgs.qemu_kvm
        pkgs.redis
      ];
    } "bash ${./tests/redis-test.sh} ${redisTest.image}/bzImage | tee $out";
    # Three units from one root: a notify service, a target, and a oneshot
    # ordered after the service's readiness.
    postgresql = pkgs.runCommand "nixamura-postgresql-test" {
      nativeBuildInputs = [
        pkgs.qemu_kvm
        pkgs.postgresql
      ];
    } "bash ${./tests/postgresql-test.sh} ${postgresqlTest.image}/bzImage | tee $out";
    generator =
      pkgs.runCommand "nixamura-generator-test" { nativeBuildInputs = [ pkgs.python3Minimal ]; }
        ''
          python3 ${./tests/test_gen.py} ${./gen/nixamura_gen.py} | tee $out
        '';
  };
}
