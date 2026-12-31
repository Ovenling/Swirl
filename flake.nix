{
  description = "Swirl — radial command menu for X11 and Wayland";

  inputs.crane.url = "github:ipetkov/crane";
  inputs.nixpkgs.url = "github:NixOS/nixpkgs/nixos-26.05";

  outputs =
    {
      self,
      nixpkgs,
      crane,
    }:
    let
      appRevision = self.shortRev or self.dirtyShortRev or "Local build";
      supportedSystems = [
        "x86_64-linux"
        "aarch64-linux"
      ];
      forAllSystems = nixpkgs.lib.genAttrs supportedSystems;
    in
    {
      packages = forAllSystems (
        system:
        let
          pkgs = nixpkgs.legacyPackages.${system};
        in
        rec {
          swirl = pkgs.callPackage ./nix/package.nix {
            inherit appRevision;
            craneLib = crane.mkLib pkgs;
          };
          swirl-gnome = pkgs.callPackage ./nix/package.nix {
            inherit appRevision;
            craneLib = crane.mkLib pkgs;
            withGnome = true;
          };
          gnome-shell-extension-swirl = pkgs.callPackage ./nix/gnome-extension.nix { };
          default = swirl;
        }
      );

      apps = forAllSystems (system: rec {
        swirl = {
          type = "app";
          program = nixpkgs.lib.getExe self.packages.${system}.swirl;
          meta.description = "Run the Swirl daemon";
        };
        default = swirl;
      });

      checks = forAllSystems (
        system:
        let
          pkgs = nixpkgs.legacyPackages.${system};
          moduleEvaluation = import ./tests/compositors/home-manager.nix { inherit pkgs crane; };
        in
        {
          nixos-module-evaluation = pkgs.writeText "swirl-nixos-module-evaluation.json" (
            builtins.toJSON (import ./tests/compositors/nixos.nix { inherit pkgs nixpkgs self; })
          );
          package = self.packages.${system}.default;
          module-evaluation = pkgs.writeText "swirl-module-evaluation.json" (
            builtins.toJSON moduleEvaluation
          );
        }
      );

      overlays.default = final: _prev: {
        swirl = final.callPackage ./nix/package.nix {
          inherit appRevision;
          craneLib = crane.mkLib final;
        };
        swirl-gnome = final.callPackage ./nix/package.nix {
          inherit appRevision;
          craneLib = crane.mkLib final;
          withGnome = true;
        };
        gnome-shell-extension-swirl = final.callPackage ./nix/gnome-extension.nix { };
      };

      nixosModules = rec {
        swirl = import ./nix/nixos.nix { inherit crane appRevision; };
        default = swirl;
      };

      homeManagerModules = rec {
        swirl = import ./nix/home-manager.nix { inherit crane appRevision; };
        default = swirl;
      };
    };
}
