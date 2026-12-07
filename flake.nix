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
          muros-static-aarch64 = (buildFor pkgs.pkgsCross.aarch64-multiplatform-musl.pkgsStatic).package;
          # Rust's riscv64 musl target links dynamically unless crt-static is asked for.
          muros-static-riscv64 = (import ./crane.nix {
            pkgs = pkgs.pkgsCross.riscv64-musl.pkgsStatic;
            craneLib = crane.mkLib pkgs.pkgsCross.riscv64-musl.pkgsStatic;
            extra.CARGO_TARGET_RISCV64GC_UNKNOWN_LINUX_MUSL_RUSTFLAGS = "-C target-feature=+crt-static";
          }).package;
          muros-probe = pkgs.writeText "muros-worker-probe.nix" (import ./nixos/worker-probe.nix { inherit nixpkgs; });
          muros-worker-session = import ./nixos/worker-session.nix { inherit pkgs; };
          muros-worker-setup = import ./nixos/worker-setup.nix { inherit pkgs; };
          muros-worker-emulation = import ./nixos/worker-emulation.nix { inherit pkgs; };
          book = import ./book.nix { inherit pkgs; };
        });

      cargoVendor = forAllSystems (system: (buildFor (import nixpkgs { inherit system; })).vendor);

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
          vm = file: import file {
            inherit pkgs;
            package = self.packages.${system}.muros;
            module = self.nixosModules.murosd;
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
            package = self.packages.${system}.muros;
            module = self.nixosModules.murosd;
            source = self.outPath;
            craneSource = crane.outPath;
            checks = self.ci.${system};
          };
          release = import ./tests/vm/release.nix {
            inherit pkgs;
            package = self.packages.${system}.muros;
            module = self.nixosModules.murosd;
            static = {
              x86_64-linux = self.packages.x86_64-linux.muros-static;
              aarch64-linux = self.packages.x86_64-linux.muros-static-aarch64;
            };
          };
          selfhost-jobs = import ./tests/vm/selfhost-jobs.nix {
            inherit pkgs;
            package = self.packages.${system}.muros;
            module = self.nixosModules.murosd;
            source = self.outPath;
            craneSource = crane.outPath;
            vendor = self.cargoVendor.${system};
          };
        });

      nixosModules.murosd = import ./nixos/murosd.nix self;
      nixosModules.worker = import ./nixos/worker.nix;
      nixosModules.muros-forge = import ./nixos/forge.nix self;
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
          release = import ./release-shell.nix pkgs;
          ci = pkgs.mkShell {
            MUROS_TEST_SHELL = "${pkgs.bash}/bin/bash";
            packages = with pkgs; [ cargo rustc rustfmt clippy pkg-config git zstd curl jq ];
          };
        });
    };
}
