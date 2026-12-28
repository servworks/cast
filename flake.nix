{
  description = "cast: a remote Nix builder and bank publisher";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs?rev=4c1018dae018162ec878d42fec712642d214fdfa";
    crane.url = "github:ipetkov/crane";
  };

  outputs = { self, nixpkgs, crane }:
    let
      systems = [ "x86_64-linux" "aarch64-linux" ];
      forAllSystems = nixpkgs.lib.genAttrs systems;
      buildFor = pkgs: import ./nix/crane.nix { inherit pkgs; craneLib = crane.mkLib pkgs; root = ./.; };
    in {
      packages = forAllSystems (system:
        let
          pkgs = import nixpkgs { inherit system; };
          native = buildFor pkgs;
        in {
          default = native.package;
          cast = native.package;
          cast-worker-setup = import ./nix/worker-setup.nix { inherit pkgs; };
        });

      lib.mkWorkerSetup = import ./nix/worker-setup.nix;

      checks = forAllSystems (system: {
        cast = self.packages.${system}.cast;
      });

      nixosModules.cast = import ./nix/cast.nix self;
      nixosModules.worker = import ./nix/worker.nix;
      nixosModules.cast-forge = import ./nix/forge.nix self;
      nixosModules.default = self.nixosModules.cast;

      devShells = forAllSystems (system:
        let pkgs = import nixpkgs { inherit system; };
        in {
          default = pkgs.mkShell {
            CAST_TEST_SHELL = "${pkgs.bash}/bin/bash";
            CAST_TEST_POSTGRES_BIN = "${pkgs.postgresql_17}/bin";
            CAST_TEST_NODE = "${pkgs.nodejs}/bin/node";
            CAST_TEST_MKISOFS = "${pkgs.cdrkit}/bin/genisoimage";
            CAST_TEST_QEMU = "${pkgs.qemu}/bin";
            CAST_TEST_NIXPKGS = "${pkgs.path}";
            CAST_TEST_PYTHON = "${pkgs.python3}/bin/python3";
            CAST_TEST_PLAYWRIGHT = "${pkgs.playwright-driver}";
            PLAYWRIGHT_BROWSERS_PATH = "${pkgs.playwright-driver.browsers-chromium}";
            packages = with pkgs; [
              cargo rustc rustfmt clippy rust-analyzer pkg-config
              git nix nix-eval-jobs bubblewrap openssh zstd mdbook curl jq binutils sudo util-linux
            ];
          };
        });
    };
}
