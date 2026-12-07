{ pkgs, package, module }:
let
  keys = import (pkgs.path + "/nixos/tests/ssh-keys.nix") pkgs;
  fixture = pkgs.writeText "flake.nix" ''
    { outputs = { self }: { checks.${pkgs.stdenv.hostPlatform.system}.proof = assert self ? rev; builtins.derivation {
        name = "muros-pipeline-proof"; system = "${pkgs.stdenv.hostPlatform.system}";
        builder = "/bin/sh"; args = [ "-c" "echo hello-from-remote-builder >&2; echo remote-only > $out" ];
    }; }; }
  '';
  slow = pkgs.writeText "slow-flake.nix" ''
    { outputs = _: { checks.${pkgs.stdenv.hostPlatform.system} = {
      proof = builtins.derivation {
        name = "muros-pipeline-proof"; system = "${pkgs.stdenv.hostPlatform.system}";
        builder = "/bin/sh"; args = [ "-c" "echo hello-from-remote-builder >&2; echo remote-only > $out" ];
      };
      zzz = builtins.derivation {
        name = "muros-cancel-proof"; system = "${pkgs.stdenv.hostPlatform.system}";
        builder = "/bin/sh"; args = [ "-c" "echo cancel-start >&2; i=0; while [ $i -lt 1000 ]; do echo log-payload-$i >&2; i=$((i+1)); done; while :; do :; done; echo should-not-finish > $out" ];
      };
      zzzz = builtins.derivation {
        name = "muros-queued-proof"; system = "${pkgs.stdenv.hostPlatform.system}";
        builder = "/bin/sh"; args = [ "-c" "while :; do :; done; echo should-not-finish > $out" ];
      };
    }; }; }
  '';
  heartbeat = pkgs.writeText "heartbeat-flake.nix" ''
    { outputs = _: { checks.${pkgs.stdenv.hostPlatform.system}.zzz = builtins.derivation {
      name = "muros-overall-timeout-proof"; system = "${pkgs.stdenv.hostPlatform.system}";
      builder = "/bin/sh"; args = [ "-c" "while :; do echo heartbeat >&2; i=0; while [ $i -lt 10000 ]; do i=$((i+1)); done; done; echo should-not-finish > $out" ];
    }; }; }
  '';
  discovery = pkgs.writeText "discovery-flake.nix" ''
    { outputs = _: let
      dep = builtins.derivation {
        name = "muros-discovery-dependency"; system = "${pkgs.stdenv.hostPlatform.system}";
        preferLocalBuild = true; builder = "/bin/sh";
        args = [ "-c" "echo dependency > $out" ];
      };
      shared = builtins.derivation {
        name = "muros-discovery-aliases"; system = "${pkgs.stdenv.hostPlatform.system}";
        preferLocalBuild = true; dependency = dep; outputs = [ "out" "dev" ];
        builder = "/bin/sh";
        args = [ "-c" "echo REMOTE_DISCOVERY_ONCE >&2; echo runtime > $out; echo headers > $dev" ];
      };
    in {
      packages.${pkgs.stdenv.hostPlatform.system} = { one = shared; two = shared; };
      checks.${pkgs.stdenv.hostPlatform.system}.smoke = shared;
      apps = throw "applications must not be evaluated";
    }; }
  '';
