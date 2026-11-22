{ pkgs, package, module, static }:
let
  lib = pkgs.lib;
  keys = import (pkgs.path + "/nixos/tests/ssh-keys.nix") pkgs;
  arm = import pkgs.path { system = "aarch64-linux"; };
  hostKey = builtins.concatStringsSep " " (lib.take 2 (lib.splitString " " keys.snakeOilEd25519PublicKey));
  marker = ''if muros.context.event == "tag" then'';
  parts = lib.splitString marker (builtins.readFile ../.muros.lua);
  release = assert builtins.length parts == 2; marker + builtins.elemAt parts 1;
  config = pkgs.writeText "muros.lua" ''
    local muros = require("muros")
    muros.defaults = { timeout = "1h" }
    muros.trigger = { mode = "tag", branches = { "main" }, tags = { "v*" } }
    ${release}
  '';
  flake = pkgs.writeText "flake.nix" ''
    {
      inputs.nixpkgs.url = "path:${pkgs.path}";
      inputs.amd64 = { url = "path:${static.x86_64-linux}"; flake = false; };
      inputs.arm64 = { url = "path:${static.aarch64-linux}"; flake = false; };
      outputs = { nixpkgs, amd64, arm64, ... }: let
        copy = system: prebuilt: let pkgs = nixpkgs.legacyPackages.''${system}; in builtins.derivation {
          name = "muros-static";
          inherit system;
          builder = "''${pkgs.bash}/bin/bash";
          args = [ "-c" "''${pkgs.coreutils}/bin/mkdir -p $out/bin && for name in muros murosd murosadm; do ''${pkgs.coreutils}/bin/cp ''${prebuilt}/bin/$name $out/bin/ || exit 1; done" ];
        };
        shell = system: import ./release-shell.nix nixpkgs.legacyPackages.''${system};
      in {
        packages.x86_64-linux.muros-static = copy "x86_64-linux" amd64;
        packages.x86_64-linux.muros-static-aarch64 = copy "x86_64-linux" arm64;
        devShells.x86_64-linux.release = shell "x86_64-linux";
        devShells.aarch64-linux.release = shell "aarch64-linux";
      };
    }
  '';
  base = [ "bash" "coreutils" "findutils" "gnugrep" "gnused" "gnutar" "gzip" "git" "curl" ];
  closure = set: [
    set.bash set.coreutils
    (import ../release-shell.nix set).inputDerivation
    (set.mkShell { packages = map (name: set.${name}) (base ++ [ "binutils" "jq" ]); }).inputDerivation
  ];
  worker = { lib, ... }: {
    imports = [ (import ./worker-node.nix { inherit keys; }) ];
    services.muros-worker.jobs = { enable = true; cacheSize = "100M"; features = [ "userns" ]; };
    nix.settings = { experimental-features = [ "nix-command" ]; substituters = lib.mkForce [ ]; };
    services.openssh.hostKeys = [ { type = "ed25519"; path = "/etc/ssh/test_host_key"; } ];
    systemd.tmpfiles.rules = [ "C /etc/ssh/test_host_key 0600 root root - ${keys.snakeOilEd25519PrivateKey}" ];
    virtualisation.diskSize = 4096;
    virtualisation.writableStoreUseTmpfs = false;
  };
