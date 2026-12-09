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
          static = buildFor pkgs.pkgsStatic;
        in {
          default = native.package;
          cast = native.package;
          cast-static = static.package;
          cast-static-aarch64 = (buildFor pkgs.pkgsCross.aarch64-multiplatform-musl.pkgsStatic).package;
          cast-probe = pkgs.writeText "cast-worker-probe.nix" (import ./nix/worker-probe.nix { inherit nixpkgs; });
          cast-worker-session = import ./nix/worker-session.nix { inherit pkgs; };
          cast-worker-setup = import ./nix/worker-setup.nix { inherit pkgs; };
          cast-worker-emulation = import ./nix/worker-emulation.nix { inherit pkgs; };
          book = import ./nix/book.nix { inherit pkgs; root = ./.; };
        });

      cargoVendor = forAllSystems (system: (buildFor (import nixpkgs { inherit system; })).vendor);

      artifacts = forAllSystems (system: {
        cast = self.packages.${system}.cast;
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
          vm = file: import file {
            inherit pkgs;
            package = self.packages.${system}.cast;
            module = self.nixosModules.castd;
          };
          tests = {
            service = ./tests/vm/service.nix;
            eval = ./tests/vm/eval.nix;
            auth = ./tests/vm/auth.nix;
            oidc = ./tests/vm/oidc.nix;
            forge = ./tests/vm/forge.nix;
            import-state = ./tests/vm/import.nix;
            fairness = ./tests/vm/fairness.nix;
            container = ./tests/vm/container.nix;
            builders = ./tests/vm/builders.nix;
            pipeline = ./tests/vm/pipeline.nix;
            recipes = ./tests/vm/recipes.nix;
            retry = ./tests/vm/retry.nix;
            reuse = ./tests/vm/reuse.nix;
            publish-queue = ./tests/vm/publish-queue.nix;
            publish = ./tests/vm/publish.nix;
            jobs = ./tests/vm/jobs.nix;
          };
        in {
          inherit (build) tests clippy fmt;
          book = self.packages.${system}.book;
          worker-policy = import ./tests/vm/worker-policy.nix { inherit pkgs; };
        } // builtins.mapAttrs (_: vm) tests // nixpkgs.lib.optionalAttrs (system == "x86_64-linux") {
          worker-emulation = vm ./tests/vm/worker-emulation.nix;
          selfhost = import ./tests/vm/selfhost.nix {
            inherit pkgs;
            package = self.packages.${system}.cast;
            module = self.nixosModules.castd;
            source = self.outPath;
            craneSource = crane.outPath;
            checks = self.ci.${system};
          };
          release = import ./tests/vm/release.nix {
            inherit pkgs;
            package = self.packages.${system}.cast;
            module = self.nixosModules.castd;
            static = {
              x86_64-linux = self.packages.x86_64-linux.cast-static;
              aarch64-linux = self.packages.x86_64-linux.cast-static-aarch64;
            };
          };
          selfhost-jobs = import ./tests/vm/selfhost-jobs.nix {
            inherit pkgs;
            package = self.packages.${system}.cast;
            module = self.nixosModules.castd;
            source = self.outPath;
            craneSource = crane.outPath;
            vendor = self.cargoVendor.${system};
          };
        });

      nixosModules.castd = import ./nix/castd.nix self;
      nixosModules.worker = import ./nix/worker.nix;
      nixosModules.cast-forge = import ./nix/forge.nix self;
      lib.mkWorkerSetup = import ./nix/worker-setup.nix;
      lib.mkWorkerEmulation = import ./nix/worker-emulation.nix;
      nixosModules.default = self.nixosModules.castd;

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
          release = import ./nix/release-shell.nix pkgs;
          ci = pkgs.mkShell {
            CAST_TEST_SHELL = "${pkgs.bash}/bin/bash";
            packages = with pkgs; [ cargo rustc rustfmt clippy pkg-config git zstd curl jq ];
          };
        });
    };
}
