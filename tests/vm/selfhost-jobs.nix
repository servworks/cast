{ pkgs, package, module, source, craneSource, vendor }:
let
  system = pkgs.stdenv.hostPlatform.system;
  keys = import (pkgs.path + "/nixos/tests/ssh-keys.nix") pkgs;
  shell = (pkgs.mkShell {
    packages = map (name: pkgs.${name}) [
      "cargo" "rustc" "rustfmt" "clippy" "pkg-config" "zstd" "jq"
      "bash" "coreutils" "findutils" "gnugrep" "gnused" "gnutar" "gzip" "git" "curl"
    ];
  }).inputDerivation;
  common = { ... }: {
    nix.settings = { experimental-features = [ "nix-command" "flakes" ]; substituters = pkgs.lib.mkForce [ ]; };
    virtualisation.additionalPaths = [ pkgs.path craneSource vendor shell ];
    virtualisation.diskSize = 32768;
  };
in pkgs.testers.runNixOSTest {
  name = "muros-selfhost-jobs";
  nodes = {
    builder = { ... }: {
      imports = [ common (import ./worker-node.nix { inherit keys; cores = 4; maxJobs = 1; }) ];
      services.muros-worker.jobs.enable = true;
      services.openssh.hostKeys = [ { type = "ed25519"; path = "/etc/ssh/test_host_key"; } ];
      systemd.tmpfiles.rules = [ "C /etc/ssh/test_host_key 0600 root root - ${keys.snakeOilEd25519PrivateKey}" ];
      environment.systemPackages = [ pkgs.git ];
      systemd.services.git-fixture = {
        wantedBy = [ "multi-user.target" ]; path = [ pkgs.git pkgs.coreutils pkgs.nix ];
        preStart = ''
          mkdir -p /srv/git/muros/source
          cp -R ${source}/. /srv/git/muros/source/
          chmod -R u+w /srv/git/muros
          cd /srv/git/muros
          cp source/integration-tests/selfhost-jobs.muros.lua .muros.lua
          git init -b main; git config user.name fixture; git config user.email fixture@example.org
          git add .
          nix flake lock ./source --override-input nixpkgs path:${pkgs.path} --override-input crane path:${craneSource}
          git add source/flake.lock; git commit -m 'test:muros checks as ci jobs'
          chmod -R a+rX /srv/git
        '';
        serviceConfig.ExecStart = "${pkgs.git}/bin/git daemon --reuseaddr --export-all --base-path=/srv/git /srv/git";
      };
      networking.firewall.allowedTCPPorts = [ 9418 ];
      virtualisation.memorySize = 8192;
      virtualisation.cores = 4;
    };
    server = { ... }: {
      imports = [ common module ];
      services.murosd = {
        enable = true; inherit package;
        credentials = { token-secret = "/var/lib/muros-token"; builder-key = "/var/lib/muros-ssh"; };
        settings = {
          listen = "127.0.0.1:8090"; polling.spread = "0s";
          eval = { workers = 1; max-memory-size = 1024; memory-limit = 2048 * 1024 * 1024; timeout = "5m"; };
          build = { max-concurrent = 1; timeout = "30m"; max-silent-time = "20m"; ssh-key-file = "/run/credentials/murosd.service/builder-key"; };
          token.hs256-secret-file = "/run/credentials/murosd.service/token-secret";
        };
      };
      systemd.tmpfiles.rules = [
        "f /var/lib/muros-token 0600 murosd murosd - 01234567890123456789012345678901"
        "C /var/lib/muros-ssh 0600 murosd murosd - ${keys.snakeOilPrivateKey}"
      ];
      environment.systemPackages = [ package pkgs.jq ];
      virtualisation.memorySize = 4096;
    };
  };
  testScript = ''
    import json
    import shlex
    import time
    start_all()
    builder.wait_for_unit("git-fixture.service")
    builder.wait_for_unit("sshd.service")
    server.wait_for_unit("murosd.service")
    revision = builder.succeed("git -C /srv/git/muros rev-parse HEAD").strip()
    server.succeed("install -o murosd -g murosd -m 600 /var/lib/muros-token /var/lib/murosd/test-key")
    server.succeed("""printf '[token]\\nhs256-secret-file = "/var/lib/murosd/test-key"\\n' > /var/lib/murosd/adm.toml""")
    token = server.succeed("muros admin -f /var/lib/murosd/adm.toml make-token --sub selfhost --admin '*/*'").strip()

    def api(method, path, body=None):
        command = f"curl -fsS -X {method} -H 'Authorization: Bearer {token}' -H 'Content-Type: application/json' "
        if body is not None:
            command += "--data " + shlex.quote(json.dumps(body)) + " "
        text = server.succeed(command + f"http://127.0.0.1:8090/api/v1/{path}")
        return json.loads(text) if text.strip() else None

    ${import ./enroll-worker.nix { inherit pkgs; }}
    api("POST", "builders", {"name": "remote", "address": "builder", "systems": ["${system}"], "enabled": True, "host_key": "${builtins.concatStringsSep " " (pkgs.lib.take 2 (pkgs.lib.splitString " " keys.snakeOilEd25519PublicKey))}"})
    verify_worker()
    api("POST", "repos", {"owner": "self", "name": "muros", "url": "git://builder/muros", "poll_interval": 2})
    deadline = time.monotonic() + 5400
    next_progress = time.monotonic()
    while time.monotonic() < deadline:
        runs = api("GET", "repos/self/muros/runs")
        if len(runs) == 1 and runs[0]["status"] in {"succeeded", "failed"}:
            break
        if time.monotonic() >= next_progress and runs:
            jobs = api("GET", f"runs/{runs[0]['id']}/jobs")
            print("MUROS_SELFHOST_JOBS_PROGRESS", json.dumps([{key: job[key] for key in ["attr", "status", "error"]} for job in jobs]), flush=True)
            next_progress = time.monotonic() + 120
        time.sleep(2)
    else:
        raise AssertionError("the self-hosted CI jobs exceeded their 5400-second deadline")
    run = api("GET", "repos/self/muros/runs")[0]
    jobs = {job["attr"]: job for job in api("GET", f"runs/{run['id']}/jobs")}
    logs = {}
    for name in ["fmt", "clippy", "test"]:
        job = jobs["@job::" + name]
        logs[name] = server.succeed(f"curl -fsS http://127.0.0.1:8090/api/v1/jobs/{job['id']}/log")
        server.succeed(f"curl -fsS http://127.0.0.1:8090/api/v1/jobs/{job['id']}/log > /tmp/selfhost-job-{name}.log")
        server.copy_from_vm(f"/tmp/selfhost-job-{name}.log")
    assert run["status"] == "succeeded" and run["commit"] == revision, (run, jobs)
    for name in ["fmt", "clippy", "test"]:
        job = jobs["@job::" + name]
        assert job["status"] == "succeeded" and job["builder"] == "remote", job
    assert "Finished" in logs["clippy"], logs["clippy"][-2000:]
    assert "test result: ok" in logs["test"] and "test result: FAILED" not in logs["test"], logs["test"][-2000:]
    print("MUROS_SELFHOST_JOBS_OK")
  '';
}
