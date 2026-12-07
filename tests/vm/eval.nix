{ pkgs, package, module }:
let
  system = pkgs.stdenv.hostPlatform.system;
  check = name: text: builtins.derivation {
    inherit name system;
    builder = "${pkgs.bash}/bin/bash";
    args = [ "-c" "echo ${text} > $out" ];
    outputHashMode = "flat";
    outputHashAlgo = "sha256";
    outputHash = builtins.hashString "sha256" "${text}\n";
  };
  cached = check "muros-cached" "cached";
  local = check "muros-local" "local";
  fixture = pkgs.writeText "flake.nix" ''
    {
      outputs = _: builtins.trace ("muros-eval-head" + builtins.concatStringsSep "" (builtins.genList (_: "x") 10000) + "muros-eval-tail") (let
        check = name: text: builtins.derivation {
          inherit name;
          system = "${system}";
          builder = "${pkgs.bash}/bin/bash";
          args = [ "-c" "echo ''${text} > $out" ];
          outputHashMode = "flat";
          outputHashAlgo = "sha256";
          outputHash = builtins.hashString "sha256" "''${text}\n";
        };
      in { checks.${system} = {
        cached = check "muros-cached" "cached";
        local = check "muros-local" "local";
        fresh = check "muros-fresh" "fresh";
      }; });
    }
  '';
  cache = pkgs.runCommand "muros-eval-cache" { nativeBuildInputs = [ pkgs.nix ]; } ''
    mkdir -p $out/nar
    nix-store --dump ${cached} > $out/nar/cached.nar
    hash=$(nix --extra-experimental-features nix-command hash file --type sha256 --base32 $out/nar/cached.nar)
    size=$(stat -c %s $out/nar/cached.nar)
    ca=$(nix --extra-experimental-features nix-command hash file --type sha256 --base32 ${cached})
    cat > $out/${builtins.substring 0 32 (baseNameOf cached)}.narinfo <<EOF
    StorePath: ${cached}
    URL: nar/cached.nar
    Compression: none
    FileHash: sha256:$hash
    FileSize: $size
    NarHash: sha256:$hash
    NarSize: $size
    CA: fixed:sha256:$ca
    EOF
    printf 'References: \n' >> $out/${builtins.substring 0 32 (baseNameOf cached)}.narinfo
    printf 'StoreDir: /nix/store\nWantMassQuery: 1\nPriority: 40\n' > $out/nix-cache-info
  '';
  server = memory: { ... }: {
    imports = [ module ];
    services.murosd = {
      enable = true;
      inherit package;
      credentials.token-secret = "/var/lib/muros-token";
      settings = {
        listen = "0.0.0.0:8090";
        polling.spread = "0s";
        eval = { workers = 1; max-memory-size = 128; memory-limit = memory; timeout = "30s"; };
        build.log-cap = "4KiB";
        token.hs256-secret-file = "/run/credentials/murosd.service/token-secret";
      };
    };
    systemd.tmpfiles.rules = [ "f /var/lib/muros-token 0600 murosd murosd - 01234567890123456789012345678901" ];
    nix.settings.substituters = pkgs.lib.mkForce [ "http://origin:8081" ];
    system.extraDependencies = [ local ];
    environment.systemPackages = [ package pkgs.jq ];
    networking.firewall.allowedTCPPorts = [ 8090 ];
    virtualisation.memorySize = 1536;
  };
