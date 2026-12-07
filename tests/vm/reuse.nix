{ pkgs, package, module }:
let
  system = pkgs.stdenv.hostPlatform.system;
  keys = import (pkgs.path + "/nixos/tests/ssh-keys.nix") pkgs;
  fixture = pkgs.writeText "reuse-flake.nix" ''
    { outputs = { self }: { checks.${system} = {
      good = builtins.derivation {
        name = "muros-reuse-good"; system = "${system}";
        builder = "/bin/sh"; args = [ "-c" "echo good > $out" ];
      };
      zfail = builtins.derivation {
        name = "muros-reuse-fail"; system = "${system}"; revision = self.rev;
        builder = "/bin/sh"; args = [ "-c" "echo deterministic-failure-body >&2; exit 9" ];
        outputHashMode = "flat"; outputHashAlgo = "sha256";
        outputHash = "${builtins.hashString "sha256" "recovered\n"}";
      };
    }; }; }
  '';
  record = pkgs.writeShellScript "muros-reuse-post" ''
    printf '%s:%s\n' "$CI_ATTR" "$CI_BRANCH" >> post-builds
  '';
  quietFixture = pkgs.writeText "quiet-flake.nix" ''
    { outputs = { self }: { checks.${system}.quiet = builtins.derivation {
      name = "muros-quiet-timeout"; system = "${system}";
      builder = "/bin/sh"; args = [ "-c" "echo quiet-body >&2; while :; do :; done" ];
    }; }; }
  '';