in pkgs.testers.runNixOSTest {
  name = "muros-release";
  node.pkgsReadOnly = false;
  qemu.package = pkgs.qemu;
  nodes = {
    builder = { ... }: {
      imports = [ worker ];
      nixpkgs.pkgs = pkgs;
      system.extraDependencies = closure pkgs;
      environment.systemPackages = [ pkgs.git ];
      systemd.services.git-fixture = {
        wantedBy = [ "multi-user.target" ]; path = [ pkgs.git pkgs.coreutils ];
        preStart = ''
          mkdir -p /srv/git/project/tests
          cd /srv/git/project
          git init -b main
          git config user.name fixture
          git config user.email fixture@example.org
          git config commit.gpgsign false
          cp ${flake} flake.nix
          cp ${config} .muros.lua
          cp ${../release-shell.nix} release-shell.nix
          cp ${../tests/check-static.sh} tests/check-static.sh
          cp ${../tests/smoke.sh} tests/smoke.sh
          git add .
          git commit -m 'test:release fixture'
          git tag -a v1.0.0 -m release
          chmod -R a+rX /srv/git
        '';
        serviceConfig.ExecStart = "${pkgs.git}/bin/git daemon --reuseaddr --export-all --base-path=/srv/git /srv/git";
      };
      networking.firewall.allowedTCPPorts = [ 9418 ];
      virtualisation.memorySize = 3072;
    };
    arm = { ... }: {
      imports = [ worker ];
      nixpkgs.pkgs = arm;
      system.extraDependencies = closure arm;
      virtualisation.memorySize = 2048;
      virtualisation.cores = 4;
    };
    server = { ... }: {
      imports = [ module ];
      nixpkgs.pkgs = pkgs;
      services.murosd = {
        enable = true; inherit package;
        stepPackages.aarch64-linux = static.aarch64-linux;
        credentials = { token-secret = "/var/lib/muros-token"; builder-key = "/var/lib/muros-ssh"; };
        settings = {
          listen = "127.0.0.1:8090"; polling.spread = "0s";
          eval = { workers = 1; max-memory-size = 1024; memory-limit = 1536 * 1024 * 1024; };
          build = { max-concurrent = 2; ssh-key-file = "/run/credentials/murosd.service/builder-key"; };
          token.hs256-secret-file = "/run/credentials/murosd.service/token-secret";
        };
      };
      system.extraDependencies = [ pkgs.path ] ++ closure pkgs ++ closure arm;
      systemd.tmpfiles.rules = [
        "f /var/lib/muros-token 0600 murosd murosd - 01234567890123456789012345678901"
        "C /var/lib/muros-ssh 0600 murosd murosd - ${keys.snakeOilPrivateKey}"
      ];
      nix.settings.substituters = lib.mkForce [ ];
      environment.systemPackages = [ package pkgs.jq pkgs.binutils ];
      virtualisation.memorySize = 3072;
      virtualisation.diskSize = 6144;
    };
  };
  testScript = ''
    import json
    import shlex
    import time
    start_all()
    builder.wait_for_unit("git-fixture.service")
    builder.wait_for_unit("sshd.service")
    arm.wait_for_unit("sshd.service", timeout=1800)
    assert arm.succeed("uname -m").strip() == "aarch64"
    server.wait_for_unit("murosd.service")
    server.succeed("install -o murosd -g murosd -m 600 /var/lib/muros-token /var/lib/murosd/test-key")
    server.succeed("""printf '[token]\\nhs256-secret-file = "/var/lib/murosd/test-key"\\n' > /var/lib/murosd/adm.toml""")
    token = server.succeed("murosadm -f /var/lib/murosd/adm.toml make-token --sub test --admin '*/*'").strip()

    def api(method, path, body=None):
        command = f"curl -fsS -X {method} -H 'Authorization: Bearer {token}' -H 'Content-Type: application/json'"
        if body is not None:
            command += " --data-binary " + shlex.quote(json.dumps(body))
        text = server.succeed(command + " http://127.0.0.1:8090/api/v1/" + path)
        return json.loads(text) if text.strip() else None

    def enroll(name, address, system):
        api("POST", "builders", {"name": name, "address": address, "systems": [system], "jobs": 2,
                                 "enabled": True, "host_key": "${hostKey}"})
        queued = api("POST", f"builders/{name}/probe", {"system": system, "native_system": system, "mode": "native"})
        deadline = time.monotonic() + 1200
        while time.monotonic() < deadline:
            proof = next(row for row in api("GET", f"builders/{name}/capabilities") if row["generation"] == queued["generation"])
            if proof["status"] not in ("queued", "running"):
                assert proof["ready"], proof
                assert proof["proof"]["report"]["bash_hosttype"] == system.split("-")[0], proof
                return
            time.sleep(1)
        raise AssertionError(f"execution probe of {name} did not finish")

    enroll("remote", "builder", "x86_64-linux")
    enroll("arm", "arm", "aarch64-linux")
    for name in ["remote", "arm"]:
        api("PUT", f"builders/{name}/policy", {"trusted": False, "labels": ["userns"]})
    api("POST", "repos", {"owner": "self", "name": "muros", "url": "git://builder/project", "poll_interval": 1})
    tagged = builder.succeed("git -C /srv/git/project rev-parse HEAD").strip()
    try:
        server.wait_until_succeeds("curl -fsS http://127.0.0.1:8090/api/v1/runs | jq -e "
            + shlex.quote('any(.[]; .commit == "' + tagged + '" and (.status == "succeeded" or .status == "failed"))'), timeout=5400)
    finally:
        for current in api("GET", "runs"):
            print("RUN", json.dumps({key: current.get(key) for key in ["id", "commit", "status", "error"]}))
            for row in api("GET", f"runs/{current['id']}/jobs"):
                print("JOB", json.dumps({key: row.get(key) for key in ["attr", "status", "error", "builder"]}))
                if row["status"] == "failed":
                    print(server.succeed(f"curl -fsS http://127.0.0.1:8090/api/v1/jobs/{row['id']}/log || true")[-6000:])
        if any(run["status"] == "failed" for run in api("GET", "runs")):
            print(builder.execute("journalctl -b --no-pager -o short-monotonic | grep -v 'pam_unix\\|logind\\|sshd-session\\|systemd\\[[0-9]*\\]: \\(Stopp\\|Start\\|Reached\\|Closed\\|Removed\\)' | tail -150")[1])
    run = next(run for run in api("GET", "runs") if run["commit"] == tagged)
    assert run["status"] == "succeeded", run
    jobs = {job["attr"]: job for job in api("GET", f"runs/{run['id']}/jobs")}
    for name in ["@job::verify-amd64", "@job::verify-arm64", "@job::release"]:
        assert jobs[name]["status"] == "succeeded", jobs[name]
    assert jobs["@job::verify-arm64"]["builder"] == "arm", jobs["@job::verify-arm64"]
    assert jobs["@job::verify-amd64"]["builder"] == "remote", jobs["@job::verify-amd64"]

    def job_log(name):
        return server.succeed(f"curl -fsS http://127.0.0.1:8090/api/v1/jobs/{jobs[name]['id']}/log")

    arm_log = job_log("@job::verify-arm64")
    for line in ["murosd: aarch64 static ELF", "aarch64: isolated upstream Luna worker", "MUROS_SMOKE_OK"]:
        assert line in arm_log, arm_log
    assert "murosd: x86_64 static ELF" in job_log("@job::verify-amd64")
    release = jobs["@job::release"]
    stored = sorted(item["name"] for item in api("GET", f"jobs/{release['id']}/artifacts"))
    assert stored == ["muros-linux-amd64", "muros-linux-arm64"], stored
    for name, machine in [("muros-linux-arm64", "AArch64"), ("muros-linux-amd64", "X86-64")]:
        server.succeed(f"curl -fsS -o /tmp/{name}.tar http://127.0.0.1:8090/api/v1/jobs/{release['id']}/artifacts/{name}")
        server.succeed(f"mkdir -p /tmp/{name} && tar -xf /tmp/{name}.tar -C /tmp/{name}")
        for binary in ["muros", "murosd", "murosadm"]:
            server.succeed(f"readelf -h /tmp/{name}/{name}/{binary} | grep 'Machine:.*{machine}'")
    emitted = [event for event in api("GET", "feed")["events"] if event["kind"] == "emit"]
    assert len(emitted) == 1 and emitted[0]["event"] == "release", emitted
    assert emitted[0]["data"] == {"tag": "v1.0.0", "artifacts": ["muros-linux-amd64", "muros-linux-arm64"]}, emitted
    assert sorted(item["name"] for item in emitted[0]["artifacts"]) == stored, emitted
    print("MUROS_RELEASE_OK")
  '';
}
