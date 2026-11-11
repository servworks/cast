{
  description = "muros: a remote Nix builder and attic publisher";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs?rev=4c1018dae018162ec878d42fec712642d214fdfa";
    crane.url = "github:ipetkov/crane";
  };

  outputs = { self, nixpkgs, crane }:
    let
      systems = [ "x86_64-linux" "aarch64-linux" ];
      forAllSystems = nixpkgs.lib.genAttrs systems;
      buildFor = pkgs: import ./crane.nix { inherit pkgs; craneLib = crane.mkLib pkgs; };
    in {
      packages = forAllSystems (system:
        let
          pkgs = import nixpkgs { inherit system; };
          native = buildFor pkgs;
          static = buildFor pkgs.pkgsStatic;
        in {
          default = native.package;
          muros = native.package;
          muros-static = static.package;
          muros-probe = pkgs.writeText "muros-worker-probe.nix" (import ./nixos/worker-probe.nix { inherit nixpkgs; });
          muros-worker-session = import ./nixos/worker-session.nix { inherit pkgs; };
          muros-worker-setup = import ./nixos/worker-setup.nix { inherit pkgs; };
          muros-worker-emulation = import ./nixos/worker-emulation.nix { inherit pkgs; };
          book = import ./book.nix { inherit pkgs; };
        });

      artifacts = forAllSystems (system: {
        muros = self.packages.${system}.muros;
      });

      ci = forAllSystems (system:
        let
          pkgs = import nixpkgs { inherit system; };
          build = buildFor pkgs;
        in { inherit (build) tests clippy fmt; });

      checks = forAllSystems (system:
        let
          pkgs = import nixpkgs { inherit system; };
          build = buildFor pkgs;
        in {
          inherit (build) tests clippy fmt;
          book = self.packages.${system}.book;
          service = import ./integration-tests/service.nix {
            inherit pkgs;
            package = self.packages.${system}.muros;
            module = self.nixosModules.murosd;
          };
          eval = import ./integration-tests/eval.nix {
            inherit pkgs;
            package = self.packages.${system}.muros;
            module = self.nixosModules.murosd;
          };
          auth = import ./integration-tests/auth.nix {
            inherit pkgs;
            package = self.packages.${system}.muros;
            module = self.nixosModules.murosd;
          };
          oidc = import ./integration-tests/oidc.nix {
            inherit pkgs;
            package = self.packages.${system}.muros;
            module = self.nixosModules.murosd;
          };
          forge = import ./integration-tests/forge.nix {
            inherit pkgs;
            package = self.packages.${system}.muros;
            module = self.nixosModules.murosd;
          };
          import-state = import ./integration-tests/import.nix {
            inherit pkgs;
            package = self.packages.${system}.muros;
            module = self.nixosModules.murosd;
          };
          fairness = import ./integration-tests/fairness.nix {
            inherit pkgs;
            package = self.packages.${system}.muros;
            module = self.nixosModules.murosd;
          };
          container = import ./integration-tests/container.nix {
            inherit pkgs;
            package = self.packages.${system}.muros;
            module = self.nixosModules.murosd;
          };
          worker-policy = import ./integration-tests/worker-policy.nix { inherit pkgs; };
          builders = import ./integration-tests/builders.nix {
            inherit pkgs;
            package = self.packages.${system}.muros;
            module = self.nixosModules.murosd;
          };
          pipeline = import ./integration-tests/pipeline.nix {
            inherit pkgs;
            package = self.packages.${system}.muros;
            module = self.nixosModules.murosd;
          };
          recipes = import ./integration-tests/recipes.nix {
            inherit pkgs;
            package = self.packages.${system}.muros;
            module = self.nixosModules.murosd;
          };
          retry = import ./integration-tests/retry.nix {
            inherit pkgs;
            package = self.packages.${system}.muros;
            module = self.nixosModules.murosd;
          };
          reuse = import ./integration-tests/reuse.nix {
            inherit pkgs;
            package = self.packages.${system}.muros;
            module = self.nixosModules.murosd;
          };
          publish-queue = import ./integration-tests/publish-queue.nix {
            inherit pkgs;
            package = self.packages.${system}.muros;
            module = self.nixosModules.murosd;
          };
          publish = import ./integration-tests/publish.nix {
            inherit pkgs;
            package = self.packages.${system}.muros;
            module = self.nixosModules.murosd;
          };
        } // nixpkgs.lib.optionalAttrs (system == "x86_64-linux") {
          worker-emulation = import ./integration-tests/worker-emulation.nix {
            inherit pkgs;
            package = self.packages.${system}.muros;
            module = self.nixosModules.murosd;
          };
          selfhost = import ./integration-tests/selfhost.nix {
            inherit pkgs;
            package = self.packages.${system}.muros;
            module = self.nixosModules.murosd;
            source = self.outPath;
            craneSource = crane.outPath;
            checks = self.ci.${system};
          };
        });

      nixosModules.murosd = import ./nixos/murosd.nix self;
      nixosModules.worker = import ./nixos/worker.nix;
      lib.mkWorkerSetup = import ./nixos/worker-setup.nix;
      lib.mkWorkerEmulation = import ./nixos/worker-emulation.nix;
      nixosModules.default = self.nixosModules.murosd;

      devShells = forAllSystems (system:
        let pkgs = import nixpkgs { inherit system; };
        in {
          default = pkgs.mkShell {
            MUROS_TEST_SHELL = "${pkgs.bash}/bin/bash";
            MUROS_TEST_POSTGRES_BIN = "${pkgs.postgresql_17}/bin";
            MUROS_TEST_NODE = "${pkgs.nodejs}/bin/node";
            MUROS_TEST_MKISOFS = "${pkgs.cdrkit}/bin/genisoimage";
            MUROS_TEST_QEMU = "${pkgs.qemu}/bin";
            MUROS_TEST_NIXPKGS = "${pkgs.path}";
            MUROS_TEST_PYTHON = "${pkgs.python3}/bin/python3";
            MUROS_TEST_PLAYWRIGHT = "${pkgs.playwright-driver}";
            PLAYWRIGHT_BROWSERS_PATH = "${pkgs.playwright-driver.browsers-chromium}";
            packages = with pkgs; [
              cargo rustc rustfmt clippy rust-analyzer pkg-config
              git nix nix-eval-jobs bubblewrap openssh zstd mdbook curl jq binutils sudo util-linux
            ];
          };
        });
    };
}
