{
  description = "nixamura: Futamura projections for the Linux kernel";

  inputs.nixpkgs.url = "https://channels.nixos.org/nixos-25.11/nixexprs.tar.xz";

  # A thin wrapper. The interface is the NixOS module; default.nix builds the
  # example appliance and the tests with or without flakes.
  outputs =
    { self, nixpkgs }:
    let
      system = "x86_64-linux";
      outputs = import ./default.nix { inherit nixpkgs system; };
    in
    {
      nixosModules.default = ./nix/module.nix;
      # The appliance as stock NixOS; the image is packages.image.
      nixosConfigurations.appliance = outputs.baseline;

      packages.${system} = {
        inherit (outputs)
          facts
          residual
          image
          run
          baseline-vm
          restart-test-image
          ;
        default = outputs.image;
      };

      checks.${system} = outputs.checks;

      formatter.${system} = nixpkgs.legacyPackages.${system}.nixfmt-rfc-style;
    };
}
