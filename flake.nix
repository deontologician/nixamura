{
  description = "nixamura: Futamura projections for the Linux kernel";

  inputs.nixpkgs.url = "https://channels.nixos.org/nixos-25.11/nixexprs.tar.xz";

  outputs =
    { self, nixpkgs }:
    let
      system = "x86_64-linux";
      pkgs = nixpkgs.legacyPackages.${system};
      lib = nixpkgs.lib;

      nixosWith =
        modules:
        lib.nixosSystem {
          inherit system;
          modules = [ ./nix/module.nix ] ++ modules;
        };

      # NixOS configuration -> { facts, residual, image, run }.
      specialize =
        nixos:
        import ./nix {
          inherit pkgs lib nixos;
        };

      # The appliance as an ordinary NixOS system (the unspecialized form),
      # set up to boot as a QEMU guest so it doubles as the baseline.
      appliance = nixosWith [
        ./appliance/configuration.nix
        ./nix/baseline-vm.nix
      ];
      nixamura = specialize appliance;

      restartTest = specialize (nixosWith [ ./tests/restart.nix ]);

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
      nixosConfigurations.appliance = appliance;

      # The compiler's interface: any NixOS configuration that imports
      # nixosModules.default and sets nixamura.services.
      lib.${system} = { inherit specialize; };
      nixosModules.default = ./nix/module.nix;

      packages.${system} = {
        inherit (nixamura)
          facts
          residual
          image
          run
          ;
        baseline-vm = appliance.config.system.build.vm;
        restart-test-image = restartTest.image;
        default = nixamura.image;
      };

      checks.${system} = {
        # The image answers exactly as the stock NixOS baseline does.
        boot =
          qemuTest "boot" ./tests/boot-test.sh
            "${nixamura.image}/bzImage ${./tests/expected-response.txt}";
        # A different closure; exercises the supervisor's restart path.
        restart = qemuTest "restart" ./tests/restart-test.sh "${restartTest.image}/bzImage";
        generator =
          pkgs.runCommand "nixamura-generator-test" { nativeBuildInputs = [ pkgs.python3Minimal ]; }
            ''
              python3 ${./tests/test_gen.py} ${./gen/nixamura_gen.py} | tee $out
            '';
      };

      formatter.${system} = pkgs.nixfmt-rfc-style;
    };
}
