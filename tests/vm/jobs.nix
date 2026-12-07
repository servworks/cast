{ pkgs, package, module }:
let
  keys = import (pkgs.path + "/nixos/tests/ssh-keys.nix") pkgs;
  system = pkgs.stdenv.hostPlatform.system;
  flake = pkgs.writeText "flake.nix" ''
    {
      inputs.nixpkgs.url = "path:${pkgs.path}";
      outputs = { nixpkgs, ... }: let pkgs = nixpkgs.legacyPackages.${system}; in {
        devShells.${system}.ci = pkgs.mkShell { packages = [ pkgs.hello ]; };
        packages.${system}.greeting = builtins.derivation { name = "greeting"; system = "${system}"; builder = "/bin/sh"; args = [ "-c" "echo hi-from-recipe > $out" ]; };
      };
    }
  '';
  config = pkgs.writeText "muros.lua" ''
    local muros = require("muros")
    muros.defaults = { timeout = "5m" }
    muros.recipe { name = "greeting", attribute = "packages.${system}.greeting" }
    muros.job {
      name = "greet",
      shell = ".#ci",
      artifacts = { "out/**" },
      run = "test \"$(cat marker)\" = from-repository; hello; git --version; curl --version > /dev/null; id -u > /dev/stderr; mkdir -p out; echo artifact-content > out/greeting.txt; cp \"$(command -v hello)\" out/hello; echo job-finished",
    }
    muros.job {
      name = "report",
      needs = { "greet" },
      packages = { "hello" },
      run = "test \"$(cat .muros/needs/greet/out/greeting.txt)\" = artifact-content; echo report-read-artifact",
    }
    muros.job { name = "cleanup", needs = { "greet" }, when = "always", run = "echo cleanup-ran" }
    muros.job { name = "notify", needs = { "greet" }, when = "failure", run = "echo should-not-run" }
    muros.job { name = "flaky", optional = true, run = "exit 7" }
    muros.job { name = "isolated", network = false, resources = { memory = "256M", cpus = 1 },
      run = "! curl -sS --max-time 3 http://server:8090/health; echo memory=$(cat /sys/fs/cgroup$(cut -d: -f3 /proc/self/cgroup)/memory.max); echo cpu=$(cat /sys/fs/cgroup$(cut -d: -f3 /proc/self/cgroup)/cpu.max)" }
    muros.job { name = "needs-gpu", labels = { "gpu" }, optional = true, run = "true" }
    for _, name in ipairs({ "serial-a", "serial-b" }) do
      muros.job { name = name, concurrency = "serial", cancel = false,
        run = "echo start=$(date +%s%N); sleep 3; echo end=$(date +%s%N)" }
    end
    muros.job {
      name = "cached",
      cache = { key = "deps-" .. string.sub(muros.files.hash("marker"), 1, 12), paths = { "target" } },
      run = "if [ -f target/stamp ]; then echo cache-hit; else echo cache-miss; fi; mkdir -p target; echo stamp > target/stamp",
    }
    muros.job {
      name = "scripted",
      needs = { "greet", "greeting" },
      packages = { "hello" },
      run = function(step)
        step.group("hello", function() step.sh("hello") end)
        assert(step.capture("cat " .. step.inputs.greeting.out) == "hi-from-recipe")
        local greeting = step.capture("cat .muros/needs/greet/out/greeting.txt")
        assert(greeting == "artifact-content", greeting)
        assert(step.needs.greet.status == "succeeded")
        step.set("greeting", greeting)
        step.artifact("bundle", { "marker" })
        step.emit("release", { tag = "v1", commit = step.context.commit })
      end,
    }
    muros.job { name = "bundled", needs = { "scripted" }, run = "test \"$(cat .muros/needs/scripted/bundle/marker)\" = from-repository" }
    if muros.files.exists("sleep") then
      muros.job { name = "sleeper", run = "sleep 300" }
    end
    if muros.files.exists("fail") then
      muros.job { name = "broken", packages = { "hello" }, run = "echo before-failure; exit 3" }
      muros.job { name = "after", needs = { "broken" }, run = "echo should-not-run" }
    end
  '';
  shells = [
    (pkgs.mkShell { packages = [ pkgs.hello ]; }).inputDerivation
    (pkgs.mkShell { packages = map (name: pkgs.${name}) [ "bash" "coreutils" "findutils" "gnugrep" "gnused" "gnutar" "gzip" "git" "curl" "hello" ]; }).inputDerivation
  ];