in pkgs.testers.runNixOSTest {
  name = "muros-reuse";
  nodes = {
    builder = { ... }: {
      imports = [ (import ./worker-node.nix { inherit keys; maxJobs = 1; }) ];
      nix.settings = { experimental-features = [ "nix-command" ]; substituters = pkgs.lib.mkForce [ ]; max-jobs = 1; };
      services.openssh.hostKeys = [ { type = "ed25519"; path = "/etc/ssh/test_host_key"; } ];
      systemd.tmpfiles.rules = [ "C /etc/ssh/test_host_key 0600 root root - ${keys.snakeOilEd25519PrivateKey}" ];
      environment.systemPackages = [ pkgs.git pkgs.bash ];
      systemd.services.git-fixture = {
        wantedBy = [ "multi-user.target" ]; path = [ pkgs.git pkgs.coreutils ];
        preStart = ''
          mkdir -p /srv/git/project; cd /srv/git/project
          git init -b main; git config user.name fixture; git config user.email fixture@example.org
          cp ${fixture} flake.nix; echo 'muros.branches = { "feature/*" }; muros.recipe { name = "checks" }' > .muros.lua
          git add .; git commit -m 'test:failure reuse fixture'
          cp ${quietFixture} /srv/git/quiet-flake.nix
          chmod -R a+rX /srv/git
        '';
        serviceConfig.ExecStart = "${pkgs.git}/bin/git daemon --reuseaddr --export-all --base-path=/srv/git /srv/git";
      };
      networking.firewall.allowedTCPPorts = [ 9418 ];
      virtualisation.memorySize = 1536;
    };
    server = { ... }: {
      imports = [ module ];
      services.murosd = {
        enable = true; inherit package; database.createLocally = true;
        credentials = { token-secret = "/var/lib/muros-token"; builder-key = "/var/lib/muros-ssh"; };
        settings = {
          listen = "127.0.0.1:8090"; polling.spread = "0s";
          eval = { workers = 1; max-memory-size = 128; memory-limit = 512 * 1024 * 1024; };
          build = { max-concurrent = 1; max-silent-time = "5s"; log-cap = "4KiB"; ssh-key-file = "/run/credentials/murosd.service/builder-key"; post-build = [ [ "${record}" ] ]; };
          token.hs256-secret-file = "/run/credentials/murosd.service/token-secret";
        };
      };
      systemd.tmpfiles.rules = [ "f /var/lib/muros-token 0600 murosd murosd - 01234567890123456789012345678901" "C /var/lib/muros-ssh 0600 murosd murosd - ${keys.snakeOilPrivateKey}" ];
      nix.settings.substituters = pkgs.lib.mkForce [ ];
      environment.systemPackages = [ package pkgs.jq ];
      virtualisation.memorySize = 1536;
    };
  };
  testScript = ''
    import json
    import shlex
    start_all()
    builder.wait_for_unit("git-fixture.service")
    builder.wait_for_unit("sshd.service")
    server.wait_for_unit("murosd.service")
    server.succeed("install -o murosd -g murosd -m 600 /var/lib/muros-token /var/lib/murosd/test-key")
    server.succeed("""printf '[token]\\nhs256-secret-file = "/var/lib/murosd/test-key"\\n[database]\\nurl = "postgresql:///murosd?host=/run/postgresql&user=murosd"\\n' > /var/lib/murosd/adm.toml""")
    token = server.succeed("sudo -u murosd muros admin -f /var/lib/murosd/adm.toml make-token --sub test --admin '*/*'").strip()

    def api(method, path, body=None):
        server.succeed("printf %s " + shlex.quote(json.dumps(body)) + " > /tmp/request.json")
        text = server.succeed(f"curl -fsS -X {method} -H 'Authorization: Bearer {token}' -H 'Content-Type: application/json' --data-binary @/tmp/request.json http://127.0.0.1:8090/api/v1/{path}")
        return json.loads(text) if text.strip() else None

    def completed(branch, status="failed"):
        server.wait_until_succeeds(f"curl -fsS http://127.0.0.1:8090/api/v1/runs | jq -e 'any(.[]; .branch == \"{branch}\" and .status == \"{status}\")'", timeout=60)
        parent = next(r for r in api("GET", "runs") if r["branch"] == branch)
        jobs = api("GET", f"runs/{parent['id']}/jobs")
        return parent, next(j for j in jobs if j["attr"].endswith(".good")), next(j for j in jobs if j["attr"].endswith(".zfail"))

    def captured(job):
        return server.succeed(f"curl -fsS http://127.0.0.1:8090/api/v1/jobs/{job['id']}/log")

    machine = {"name":"remote", "address":"builder", "systems":["${system}"], "enabled":True, "host_key":"${builtins.concatStringsSep " " (pkgs.lib.take 2 (pkgs.lib.splitString " " keys.snakeOilEd25519PublicKey))}"}
    ${import ./enroll-worker.nix { inherit pkgs; }}
    api("POST", "builders", machine)
    verify_worker()
    api("POST", "repos", {"owner":"test", "name":"project", "url":"git://builder/project", "poll_interval":1})
    main, good, failed = completed("main")
    assert good["status"] == "succeeded" and failed["status"] == "failed", (good, failed)
    assert failed["attempts"] == 1 and failed["reused_from"] is None and failed["publications"] == [], failed
    assert "deterministic-failure-body" in captured(failed)
    original_roots = server.succeed("find /nix/var/nix/gcroots/per-user/muros/latest -type l -printf '%l\\n'")
    assert len(original_roots.splitlines()) == 1, original_roots

    reused = []
    for branch in ["feature/reuse", "feature/chain"]:
        builder.succeed(f"git -C /srv/git/project branch {branch}")
        parent, cached, replay = completed(branch)
        assert parent["tree_hash"] == main["tree_hash"], (parent, main)
        assert cached["status"] == "cached", cached
        assert replay["status"] == "failed" and replay["attempts"] == 0 and replay["builder"] is None, replay
        assert replay["publications"] == [] and replay["error"] == failed["error"], replay
        assert replay["reused_from"]["source_job_id"] == failed["id"], replay
        assert replay["reused_from"]["source_log_id"] == failed["log_id"], replay
        assert replay["log_id"] != failed["log_id"], replay
        text = captured(replay)
        assert "reusing failed result" in text and "deterministic-failure-body" in text, text
        assert len(text.encode()) < 4300, text
        server.succeed(f"curl -fsSN --max-time 10 http://127.0.0.1:8090/api/v1/jobs/{replay['id']}/log/stream | grep 'event: done'")
        reused.append((parent, cached, replay))
    assert server.succeed("find /nix/var/nix/gcroots/per-user/muros/latest -type l -printf '%l\\n'") == original_roots
    server.succeed("! grep zfail /var/lib/murosd/post-builds")
    server.succeed("systemctl kill --kill-whom=all --signal=KILL murosd.service")
    server.wait_until_succeeds("systemctl is-active murosd.service", timeout=30)
    server.wait_until_succeeds("curl -fsS http://127.0.0.1:8090/health", timeout=15)
    parent, sibling, replay = reused[0]
    assert next(j for j in api("GET", f"runs/{parent['id']}/jobs") if j["id"] == replay["id"]) == replay
    api("POST", f"jobs/{replay['id']}/restart")
    _, unchanged, retried = completed(parent["branch"])
    assert unchanged == sibling, (unchanged, sibling)
    assert retried["id"] == replay["id"] and retried["log_id"] != replay["log_id"], retried
    assert retried["attempts"] == 1 and retried["reused_from"] is None, retried
    assert "reusing failed result" not in captured(retried)
    assert "deterministic-failure-body" in captured(retried)
    server.succeed(f"sudo -u postgres psql -tA murosd -c \"SELECT reuse_failures FROM run_policy WHERE id='{parent['id']}'\" | grep '^f$'")
    api("POST", f"runs/{main['id']}/restart")
    _, _, restarted = completed("main")
    assert restarted["id"] != failed["id"] and restarted["attempts"] == 1 and restarted["reused_from"] is None, restarted
    chain = reused[1][2]
    assert "deterministic-failure-body" in captured(chain)
    chain_now = next(j for j in api("GET", f"runs/{reused[1][0]['id']}/jobs") if j["id"] == chain["id"])
    assert chain_now["reused_from"] == chain["reused_from"]

    builder.succeed("cd /srv/git/project; git checkout -b feature/revision; git commit --allow-empty -m 'test:new revision same tree'")
    revision, _, changed = completed("feature/revision")
    assert revision["tree_hash"] == main["tree_hash"] and changed["drv_path"] != failed["drv_path"], (revision, changed)
    assert changed["attempts"] == 1 and changed["reused_from"] is None, changed
    server.succeed("! grep zfail /var/lib/murosd/post-builds")
    server.succeed("printf 'recovered\\n' > /tmp/muros-reuse-fail")
    imported = server.succeed("nix-store --add-fixed sha256 /tmp/muros-reuse-fail").strip()
    assert imported == failed["outputs"]["out"], (imported, failed)
    machine["enabled"] = False
    api("POST", "builders", machine)
    builder.succeed("git -C /srv/git/project branch feature/available main")
    _, _, available = completed("feature/available", "succeeded")
    assert available["status"] == "cached" and available["reused_from"] is None and available["builder"] is None, available
    assert available["outputs"] == [imported] and len(available["publications"]) == 1, available
    server.succeed("grep zfail /var/lib/murosd/post-builds; test ! -s /var/lib/murosd/machines")
    server.succeed("test -z \"$(find /var/lib/murosd/gcroots /nix/var/nix/gcroots/per-user/muros/runs /nix/var/nix/gcroots/per-user/muros/publish -type l)\"")

    machine["enabled"] = True
    api("POST", "builders", machine)
    builder.succeed("mkdir /srv/git/quiet; cd /srv/git/quiet; git init -b main; git config user.name fixture; git config user.email fixture@example.org; cp ../quiet-flake.nix flake.nix; echo 'muros.branches = {\"feature/*\"}; muros.recipe { name = \"checks\" }' > .muros.lua; git add .; git commit -m 'test:quiet build'")
    quiet_repo = api("POST", "repos", {"owner":"test", "name":"quiet", "url":"git://builder/quiet", "poll_interval":1})
    for branch in ["main", "feature/retry"]:
        if branch != "main":
            builder.succeed(f"git -C /srv/git/quiet branch {branch}")
        server.wait_until_succeeds("curl -fsS http://127.0.0.1:8090/api/v1/repos/test/quiet/runs | jq -e 'any(.[]; .branch == \"" + branch + "\" and .status == \"failed\")'", timeout=60)
        parent = next(r for r in api("GET", "repos/test/quiet/runs") if r["branch"] == branch)
        jobs = api("GET", f"runs/{parent['id']}/jobs")
        assert len(jobs) == 1 and jobs[0]["attempts"] == 1 and jobs[0]["reused_from"] is None, jobs
        assert "quiet-body" in captured(jobs[0]) and "reusing failed result" not in captured(jobs[0])
    print("MUROS_TIMEOUT_NOT_REUSED_OK")
  '';
}