in pkgs.testers.runNixOSTest {
  name = "muros-eval";
  nodes = {
    origin = { ... }: {
      environment.systemPackages = [ pkgs.git ];
      systemd.services.git-fixture = {
        wantedBy = [ "multi-user.target" ];
        path = [ pkgs.git pkgs.coreutils ];
        preStart = ''
          mkdir -p /srv/git/project
          cd /srv/git/project
          git init -b main
          git config user.name fixture
          git config user.email fixture@example.org
          cp ${fixture} flake.nix
          echo 'muros.branches = { "feature/*" }; muros.recipe { name = "checks" }' > .muros.lua
          git add .
          git commit -m 'test:eval fixture'
          git branch feature/same-tree
          chmod -R a+rX /srv/git
        '';
        serviceConfig.ExecStart = "${pkgs.git}/bin/git daemon --reuseaddr --export-all --base-path=/srv/git /srv/git";
      };
      services.nginx = {
        enable = true;
        virtualHosts.cache = { listen = [ { addr = "0.0.0.0"; port = 8081; } ]; root = cache; };
      };
      networking.firewall.allowedTCPPorts = [ 9418 8081 ];
    };
    server = server (512 * 1024 * 1024);
    lowmem = { ... }: {
      imports = [ (server (4 * 1024 * 1024)) ];
      boot.kernel.sysctl."vm.panic_on_oom" = pkgs.lib.mkForce 0;
    };
  };
  testScript = ''
    import json
    start_all()
    origin.wait_for_unit("git-fixture.service")
    origin.wait_for_unit("nginx.service")
    server.fail("nix-store --check-validity ${cached}")
    server.succeed("nix-store --check-validity ${local}")

    def add_repo(machine):
        machine.wait_for_unit("murosd.service")
        machine.succeed("install -o murosd -g murosd -m 600 /var/lib/muros-token /var/lib/murosd/test-key")
        machine.succeed("""printf '[token]\\nhs256-secret-file = "/var/lib/murosd/test-key"\\n' > /var/lib/murosd/adm.toml""")
        token = machine.succeed("muros admin -f /var/lib/murosd/adm.toml make-token --sub test --admin '*/*'").strip()
        machine.succeed(f"muros login test http://127.0.0.1:8090 '{token}'")
        machine.succeed("muros repo add git://origin/project --owner test --name project --interval 1s")

    def get(machine, endpoint):
        return json.loads(machine.succeed(f"curl -fsS http://127.0.0.1:8090/api/v1/{endpoint}"))

    add_repo(server)
    server.wait_until_succeeds("""curl -fsS http://127.0.0.1:8090/api/v1/repos/test/project/runs | jq -e 'length == 2 and all(.[]; .status == "failed")'""", timeout=90)
    runs = get(server, "repos/test/project/runs")
    assert all(r["status"] == "failed" for r in runs), runs
    assert {r["branch"] for r in runs} == {"main", "feature/same-tree"}, runs
    assert len({r["tree_hash"] for r in runs}) == 1, runs
    cache_states = []
    for run in runs:
        captured = server.succeed(f"curl -fsS http://127.0.0.1:8090/api/v1/runs/{run['id']}/log")
        assert "muros-eval-head" in captured and "muros-eval-tail" in captured and "log truncated" in captured, captured
        assert len(captured.encode()) < 4300
        server.succeed(f"test -f /var/lib/murosd/logs/{run['eval_log_id']}/meta.json")
        server.succeed(f"jq -e '.closed and .truncated' /var/lib/murosd/logs/{run['eval_log_id']}/meta.json")
        server.succeed(f"curl -fsSN --max-time 10 http://127.0.0.1:8090/api/v1/runs/{run['id']}/log/stream | grep 'event: done'")
        jobs = get(server, f"runs/{run['id']}/jobs")
        assert len(jobs) == 3, jobs
        statuses = {j["attr"].split(".")[-1]: j["cache_status"] for j in jobs}
        assert statuses["local"] == "local" and statuses["fresh"] == "notBuilt", statuses
        assert statuses["cached"] in ("cached", "local"), statuses
        cache_states.append(statuses["cached"])
        assert all(j["status"] == "cached" for j in jobs if not j["attr"].endswith("fresh")), jobs
        assert all(j["status"] == "failed" and "no enabled, execution-verified builder" in j["error"] for j in jobs if j["attr"].endswith("fresh")), jobs
    assert "cached" in cache_states, cache_states
    server.succeed("test -z \"$(find /var/lib/murosd/worktrees -name .git -print)\"")
    server.succeed("grep -q '[0-9]' /sys/fs/cgroup/system.slice/murosd.service/supervisor/cgroup.procs")
    server.succeed("test -z \"$(find /sys/fs/cgroup/system.slice/murosd.service -maxdepth 1 -name 'eval-*' -print)\"")
    server.succeed("grep 'max-jobs = 0' /etc/nix/nix.conf")
    server.succeed("test -z \"$(find /var/lib/murosd/gcroots -type l -print)\"")
    server.succeed("test $(find /nix/var/nix/gcroots/per-user/muros/latest -type l | wc -l) -eq 2")

    add_repo(lowmem)
    lowmem.wait_until_succeeds("""curl -fsS http://127.0.0.1:8090/api/v1/runs | jq -e 'length == 2 and all(.[]; .status == "failed")'""", timeout=90)
    failed = get(lowmem, "runs")
    assert all("memory cgroup" in r["error"] for r in failed), failed
    for run in failed:
        lowmem.succeed(f"curl -fsS http://127.0.0.1:8090/api/v1/runs/{run['id']}/log | grep 'memory cgroup'")
        lowmem.succeed(f"jq -e '.closed' /var/lib/murosd/logs/{run['eval_log_id']}/meta.json")
    lowmem.sleep(3)
    assert [r["id"] for r in get(lowmem, "runs")] == [r["id"] for r in failed]
    lowmem.succeed("test -z \"$(find /var/lib/murosd/gcroots -type l -print)\"")
    lowmem.succeed("systemctl is-active murosd.service")
    lowmem.succeed("test -z \"$(find /sys/fs/cgroup/system.slice/murosd.service -maxdepth 1 -name 'eval-*' -print)\"")
    print("MUROS_EVAL_OK")
  '';
}