in pkgs.testers.runNixOSTest {
  name = "muros-jobs";
  nodes = {
    builder = { ... }: {
      imports = [ (import ./worker-node.nix { inherit keys; }) ];
      services.muros-worker.jobs = { enable = true; cacheSize = "100M"; };
      nix.settings = { experimental-features = [ "nix-command" ]; substituters = pkgs.lib.mkForce [ ]; max-jobs = 2; };
      services.openssh.hostKeys = [ { type = "ed25519"; path = "/etc/ssh/test_host_key"; } ];
      systemd.tmpfiles.rules = [ "C /etc/ssh/test_host_key 0600 root root - ${keys.snakeOilEd25519PrivateKey}" ];
      system.extraDependencies = shells;
      environment.systemPackages = [ pkgs.git ];
      systemd.services.git-fixture = {
        wantedBy = [ "multi-user.target" ]; path = [ pkgs.git pkgs.coreutils ];
        preStart = ''
          mkdir -p /srv/git/project
          cd /srv/git/project
          git init -b main
          git config user.name fixture
          git config user.email fixture@example.org
          git config commit.gpgsign false
          cp ${flake} flake.nix
          cp ${config} .muros.lua
          echo from-repository > marker
          git add .
          git commit -m 'test:job fixture'
          chmod -R a+rX /srv/git
        '';
        serviceConfig.ExecStart = "${pkgs.git}/bin/git daemon --reuseaddr --export-all --base-path=/srv/git /srv/git";
      };
      networking.firewall.allowedTCPPorts = [ 9418 ];
      virtualisation.memorySize = 2048;
      virtualisation.diskSize = 4096;
    };
    server = { ... }: {
      imports = [ module ];
      services.murosd = {
        enable = true; inherit package;
        credentials = { token-secret = "/var/lib/muros-token"; builder-key = "/var/lib/muros-ssh"; };
        settings = {
          listen = "127.0.0.1:8090"; polling.spread = "0s";
          eval = { workers = 1; max-memory-size = 1024; memory-limit = 1536 * 1024 * 1024; };
          build = { max-concurrent = 2; ssh-key-file = "/run/credentials/murosd.service/builder-key"; };
          token.hs256-secret-file = "/run/credentials/murosd.service/token-secret";
        };
      };
      system.extraDependencies = [ pkgs.path ] ++ shells;
      systemd.services.murosd.environment.RUST_LOG = "muros_server=debug,murosd=info";
      systemd.tmpfiles.rules = [
        "f /var/lib/muros-token 0600 murosd murosd - 01234567890123456789012345678901"
        "C /var/lib/muros-ssh 0600 murosd murosd - ${keys.snakeOilPrivateKey}"
      ];
      nix.settings.substituters = pkgs.lib.mkForce [ ];
      environment.systemPackages = [ package pkgs.jq ];
      virtualisation.memorySize = 3072;
      virtualisation.diskSize = 4096;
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

    def api(method, path, body=None):
        command = f"curl -fsS -X {method} -H 'Authorization: Bearer {token}' -H 'Content-Type: application/json'"
        if body is not None:
            command += " --data-binary " + shlex.quote(json.dumps(body))
        text = server.succeed(command + " http://127.0.0.1:8090/api/v1/" + path)
        return json.loads(text) if text.strip() else None

    def finished(commit, status):
        expression = 'any(.[]; .commit == "' + commit + '" and .status == "' + status + '")'
        try:
            server.wait_until_succeeds("curl -fsS http://127.0.0.1:8090/api/v1/runs | jq -e " + shlex.quote(expression), timeout=600)
        except Exception:
            for current in api("GET", "runs"):
                print("RUN", json.dumps({key: current[key] for key in ["id", "commit", "status", "error"]}))
                print(server.succeed(f"curl -fsS http://127.0.0.1:8090/api/v1/runs/{current['id']}/log || true")[-4000:])
                for row in api("GET", f"runs/{current['id']}/jobs"):
                    print("JOB", json.dumps({key: row.get(key) for key in ["attr", "status", "error", "builder"]}))
            raise
        return next(run for run in api("GET", "runs") if run["commit"] == commit)

    ${import ./enroll-worker.nix { inherit pkgs; }}
    api("POST", "builders", {"name": "remote", "address": "builder", "systems": ["${system}"],
        "jobs": 2, "enabled": True, "host_key": "${builtins.concatStringsSep " " (pkgs.lib.take 2 (pkgs.lib.splitString " " keys.snakeOilEd25519PublicKey))}"})
    verify_worker()
    api("POST", "repos", {"owner": "test", "name": "jobs", "url": "git://builder/project", "poll_interval": 1})
    head = builder.succeed("git -C /srv/git/project rev-parse HEAD").strip()
    run = finished(head, "succeeded")
    jobs = api("GET", f"runs/{run['id']}/jobs")
    greet = next(job for job in jobs if job["attr"] == "@job::greet")
    environment = next(job for job in jobs if job["attr"] == "@env::greet")
    assert greet["status"] == "succeeded" and greet["builder"] == "remote", greet
    policy = api("GET", "builders/remote/policy")
    assert policy["job_probe"]["ok"] is True and policy["slots"] == 2, policy
    assert 61184 <= policy["job_probe"]["report"]["uid"] <= 65519, policy
    assert environment["status"] in ("succeeded", "cached"), environment
    output = server.succeed(f"curl -fsS http://127.0.0.1:8090/api/v1/jobs/{greet['id']}/log")
    assert "Hello, world!" in output and "job-finished" in output, output
    assert "need /nix/store on the target host, such as out/hello" in output, output
    uid = int(next(line for line in output.splitlines() if line.strip().isdigit()))
    assert 61184 <= uid <= 65519, uid
    builder.succeed("test -z \"$(systemctl list-units --all --plain --no-legend 'muros-job-*')\"")
    manifest = api("GET", f"runs/{run['id']}/manifests")[0]["content"]
    assert manifest["inputs"][0].get("generated_lock_sha256"), manifest["inputs"]
    by_name = {job["attr"]: job for job in jobs}
    assert by_name["@job::report"]["status"] == "succeeded", by_name["@job::report"]
    assert by_name["@job::cleanup"]["status"] == "succeeded", by_name["@job::cleanup"]
    assert by_name["@job::notify"]["status"] == "unneeded", by_name["@job::notify"]
    assert by_name["@job::flaky"]["status"] == "failed", by_name["@job::flaky"]
    stored = api("GET", f"jobs/{greet['id']}/artifacts")
    assert [item["name"] for item in stored] == ["greet"] and stored[0]["files"] == 2, stored
    assert stored[0]["nix_linked"] == ["out/hello"], stored
    server.succeed(f"curl -fsS -o /tmp/greet.tar http://127.0.0.1:8090/api/v1/jobs/{greet['id']}/artifacts/greet")
    server.succeed("tar -xOf /tmp/greet.tar out/greeting.txt | grep artifact-content")
    report = server.succeed(f"curl -fsS http://127.0.0.1:8090/api/v1/jobs/{by_name['@job::report']['id']}/log")
    def job_log(job):
        return server.succeed(f"curl -fsS http://127.0.0.1:8090/api/v1/jobs/{job['id']}/log")
    def window(job):
        text = job_log(job)
        values = dict(line.split("=", 1) for line in text.splitlines() if line.startswith(("start=", "end=")))
        return int(values["start"]), int(values["end"])
    first, second = sorted([window(by_name["@job::serial-a"]), window(by_name["@job::serial-b"])])
    assert first[1] <= second[0], (first, second)
    isolated = job_log(by_name["@job::isolated"])
    assert by_name["@job::isolated"]["status"] == "succeeded" and "memory=268435456" in isolated and "cpu=100000 100000" in isolated, isolated
    assert by_name["@job::needs-gpu"]["status"] == "failed" and "gpu" in by_name["@job::needs-gpu"]["error"], by_name["@job::needs-gpu"]
    first_cache = job_log(by_name["@job::cached"])
    assert "cache-miss" in first_cache and "saved cache deps-" in first_cache, first_cache
    assert "report-read-artifact" in report, report
    scripted = by_name["@job::scripted"]
    assert scripted["status"] == "succeeded", scripted
    output = server.succeed(f"curl -fsS http://127.0.0.1:8090/api/v1/jobs/{scripted['id']}/log")
    assert "[muros: begin hello]" in output and "Hello, world!" in output, output
    server.succeed(f"curl -fsS -o /tmp/scripted.tar http://127.0.0.1:8090/api/v1/jobs/{scripted['id']}/artifacts/bundle")
    server.succeed("tar -xOf /tmp/scripted.tar marker | grep from-repository")
    assert by_name["@job::bundled"]["status"] == "succeeded", by_name["@job::bundled"]
    feed = api("GET", "feed")["events"]
    emitted = [event for event in feed if event["kind"] == "emit"]
    assert len(emitted) == 1 and emitted[0]["job"] == "scripted", feed
    assert emitted[0]["event"] == "release" and emitted[0]["data"] == {"tag": "v1", "commit": head}, emitted
    assert [item["name"] for item in emitted[0]["artifacts"]] == ["bundle"], emitted

    builder.succeed("cd /srv/git/project && touch fail && git add fail && git commit -m 'test:failing job'")
    failing = builder.succeed("git -C /srv/git/project rev-parse HEAD").strip()
    run = finished(failing, "failed")
    failed_jobs = {job["attr"]: job for job in api("GET", f"runs/{run['id']}/jobs")}
    broken = failed_jobs["@job::broken"]
    assert broken["status"] == "failed" and "exited with code 3" in broken["error"], broken
    after = failed_jobs["@job::after"]
    assert after["status"] == "skipped" and "needs broken failed" in after["error"], after
    output = server.succeed(f"curl -fsS http://127.0.0.1:8090/api/v1/jobs/{broken['id']}/log")
    assert "before-failure" in output, output
    second_cache = job_log(failed_jobs["@job::cached"])
    assert "cache-hit" in second_cache and "restored cache deps-" in second_cache and "from this ref" in second_cache, second_cache

    builder.succeed("cd /srv/git/project && git checkout -q -b fork && git rm -q fail && sed -i 's/hello; id -u/exit 99; id -u/' .muros.lua && git commit -qam 'test:untrusted change' && git update-ref refs/pull/9/head HEAD && git checkout -q main && git branch -q -D fork")
    untrusted = builder.succeed("git -C /srv/git/project rev-parse refs/pull/9/head").strip()
    opened = api("POST", "repos/test/jobs/triggers", {"kind": "change", "ref": "refs/pull/9/head", "commit": untrusted,
        "change": {"id": "9", "base_ref": "refs/heads/main"}})
    assert opened["action"] == "queued", opened
    run = finished(untrusted, "succeeded")
    assert run["branch"] == "refs/pull/9/head", run
    change_jobs = {job["attr"]: job for job in api("GET", f"runs/{run['id']}/jobs")}
    assert "@job::broken" not in change_jobs, change_jobs
    assert change_jobs["@job::scripted"]["status"] == "succeeded", change_jobs["@job::scripted"]
    change_cache = job_log(change_jobs["@job::cached"])
    assert "cache-hit" in change_cache and "from the default branch" in change_cache, change_cache
    assert "cannot write caches" in change_cache, change_cache
    output = server.succeed(f"curl -fsS http://127.0.0.1:8090/api/v1/jobs/{change_jobs['@job::greet']['id']}/log")
    assert "Hello, world!" in output, output
    events = [event for event in api("GET", "feed?limit=1000")["events"] if event["run"] == run["id"]]
    assert events and all(event["trusted"] is False for event in events), events
    assert any(event["kind"] == "run.finished" and event["change"]["id"] == "9" for event in events), events
    scope = builder.succeed("ls /var/cache/private/muros").split()[0]
    entries = f"/var/cache/private/muros/{scope}"
    builder.succeed(f"mkdir -p {entries}/aged {entries}/huge && touch -d '20 days ago' {entries}/aged && truncate -s 200M {entries}/huge/blob && touch -d '1 day ago' {entries}/huge")
    builder.succeed("systemctl start muros-worker-caches.service")
    builder.succeed(f"test ! -e {entries}/aged && test ! -e {entries}/huge && ls -d {entries}/deps-*")
    inspected = api("POST", "builders/remote/inspect")
    caches = inspected["caches"]
    assert caches["evicted_entries"] == 2 and caches["entries"] >= 1 and caches["limit_bytes"] == 100 * 1024 * 1024, inspected

    builder.succeed("cd /srv/git/project && touch sleep && git add sleep && git commit -qm 'test:long job'")
    sleeping = builder.succeed("git -C /srv/git/project rev-parse HEAD").strip()
    def only_sleeper(_):
        matching = [run for run in api("GET", "runs") if run["commit"] == sleeping]
        if not matching:
            return False
        rows = api("GET", f"runs/{matching[0]['id']}/jobs")
        running = [row["attr"] for row in rows if row["status"] in ("queued", "building")]
        return running == ["@job::sleeper"] and any(row["attr"] == "@job::sleeper" and row["status"] == "building" for row in rows)
    retry(only_sleeper, timeout_seconds=300)
    unit = builder.wait_until_succeeds(
        "test \"$(systemctl list-units --plain --no-legend 'muros-job-*' | wc -l)\" = 1 && "
        "systemctl list-units --plain --no-legend 'muros-job-*' | cut -d' ' -f1", timeout=60).strip()
    bound = builder.succeed(f"systemctl show -p BindsTo --value {unit}").strip()
    assert bound.startswith(("session-", "sshd@")), bound
    server.succeed("pkill -f 'muros-worker-v3-job'")
    builder.wait_until_succeeds(f"! systemctl is-active --quiet {unit}", timeout=60)
    sleeping_run = next(run for run in api("GET", "runs") if run["commit"] == sleeping)
    api("POST", f"runs/{sleeping_run['id']}/cancel")
    builder.wait_until_succeeds("test -z \"$(systemctl list-units --plain --no-legend 'muros-job-*')\"", timeout=120)
    print("MUROS_JOBS_OK")
  '';
}