in pkgs.testers.runNixOSTest {
  name = "muros-pipeline";
  nodes = {
    builder = { ... }: {
      imports = [ (import ./worker-node.nix { inherit keys; }) ];
      specialisation.changed-profile.configuration.services.muros-worker.cores = pkgs.lib.mkForce 3;
      nix.settings = { experimental-features = [ "nix-command" ]; substituters = pkgs.lib.mkForce [ ]; max-jobs = 2; };
      services.openssh.hostKeys = [ { type = "ed25519"; path = "/etc/ssh/test_host_key"; } ];
      systemd.tmpfiles.rules = [ "C /etc/ssh/test_host_key 0600 root root - ${keys.snakeOilEd25519PrivateKey}" ];
      environment.systemPackages = [ pkgs.git pkgs.bash ];
      systemd.services.git-fixture = {
        wantedBy = [ "multi-user.target" ]; path = [ pkgs.git pkgs.coreutils ];
        preStart = ''
          mkdir -p /srv/git/project; cd /srv/git/project
          git init -b main; git config user.name fixture; git config user.email fixture@example.org
          cp ${fixture} flake.nix; echo 'muros.branches = { "feature/*" }; muros.recipe { name = "checks" }' > .muros.lua
          git add .; git commit -m 'test:pipeline fixture'; git branch feature/same-tree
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
        enable = true; inherit package;
        credentials = { token-secret = "/var/lib/muros-token"; builder-key = "/var/lib/muros-ssh"; };
        settings = {
          listen = "127.0.0.1:8090"; polling.spread = "0s";
          eval = { workers = 1; max-memory-size = 128; memory-limit = 512 * 1024 * 1024; };
          build = { max-concurrent = 1; timeout = "20s"; max-silent-time = "8s"; log-cap = "4KiB"; ssh-key-file = "/run/credentials/murosd.service/builder-key"; };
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
    builder.wait_for_unit("sshd.service")
    builder.wait_for_unit("git-fixture.service")
    server.wait_for_unit("murosd.service")
    server.succeed("install -o murosd -g murosd -m 600 /var/lib/muros-token /var/lib/murosd/test-key")
    server.succeed("""printf '[token]\\nhs256-secret-file = "/var/lib/murosd/test-key"\\n' > /var/lib/murosd/adm.toml""")
    token = server.succeed("muros admin -f /var/lib/murosd/adm.toml make-token --sub test --admin '*/*'").strip()
    cli = "MUROS_CONFIG=/tmp/muros-cli.toml muros"
    server.succeed(cli + " login fixture http://127.0.0.1:8090 " + shlex.quote(token))

    def api(method, path, body=None):
        server.succeed("printf %s " + shlex.quote(json.dumps(body)) + " > /tmp/request.json")
        text = server.succeed(f"curl -fsS -X {method} -H 'Authorization: Bearer {token}' -H 'Content-Type: application/json' --data-binary @/tmp/request.json http://127.0.0.1:8090/api/v1/{path}")
        return json.loads(text) if text.strip() else None

    ${import ./enroll-worker.nix { inherit pkgs; }}
    api("POST", "builders", {"name": "remote", "address": "builder", "systems": ["${pkgs.stdenv.hostPlatform.system}"], "jobs": 2, "enabled": True, "host_key": "${builtins.concatStringsSep " " (pkgs.lib.take 2 (pkgs.lib.splitString " " keys.snakeOilEd25519PublicKey))}"})
    verify_worker()
    api("POST", "repos", {"owner": "test", "name": "project", "url": "git://builder/project", "poll_interval": 1})
    server.wait_until_succeeds("""curl -fsS http://127.0.0.1:8090/api/v1/runs | jq -e 'length == 2 and all(.[]; .status == "succeeded" or .status == "failed")'""", timeout=90)
    runs = api("GET", "runs")
    for run in runs:
        jobs = api("GET", f"runs/{run['id']}/jobs")
        print(jobs)
        assert run["status"] == "succeeded", run
        shown = json.loads(server.succeed(cli + f" run show {run['id']}"))
        assert shown["run"]["id"] == run["id"] and shown["jobs"] == jobs
        server.succeed(cli + f" run watch {run['id']} > /tmp/cli-success.json")
        assert len(jobs) == 1 and jobs[0]["status"] in ("succeeded", "cached"), jobs
        server.succeed(f"curl -fsS http://127.0.0.1:8090/api/v1/jobs/{jobs[0]['id']}/log > /tmp/build-log")
        if jobs[0]["status"] == "succeeded":
            print(server.succeed("cat /tmp/build-log"))
            server.succeed("grep hello-from-remote-builder /tmp/build-log")
        builder.succeed("nix path-info " + shlex.quote(jobs[0]["outputs"][0]))
    all_jobs = [api("GET", f"runs/{run['id']}/jobs")[0] for run in runs]
    assert sum(j["status"] == "succeeded" for j in all_jobs) == 1, all_jobs
    assert sum(j["status"] == "cached" for j in all_jobs) == 1, all_jobs
    for job in all_jobs:
        attempts = api("GET", f"jobs/{job['id']}/attempts")
        assert len(attempts) == 1 and attempts[0]["status"] == "succeeded" and attempts[0]["observations_complete"], attempts
        records = api("GET", f"attempts/{attempts[0]['id']}/observations")["records"]
        executed = [record for record in records if record["kind"] == "execution"]
        if job["status"] == "succeeded":
            assert len(executed) == 1 and executed[0]["derivation"] == job["drv_path"] and executed[0]["endpoint"] == "ssh-ng://nix-ssh@builder", records
            assert attempts[0]["dispatch"]["selected_candidate"] == "remote", attempts
        else:
            assert executed == [] and attempts[0]["mode"] == "substitute_only", records
    server.succeed("grep 'max-jobs = 0' /etc/nix/nix.conf")
    server.succeed("test -z \"$(find /var/lib/murosd/gcroots /nix/var/nix/gcroots/per-user/muros/runs -type l -print)\"")
    old_roots = server.succeed("find /nix/var/nix/gcroots/per-user/muros/latest -type l -printf '%l\\n'")
    assert len(old_roots.strip().splitlines()) == 1, old_roots
    server.succeed("nix-store --gc")
    server.succeed("nix path-info " + shlex.quote(all_jobs[0]["outputs"][0]))

    builder.succeed("cp ${slow} /srv/git/project/flake.nix; cd /srv/git/project; git add flake.nix; git commit -m 'test:cancel fixture'")
    server.wait_until_succeeds("""curl -fsS http://127.0.0.1:8090/api/v1/runs | jq -e 'any(.[]; .status == "building")'""", timeout=90)
    running = next(r for r in api("GET", "runs") if r["status"] == "building")
    job = next(j for j in api("GET", f"runs/{running['id']}/jobs") if j["attr"].endswith(".zzz"))
    server.wait_until_succeeds(f"curl -fsS http://127.0.0.1:8090/api/v1/jobs/{job['id']}/log | grep log-payload-999", timeout=30)
    server.succeed(f"curl -fsSN http://127.0.0.1:8090/api/v1/jobs/{job['id']}/log/stream > /tmp/events & echo $! > /tmp/watcher")
    server.succeed(f"(status=0; {cli} run watch {running['id']} --interval 100ms || status=$?; echo $status > /tmp/cli-watch-status) > /tmp/cli-watch.json 2>/tmp/cli-watch.err & echo $! > /tmp/cli-watch-pid")
    server.succeed(f"(status=0; {cli} log {job['id']} --follow || status=$?; echo $status > /tmp/cli-log-status) > /tmp/cli-log 2>/tmp/cli-log.err & echo $! > /tmp/cli-log-pid")
    server.wait_until_succeeds("grep building /tmp/cli-watch.json; grep log-payload-999 /tmp/cli-log", timeout=15)
    builder.wait_until_succeeds("ps -eo user= | grep -E '^[[:space:]]*nixbld[0-9]+[[:space:]]*$'", timeout=15)
    queued = api("GET", f"runs/{running['id']}/jobs")
    assert sum(j["status"] == "building" for j in queued) == 1, queued
    assert next(j for j in queued if j["attr"].endswith(".zzzz"))["attempts"] == 0, queued
    server.succeed(cli + f" run cancel {running['id']}")
    server.wait_until_succeeds(f"curl -fsS http://127.0.0.1:8090/api/v1/runs/{running['id']}/jobs | jq -e 'all(.[]; .status == \"skipped\" or .status == \"cached\")'", timeout=30)
    builder.wait_until_succeeds("! ps -eo user= | grep -E '^[[:space:]]*nixbld[0-9]+[[:space:]]*$'", timeout=30)
    server.wait_until_succeeds("grep 'event: done' /tmp/events", timeout=15)
    server.wait_until_succeeds("test $(cat /tmp/cli-watch-status) = 3; test $(cat /tmp/cli-log-status) = 0", timeout=15)
    server.succeed("grep cancelled /tmp/cli-watch.json; grep cancelled /tmp/cli-log")
    captured = server.succeed(f"curl -fsS http://127.0.0.1:8090/api/v1/jobs/{job['id']}/log")
    assert "cancel-start" in captured and "log truncated" in captured and "cancelled" in captured, captured
    assert len(captured.encode()) < 4300
    cancelled_attempts = api("GET", f"jobs/{job['id']}/attempts")
    assert len(cancelled_attempts) == 1 and cancelled_attempts[0]["status"] == "cancelled", cancelled_attempts
    cancelled_records = api("GET", f"attempts/{cancelled_attempts[0]['id']}/observations")["records"]
    assert any(record["kind"] == "execution" and record["derivation"] == job["drv_path"] for record in cancelled_records), cancelled_records
    assert server.succeed("find /nix/var/nix/gcroots/per-user/muros/latest -type l -printf '%l\\n'") == old_roots
    server.succeed("test -z \"$(find /var/lib/murosd/gcroots /nix/var/nix/gcroots/per-user/muros/runs -type l -print)\"")

    before = api("GET", f"runs/{running['id']}/jobs")
    siblings = [j for j in before if j["id"] != job["id"]]
    server.succeed("nix-store --delete " + shlex.quote(job["drv_path"]))
    server.fail("nix path-info " + shlex.quote(job["drv_path"]))
    api("POST", f"jobs/{job['id']}/restart")
    server.wait_until_succeeds(f"curl -fsS http://127.0.0.1:8090/api/v1/runs/{running['id']}/jobs | jq -e 'any(.[]; .id == \"{job['id']}\" and .status == \"building\" and .attempts == 1)'", timeout=30)
    server.wait_until_succeeds(f"curl -fsS http://127.0.0.1:8090/api/v1/jobs/{job['id']}/log | grep log-payload-999", timeout=30)
    after = api("GET", f"runs/{running['id']}/jobs")
    assert [j for j in after if j["id"] != job["id"]] == siblings, (before, after)
    assert next(j for j in after if j["id"] == job["id"])["log_id"] != next(j for j in before if j["id"] == job["id"])["log_id"]
    server.succeed("nix path-info " + shlex.quote(job["drv_path"]))
    latest_dir = server.succeed("find /nix/var/nix/gcroots/per-user/muros/latest -mindepth 2 -maxdepth 2 -type d").strip()
    server.succeed(f"ln -s {shlex.quote(all_jobs[0]['outputs'][0])} {shlex.quote(latest_dir + '/uncommitted-0')}")
    server.succeed("mkdir -p /var/lib/murosd/gcroots/deleted-run /nix/var/nix/gcroots/per-user/muros/runs/deleted-run /nix/var/nix/gcroots/per-user/muros/latest/deleted-repo/unknown")
    for directory in ["/var/lib/murosd/gcroots/deleted-run", "/nix/var/nix/gcroots/per-user/muros/runs/deleted-run", "/nix/var/nix/gcroots/per-user/muros/latest/deleted-repo/unknown"]:
        server.succeed(f"ln -s {shlex.quote(all_jobs[0]['outputs'][0])} {directory}/orphan")
    server.succeed("chown -hR murosd:murosd /var/lib/murosd/gcroots/deleted-run /nix/var/nix/gcroots/per-user/muros/runs/deleted-run /nix/var/nix/gcroots/per-user/muros/latest/deleted-repo")
    server.succeed("systemctl kill --kill-whom=all --signal=KILL murosd.service")
    server.wait_until_succeeds("systemctl is-active murosd.service", timeout=30)
    server.wait_until_succeeds(f"curl -fsS http://127.0.0.1:8090/api/v1/jobs/{job['id']}/attempts | jq -e 'length == 3'", timeout=60)
    recovered_attempts = api("GET", f"jobs/{job['id']}/attempts")
    assert recovered_attempts[1]["status"] == "interrupted" and not recovered_attempts[1]["observations_complete"], recovered_attempts
    requeued = next(j for j in api("GET", f"runs/{running['id']}/jobs") if j["id"] == job["id"])
    assert requeued["status"] in ("queued", "building") and requeued["error"] is None, requeued
    assert api("GET", f"runs/{running['id']}")["status"] == "building"
    server.wait_until_succeeds(f"curl -fsS http://127.0.0.1:8090/api/v1/jobs/{job['id']}/attempts | jq -e 'length == 3 and .[2].status == \"running\"'", timeout=60)
    server.succeed("systemctl restart murosd.service")
    server.wait_until_succeeds("curl -fsS http://127.0.0.1:8090/health", timeout=30)
    server.wait_until_succeeds(f"curl -fsS http://127.0.0.1:8090/api/v1/jobs/{job['id']}/attempts | jq -e 'length == 4'", timeout=60)
    stopped_attempts = api("GET", f"jobs/{job['id']}/attempts")
    assert stopped_attempts[2]["status"] == "interrupted", stopped_attempts
    stopped = next(j for j in api("GET", f"runs/{running['id']}/jobs") if j["id"] == job["id"])
    assert stopped["status"] in ("queued", "building") and stopped["error"] is None, stopped
    assert api("GET", f"runs/{running['id']}")["status"] == "building", "a graceful stop requeues instead of failing"
    assert api("GET", f"attempts/{cancelled_attempts[0]['id']}/observations")["records"] == cancelled_records
    server.succeed(cli + f" run cancel {running['id']}")
    server.wait_until_succeeds(f"curl -fsS http://127.0.0.1:8090/api/v1/runs/{running['id']} | jq -e '.status == \"cancelled\"'", timeout=30)
    server.succeed(f"status=0; {cli} run watch {running['id']} > /tmp/cli-cancelled.json || status=$?; test $status = 3")
    recovered = api("GET", f"runs/{running['id']}/jobs")
    assert [j for j in recovered if j["id"] != job["id"]] == siblings, recovered
    builder.wait_until_succeeds("! ps -eo user= | grep -E '^[[:space:]]*nixbld[0-9]+[[:space:]]*$'", timeout=30)
    server.succeed(f"curl -fsSN --max-time 10 http://127.0.0.1:8090/api/v1/jobs/{job['id']}/log/stream | grep 'event: done'")
    assert server.succeed("find /nix/var/nix/gcroots/per-user/muros/latest -type l -printf '%l\\n'") == old_roots
    server.succeed("test ! -e /var/lib/murosd/gcroots/deleted-run; test ! -e /nix/var/nix/gcroots/per-user/muros/runs/deleted-run; test ! -e /nix/var/nix/gcroots/per-user/muros/latest/deleted-repo")
    server.succeed(f"test ! -L {shlex.quote(latest_dir + '/uncommitted-0')}")
    server.wait_until_succeeds("test -z \"$(find /var/lib/murosd/gcroots /nix/var/nix/gcroots/per-user/muros/runs -type l -print)\"")
    api("POST", f"jobs/{job['id']}/restart")
    server.wait_until_succeeds(f"curl -fsS http://127.0.0.1:8090/api/v1/runs/{running['id']} | jq -e '.status == \"failed\"'", timeout=40)
    timed_out = next(j for j in api("GET", f"runs/{running['id']}/jobs") if j["id"] == job["id"])
    assert timed_out["status"] == "failed" and timed_out["attempts"] == 1, timed_out
    assert "silent" in timed_out["error"] or "silence" in timed_out["error"], timed_out
    timeout_attempts = api("GET", f"jobs/{job['id']}/attempts")
    assert len(timeout_attempts) == 5 and timeout_attempts[4]["status"] == "failed", timeout_attempts
    assert 5000 <= timed_out["finished_at"] - timed_out["started_at"] < 20000, timed_out
    assert server.succeed("find /nix/var/nix/gcroots/per-user/muros/latest -type l -printf '%l\\n'") == old_roots

    builder.succeed("cp ${heartbeat} /srv/git/project/flake.nix; cd /srv/git/project; git add flake.nix; git commit -m 'test:overall timeout'")
    revision = builder.succeed("git -C /srv/git/project rev-parse HEAD").strip()
    server.wait_until_succeeds(f"curl -fsS http://127.0.0.1:8090/api/v1/runs | jq -e 'any(.[]; .commit == \"{revision}\" and .status == \"failed\")'", timeout=60)
    total_run = next(r for r in api("GET", "runs") if r["commit"] == revision)
    total_job = api("GET", f"runs/{total_run['id']}/jobs")[0]
    assert total_job["status"] == "failed" and total_job["attempts"] == 1, total_job
    assert "timed out" in total_job["error"] and "silence" not in total_job["error"], total_job
    assert 17000 <= total_job["finished_at"] - total_job["started_at"] < 30000, total_job
    server.succeed(f"curl -fsS http://127.0.0.1:8090/api/v1/jobs/{total_job['id']}/log | grep heartbeat")
    builder.wait_until_succeeds("! ps -eo user= | grep -E '^[[:space:]]*nixbld[0-9]+[[:space:]]*$'", timeout=30)
    assert server.succeed("find /nix/var/nix/gcroots/per-user/muros/latest -type l -printf '%l\\n'") == old_roots
    server.wait_until_succeeds("test -z \"$(find /var/lib/murosd/gcroots /nix/var/nix/gcroots/per-user/muros/runs -type l -print)\"")
    server.succeed(cli + f" run restart {total_run['id']}")
    server.wait_until_succeeds(f"curl -fsS http://127.0.0.1:8090/api/v1/runs/{total_run['id']}/jobs | jq -e 'any(.[]; .status == \"building\" and .attempts == 1 and .id != \"{total_job['id']}\")'", timeout=30)
    total_job = api("GET", f"runs/{total_run['id']}/jobs")[0]
    server.wait_until_succeeds(f"curl -fsS http://127.0.0.1:8090/api/v1/jobs/{total_job['id']}/log | grep heartbeat", timeout=30)
    builder.wait_until_succeeds("ps -eo user= | grep -E '^[[:space:]]*nixbld[0-9]+[[:space:]]*$'", timeout=15)
    api("DELETE", "repos/test/project")
    server.succeed("test -z \"$(find /nix/var/nix/gcroots/per-user/muros/latest -type l -print)\"")
    builder.wait_until_succeeds("! ps -eo user= | grep -E '^[[:space:]]*nixbld[0-9]+[[:space:]]*$'", timeout=30)
    server.wait_until_succeeds("test -z \"$(find /var/lib/murosd/gcroots /nix/var/nix/gcroots/per-user/muros/runs -type l -print)\"")
    server.succeed("nix-store --gc")
    server.fail("nix path-info " + shlex.quote(all_jobs[0]["outputs"][0]))
    server.succeed("systemctl restart murosd.service")
    server.wait_for_unit("murosd.service")
    server.succeed("test -z \"$(find /nix/var/nix/gcroots/per-user/muros -type l -print)\"")
    builder.succeed("mkdir /srv/git/discovery; cd /srv/git/discovery; git init -b main; git config user.name fixture; git config user.email fixture@example.org; cp ${discovery} flake.nix; git add flake.nix; git commit -m 'test:automatic discovery'; chmod -R a+rX .")
    api("POST", "repos", {"owner": "test", "name": "discovery", "url": "git://builder/discovery", "poll_interval": 1})
    revision = builder.succeed("git -C /srv/git/discovery rev-parse HEAD").strip()
    server.wait_until_succeeds(f"curl -fsS http://127.0.0.1:8090/api/v1/runs | jq -e 'any(.[]; .commit == \"{revision}\" and (.status == \"succeeded\" or .status == \"failed\"))'", timeout=90)
    discovered = next(r for r in api("GET", "runs") if r["commit"] == revision)
    assert discovered["status"] == "succeeded", discovered
    jobs = api("GET", f"runs/{discovered['id']}/jobs")
    assert len(jobs) == 3 and sum(j["status"] == "succeeded" for j in jobs) == 1, jobs
    assert sum(j["status"] == "cached" for j in jobs) == 2, jobs
    assert all(len(j["outputs"]) == 2 for j in jobs), jobs
    built = next(job for job in jobs if job["status"] == "succeeded")
    attempt = api("GET", f"jobs/{built['id']}/attempts")[0]
    execution = [row for row in api("GET", f"attempts/{attempt['id']}/observations")["records"] if row["kind"] == "execution"]
    assert len(execution) == 2 and all(row["endpoint"] == "ssh-ng://nix-ssh@builder" and row["authorized"] for row in execution), execution
    assert len({j["drv_path"] for j in jobs}) == 1, jobs
    logs = [server.succeed(cli + f" log {j['id']}") for j in jobs]
    assert sum(log.count("REMOTE_DISCOVERY_ONCE") for log in logs) == 1, logs
    for output in jobs[0]["outputs"]:
        builder.succeed("nix path-info " + shlex.quote(output))
    manifests = json.loads(server.succeed(cli + f" run manifests {discovered['id']}"))
    assert len(manifests) == 1, manifests
    manifest = manifests[0]["content"]
    assert manifest["revision"] == revision and len(manifest["jobs"]) == 3, manifest
    assert sum(j["alias_of"] is not None for j in manifest["jobs"]) == 2, manifest
    assert all(j["blocked_reason"] is None and set(j["named_outputs"]) == {"out", "dev"} for j in manifest["jobs"]), manifest
    builder.succeed("cd /srv/git/discovery; printf '%s' '{ outputs = _: {}; }' > flake.nix; git add flake.nix; git commit -m 'test:empty discovery'")
    empty_revision = builder.succeed("git -C /srv/git/discovery rev-parse HEAD").strip()
    server.wait_until_succeeds(f"curl -fsS http://127.0.0.1:8090/api/v1/runs | jq -e 'any(.[]; .commit == \"{empty_revision}\" and .status == \"failed\")'", timeout=60)
    empty = next(r for r in api("GET", "runs") if r["commit"] == empty_revision)
    assert "no buildable derivations" in empty["error"], empty
    assert api("GET", f"runs/{empty['id']}/jobs") == []
    assert api("GET", f"runs/{empty['id']}/manifests")[0]["content"]["empty_reason"] == "selection contains no buildable derivations"
    builder.succeed("/run/current-system/specialisation/changed-profile/bin/switch-to-configuration test", timeout=120)
    builder.succeed("mkdir /srv/git/profile; cd /srv/git/profile; git init -b main; git config user.name fixture; git config user.email fixture@example.org; sed 's/muros-pipeline-proof/muros-profile-change-proof/g' ${fixture} > flake.nix; git add flake.nix; git commit -m 'test:profile binding'; chmod -R a+rX .")
    api("POST", "repos", {"owner":"test","name":"profile","url":"git://builder/profile","poll_interval":3600})
    server.wait_until_succeeds("curl -fsS http://127.0.0.1:8090/api/v1/repos/test/profile/runs | jq -e 'length == 1 and .[0].status == \"failed\"'", timeout=60)
    profile_run = api("GET", "repos/test/profile/runs")[0]
    rejected = api("GET", f"runs/{profile_run['id']}/jobs")[0]
    assert "profile changed" in rejected["error"] and rejected["attempts"] == 1, rejected
    assert not api("GET", "builders/remote/capabilities")[0]["ready"]
    rejected_attempt = api("GET", f"jobs/{rejected['id']}/attempts")[0]
    assert api("GET", f"attempts/{rejected_attempt['id']}/observations")["records"] == []
    verify_worker()
    api("POST", f"jobs/{rejected['id']}/restart")
    server.wait_until_succeeds(f"curl -fsS http://127.0.0.1:8090/api/v1/runs/{profile_run['id']}/jobs | jq -e '.[0].status == \"succeeded\"'", timeout=60)
    retried = api("GET", f"jobs/{rejected['id']}/attempts")
    assert len(retried) == 2 and retried[0]["id"] != retried[1]["id"], retried
    assert retried[1]["dispatch"]["candidates"][0]["profile"]["cores"] == 3, retried
    builder.succeed("mkdir /srv/git/offline; cd /srv/git/offline; git init -b main; git config user.name fixture; git config user.email fixture@example.org; sed 's/muros-pipeline-proof/muros-offline-proof/g' ${fixture} > flake.nix; git add flake.nix; git commit -m 'test:offline worker'; chmod -R a+rX .")
    builder.succeed("iptables -I INPUT -p tcp --dport 22 -j REJECT; ip6tables -I INPUT -p tcp --dport 22 -j REJECT")
    api("POST", "repos", {"owner":"test","name":"offline","url":"git://builder/offline","poll_interval":3600})
    server.wait_until_succeeds("curl -fsS http://127.0.0.1:8090/api/v1/repos/test/offline/runs | jq -e 'length == 1 and .[0].status == \"failed\"'", timeout=60)
    offline_run = api("GET", "repos/test/offline/runs")[0]
    offline_job = api("GET", f"runs/{offline_run['id']}/jobs")[0]
    offline_attempts = api("GET", f"jobs/{offline_job['id']}/attempts")
    assert offline_job["attempts"] == 2 and len(offline_attempts) == 2 and all(row["status"] == "failed" for row in offline_attempts), (offline_job, offline_attempts)
    assert all(api("GET", f"attempts/{row['id']}/observations")["records"] == [] for row in offline_attempts)
    builder.succeed("iptables -D INPUT -p tcp --dport 22 -j REJECT; ip6tables -D INPUT -p tcp --dport 22 -j REJECT")
    registration = api("GET", "builders")[0]
    for field in ["id", "last_check", "last_error"]:
        del registration[field]
    registration["enabled"] = False
    api("POST", "builders", registration)
    api("POST", f"jobs/{offline_job['id']}/restart")
    server.wait_until_succeeds(f"curl -fsS http://127.0.0.1:8090/api/v1/runs/{offline_run['id']}/jobs | jq -e '.[0].status == \"failed\"'", timeout=30)
    revoked_attempts = api("GET", f"jobs/{offline_job['id']}/attempts")
    assert len(revoked_attempts) == 3 and revoked_attempts[2]["dispatch"] is None, revoked_attempts
    assert api("GET", f"attempts/{revoked_attempts[2]['id']}/observations")["records"] == []
    registration["enabled"] = True
    api("POST", "builders", registration)
    api("POST", f"jobs/{offline_job['id']}/restart")
    server.wait_until_succeeds(f"curl -fsS http://127.0.0.1:8090/api/v1/runs/{offline_run['id']}/jobs | jq -e '.[0].status == \"succeeded\"'", timeout=60)
    restored_attempts = api("GET", f"jobs/{offline_job['id']}/attempts")
    assert len(restored_attempts) == 4 and restored_attempts[3]["observations_complete"], restored_attempts
    print("MUROS_DISPATCH_RETRY_OK bounded-transport-retry disabled-worker fresh-snapshot")
    print("MUROS_ATTEMPT_PROVENANCE_OK actual-worker dependency cached-alias profile-drift explicit-reprobe history")
    print("MUROS_DISCOVERY_MANIFEST_OK aliases named-outputs prefer-local dependency empty-selection")
    print("MUROS_CLI_PIPELINE_OK")
  '';
}
