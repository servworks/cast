{ pkgs, package, module }:
let
  keys = import (pkgs.path + "/nixos/tests/ssh-keys.nix") pkgs;
  hookSecret = "fixture-only-gitea-hook-secret";
  baseShell = (pkgs.mkShell { packages = map (name: pkgs.${name}) [ "bash" "coreutils" "findutils" "gnugrep" "gnused" "gnutar" "gzip" "git" "curl" ]; }).inputDerivation;
  releaseConfig = pkgs.writeText "cast-release.lua" ''
    local cast = require("cast")
    cast.trigger = { mode = "push_or_tag", tags = { "v*" } }
    cast.recipe { name = "ci", attribute = "checks" }
    if cast.context.event == "tag" then
      cast.job {
        name = "publish",
        needs = { "ci" },
        cancel = false,
        secrets = { "SIGNING_KEY" },
        run = function(step)
          local built = step.capture("cat " .. step.inputs.ci.out)
          assert(built == "forge-built", built)
          step.sh("mkdir -p dist; echo release-payload > dist/app; sha256sum < " .. step.secret_file("SIGNING_KEY") .. " | cut -c1-16 > dist/signature")
          step.sh("echo signing with $SIGNING_KEY")
          step.artifact("dist", { "dist/app", "dist/signature" })
          step.emit("release", { tag = cast.context.tag, body = "released by cast", artifacts = true })
        end,
      }
    end
  '';
  buildConfig = pkgs.writeText "cast.lua" ''
    local cast = require("cast")
    assert(cast.context.branch == "main")
    assert(cast.files.is_file(".cast.lua"))
    assert(cast.files.is_file("flake.nix"))
    cast.recipe { name = "ci", attribute = "checks" }
  '';
  good = pkgs.writeText "cast-forge-good.nix" ''
    { outputs = { self }: { checks.${pkgs.stdenv.hostPlatform.system}.proof = assert self ? rev; builtins.derivation {
      name = "cast-forge-proof"; system = "${pkgs.stdenv.hostPlatform.system}";
      builder = "/bin/sh"; args = [ "-c" "echo remote-forge-build >&2; i=0; while [ $i -lt 2000000 ]; do i=$((i+1)); done; echo forge-built > $out" ];
    }; }; }
  '';
  bad = pkgs.writeText "cast-forge-bad.nix" ''
    { outputs = _: { checks.${pkgs.stdenv.hostPlatform.system}.proof = builtins.derivation {
      name = "cast-forge-failure"; system = "${pkgs.stdenv.hostPlatform.system}";
      builder = "/bin/sh"; args = [ "-c" "echo deliberate-forge-failure >&2; exit 1" ];
    }; }; }
  '';
  evalFailure = pkgs.writeText "cast-forge-eval-failure.nix" ''
    { outputs = _: throw "deliberate forge evaluation failure"; }
  '';
  recovery = pkgs.writeText "cast-forge-recovery.nix" ''
    { outputs = _: { checks.${pkgs.stdenv.hostPlatform.system}.proof = builtins.derivation {
      name = "cast-forge-recovery"; system = "${pkgs.stdenv.hostPlatform.system}";
      builder = "/bin/sh"; args = [ "-c" "echo recovering-forge-build >&2; i=0; while [ $i -lt 2000000 ]; do i=$((i+1)); done; echo recovery-built > $out" ];
    }; }; }
  '';
  slow = pkgs.writeText "cast-forge-slow.nix" ''
    { outputs = _: { checks.${pkgs.stdenv.hostPlatform.system}.proof = builtins.derivation {
      name = "cast-forge-cancel"; system = "${pkgs.stdenv.hostPlatform.system}";
      builder = "/bin/sh"; args = [ "-c" "echo cancellable-forge-build >&2; while :; do :; done; echo unexpected > $out" ];
    }; }; }
  '';
in pkgs.testers.runNixOSTest {
  name = "cast-gitea-forge";
  nodes = {
    builder = { ... }: {
      environment.systemPackages = [ pkgs.bash ];
      imports = [ (import ./worker-node.nix { inherit keys; }) ];
      services.cast-worker.jobs.enable = true;
      system.extraDependencies = [ baseShell ];
      nix.settings = { experimental-features = [ "nix-command" ]; substituters = pkgs.lib.mkForce [ ]; max-jobs = 2; };
      services.openssh.hostKeys = [ { type = "ed25519"; path = "/etc/ssh/test_host_key"; } ];
      systemd.tmpfiles.rules = [ "C /etc/ssh/test_host_key 0600 root root - ${keys.snakeOilEd25519PrivateKey}" ];
      virtualisation.memorySize = 2048;
      virtualisation.diskSize = 4096;
    };
    server = { ... }: {
      imports = [ module (import ../../nix/forge.nix { packages.${pkgs.stdenv.hostPlatform.system}.cast = package; }) ];
      virtualisation.memorySize = 3072;
      virtualisation.cores = 4;
      services.gitea = {
        enable = true;
        database.type = "sqlite3";
        settings = {
          server = { HTTP_ADDR = "127.0.0.1"; HTTP_PORT = 3000; ROOT_URL = "http://127.0.0.1:3000/"; DISABLE_SSH = true; };
          service.DISABLE_REGISTRATION = true;
          actions.ENABLED = false;
          webhook.ALLOWED_HOST_LIST = "127.0.0.1,localhost";
        };
      };
      services.castd = {
        enable = true; inherit package;
        database.createLocally = true;
        secretsKeyFile = "/run/cast-fixture-secrets";
        credentials = {
          token-secret = "/run/cast-fixture-token";
          builder-key = "/run/cast-fixture-ssh";
        };
        settings = {
          listen = "127.0.0.1:8090";
          polling.spread = "24h";
          eval = { workers = 1; max-memory-size = 128; memory-limit = 512 * 1024 * 1024; };
          build = { max-concurrent = 1; timeout = "60s"; max-silent-time = "45s"; cancel-running = true; ssh-key-file = "/run/credentials/castd.service/builder-key"; default-nixpkgs = "path:${pkgs.path}"; };
          token.hs256-secret-file = "/run/credentials/castd.service/token-secret";
        };
      };
      services.cast-forge = {
        enable = true; inherit package;
        credentials = {
          integration = "/run/cast-fixture-integration";
          gitea-hook = "/run/cast-fixture-hook";
          gitea-token = "/run/cast-fixture-forge-token";
        };
        settings = {
          listen = "127.0.0.1:8091";
          castd = "http://127.0.0.1:8090/";
          token-file = "/run/credentials/cast-forge.service/integration";
          forges.local = {
            kind = "gitea"; origin = "http://127.0.0.1:3000/"; api-endpoint = "http://127.0.0.1:3000/api/v1/";
            webhook-secret-file = "/run/credentials/cast-forge.service/gitea-hook";
            token-file = "/run/credentials/cast-forge.service/gitea-token";
          };
        };
      };
      systemd.tmpfiles.rules = [
        "f /run/cast-fixture-token 0400 root root - 01234567890123456789012345678901"
        "f /run/cast-fixture-secrets 0400 root root - abababababababababababababababababababababababababababababababab"
        "C /run/cast-fixture-ssh 0400 root root - ${keys.snakeOilPrivateKey}"
        "f /run/cast-fixture-hook 0400 root root - ${hookSecret}"
        "f /run/cast-fixture-forge-token 0400 root root - placeholder-until-provisioning"
        "f /run/cast-fixture-integration 0400 root root - placeholder-until-provisioning"
      ];
      nix.settings.substituters = pkgs.lib.mkForce [ ];
      system.extraDependencies = [ pkgs.path baseShell ];
      virtualisation.diskSize = 4096;
      environment.systemPackages = [ package pkgs.gitea pkgs.git pkgs.jq pkgs.curl ];
    };
  };
  testScript = ''
    import json
    import shlex
    start_all()
    builder.wait_for_unit("sshd.service")
    server.wait_for_unit("gitea.service")
    server.wait_for_unit("castd.service")
    server.succeed("su -l gitea -c 'GITEA_WORK_DIR=/var/lib/gitea gitea admin user create --username fixture --password FixturePassword123 --email fixture@example.test --must-change-password=false'")

    def request(base, method, path, body=None, auth=None):
        data = json.dumps(body) if body is not None else ""
        server.succeed("printf %s " + shlex.quote(data) + " > /tmp/forge-request.json")
        command = f"curl -fsS -X {method} -H 'Content-Type: application/json' "
        if auth:
            command += "-H " + shlex.quote("Authorization: " + auth) + " "
        if body is not None:
            command += "--data-binary @/tmp/forge-request.json "
        result = server.succeed(command + shlex.quote(base + path))
        return json.loads(result) if result.strip() else None

    base = "http://127.0.0.1:3000/api/v1/"
    provision = request("http://fixture:FixturePassword123@127.0.0.1:3000/api/v1/", "POST", "users/fixture/tokens", {"name":"setup", "scopes":["all"]})["sha1"]
    reporter = request("http://fixture:FixturePassword123@127.0.0.1:3000/api/v1/", "POST", "users/fixture/tokens", {"name":"cast-status", "scopes":["write:repository"]})["sha1"]
    server.succeed("printf %s " + shlex.quote(reporter) + " > /run/cast-fixture-forge-token; chmod 0400 /run/cast-fixture-forge-token")
    repo = request(base, "POST", "user/repos", {"name":"project", "private":False, "auto_init":False, "default_branch":"main"}, "token " + provision)
    hook = request(base, "POST", "repos/fixture/project/hooks", {"type":"gitea", "active":True, "events":["push"], "config":{"url":"http://127.0.0.1:8091/hooks/gitea", "content_type":"json", "secret":"${hookSecret}"}}, "token " + provision)
    assert hook["active"]
    server.succeed("install -o castd -g castd -m 600 /run/cast-fixture-token /var/lib/castd/test-key")
    server.succeed("""printf '[database]\\nurl = "postgresql:///castd?host=/run/postgresql&user=castd"\\n[token]\\nhs256-secret-file = "/var/lib/castd/test-key"\\n' > /var/lib/castd/adm.toml""")
    admin = server.succeed("sudo -u castd cast admin -f /var/lib/castd/adm.toml make-token --sub fixture --admin '*/*'").strip()
    integration = server.succeed("sudo -u castd cast admin -f /var/lib/castd/adm.toml integration add forge --repos 'alias/*'").strip()
    server.succeed("printf %s " + shlex.quote(integration) + " > /run/cast-fixture-integration; chmod 0400 /run/cast-fixture-integration; systemctl restart cast-forge")
    server.wait_until_succeeds("curl -fsS http://127.0.0.1:8091/health", timeout=30)
    server.fail("curl -fsS http://127.0.0.1:8090/api/v1/hooks/gitea -X POST")
    cast = "http://127.0.0.1:8090/api/v1/"
    def api(method, path, body=None):
        return request(cast, method, path, body, "Bearer " + admin)
    ${import ./enroll-worker.nix { inherit pkgs; }}
    api("POST", "builders", {"name":"remote", "address":"builder", "systems":["${pkgs.stdenv.hostPlatform.system}"], "jobs":2, "enabled":True, "host_key":"${builtins.concatStringsSep " " (pkgs.lib.take 2 (pkgs.lib.splitString " " keys.snakeOilEd25519PublicKey))}"})
    verify_worker()
    registered = api("POST", "repos", {"owner":"alias", "name":"project", "url":repo["clone_url"], "poll_interval":86400})
    server.succeed("mkdir /tmp/repo; cd /tmp/repo; git init -b main; git config user.name Fixture; git config user.email fixture@example.test; git remote add origin http://fixture:FixturePassword123@127.0.0.1:3000/fixture/project.git")
    server.succeed("cp ${buildConfig} /tmp/repo/.cast.lua; printf %s 'invalid legacy configuration' > /tmp/repo/cast.lua")

    def push(path, message):
        server.succeed("cp " + shlex.quote(path) + " /tmp/repo/flake.nix; cd /tmp/repo; git add .; git commit --allow-empty -m " + shlex.quote(message) + "; git push origin main")
        return server.succeed("git -C /tmp/repo rev-parse HEAD").strip()

    def wait_run(commit, state):
        selector = 'map(select(.commit == "' + commit + '" and .status == "' + state + '")) | length == 1'
        server.wait_until_succeeds("curl -fsS " + cast + "runs | jq -e " + shlex.quote(selector), timeout=120)
        return next(run for run in api("GET", "runs") if run["commit"] == commit)

    # The aggregate `cast` statuses of a commit, newest first; recipes and jobs have their own contexts.
    def wait_status(commit, expected):
        path = "repos/fixture/project/statuses/" + commit + "?sort=leastindex"
        endpoint = base + path
        selector = 'map(select(.context == "cast")) | .[0].status == "' + expected + '"'
        try:
            server.wait_until_succeeds("curl -fsS " + endpoint + " | jq -e " + shlex.quote(selector), timeout=120)
        except Exception:
            print("STATUSES", json.dumps(request(base, "GET", path)))
            print(server.succeed("journalctl -u cast-forge --no-pager -n 60"))
            raise
        return [item for item in request(base, "GET", path) if item["context"] == "cast"]

    with subtest("Real signed push, remote build, pending and success status"):
        commit = push("${good}", "test:successful forge build")
        wait_status(commit, "pending")
        run = wait_run(commit, "succeeded")
        statuses = wait_status(commit, "success")
        assert any(item["status"] == "pending" for item in statuses), statuses
        assert statuses[0]["target_url"].endswith("/runs/" + run["id"]), statuses
        jobs = api("GET", "runs/" + run["id"] + "/jobs")
        assert len(jobs) == 1 and jobs[0]["status"] == "succeeded" and jobs[0]["builder"] == "remote", jobs
        assert jobs[0]["recipe"] == "ci" and jobs[0]["attr"] == "ci::" + jobs[0]["source_attr"], jobs
        server.succeed("nix config show --json | jq -e '.\"max-jobs\".value == 0'")
        server.succeed("sudo -u postgres psql castd -tAc \"SELECT count(*) FROM trigger_delivery WHERE status = 'processed' AND provider = 'trigger:integration:forge'\" | grep -E '^[1-9][0-9]*$'")
        feed = api("GET", "feed")["events"]
        assert any(event["kind"] == "run.finished" and event["run"] == run["id"] for event in feed), feed

    with subtest("Real build failure and administrative retry"):
        commit = push("${bad}", "test:failed forge build")
        run = wait_run(commit, "failed")
        wait_status(commit, "failure")
        statuses = base + "repos/fixture/project/statuses/" + commit
        pending = len([item for item in request(base, "GET", "repos/fixture/project/statuses/" + commit) if item["status"] == "pending"])
        api("POST", "runs/" + run["id"] + "/restart")
        selector = '[.[] | select(.status == "pending")] | length > ' + str(pending)
        server.wait_until_succeeds("curl -fsS " + statuses + " | jq -e " + shlex.quote(selector), timeout=120)
        wait_run(commit, "failed")
        wait_status(commit, "failure")

    with subtest("Evaluation failure closes a pending status without any build"):
        commit = push("${evalFailure}", "test:failed forge evaluation")
        run = wait_run(commit, "failed")
        wait_status(commit, "failure")
        assert api("GET", "runs/" + run["id"] + "/jobs") == []
        assert "deliberate forge evaluation failure" in run["error"], run

    with subtest("Cancellation closes the forge status"):
        commit = push("${slow}", "test:cancelled forge build")
        run = wait_run(commit, "building")
        wait_status(commit, "pending")
        api("POST", "runs/" + run["id"] + "/cancel")
        statuses = wait_status(commit, "failure")
        assert statuses[0]["description"] == "Build cancelled", statuses
        wait_run(commit, "cancelled")
        server.wait_until_succeeds("curl -fsS " + cast + "runs/" + run["id"] + "/jobs | jq -e 'all(.[]; .status != \"building\")'", timeout=60)

    with subtest("Forge outage and SIGKILL of both daemons keep the final result"):
        commit = push("${recovery}", "test:durable forge recovery")
        run = wait_run(commit, "building")
        server.succeed("systemctl stop gitea")
        wait_run(commit, "succeeded")
        server.succeed("systemctl kill --kill-whom=main --signal=SIGKILL cast-forge")
        server.succeed("systemctl kill --kill-whom=main --signal=SIGKILL castd")
        server.wait_until_succeeds("curl -fsS http://127.0.0.1:8090/health", timeout=30)
        server.wait_until_succeeds("curl -fsS http://127.0.0.1:8091/health", timeout=30)
        server.succeed("systemctl start gitea")
        statuses = wait_status(commit, "success")
        assert statuses[0]["target_url"].endswith("/runs/" + run["id"])
        assert len([item for item in api("GET", "runs") if item["commit"] == commit]) == 1

    with subtest("A pushed tag runs a release job with a secret and becomes a Gitea release"):
        secret = "fixture-signing-secret-value"
        api("PUT", "repos/alias/project/secrets/SIGNING_KEY", {"value": secret, "refs": ["v*"]})
        listed = server.succeed("sudo -u castd cast admin -f /var/lib/castd/adm.toml secret list --repo alias/project")
        assert listed.startswith("SIGNING_KEY\trepository\tv*"), listed
        api("PUT", "builders/remote/policy", {"trusted": True, "labels": []})
        server.succeed("cp ${releaseConfig} /tmp/repo/.cast.lua")
        commit = push("${good}", "test:release job")
        wait_run(commit, "succeeded")
        server.succeed("cd /tmp/repo; git tag -a v1.0.0 -m v1.0.0; git push origin v1.0.0")
        def tag_run():
            for run in api("GET", "runs"):
                if run["commit"] == commit and any(job["attr"] == "@job::publish" for job in api("GET", "runs/" + run["id"] + "/jobs")):
                    return run
            return None
        retry(lambda _: tag_run() is not None and tag_run()["status"] == "succeeded", timeout_seconds=300)
        jobs = api("GET", "runs/" + tag_run()["id"] + "/jobs")
        publish = next(job for job in jobs if job["attr"] == "@job::publish")
        assert publish["status"] == "succeeded" and publish["builder"] == "remote", publish
        job_log = server.succeed("curl -fsS " + cast + "jobs/" + publish["id"] + "/log")
        assert "signing with ***" in job_log and secret not in job_log, job_log
        server.wait_until_succeeds("curl -fsS " + base + "repos/fixture/project/releases/tags/v1.0.0 | jq -e '.assets | length == 1'", timeout=120)
        release = request(base, "GET", "repos/fixture/project/releases/tags/v1.0.0")
        assert release["body"] == "released by cast" and release["target_commitish"] == commit, release
        assert release["assets"][0]["name"] == "dist.tar", release
        server.succeed("curl -fsSL -o /tmp/dist.tar " + shlex.quote(release["assets"][0]["browser_download_url"]))
        server.succeed("tar -xOf /tmp/dist.tar dist/app | grep release-payload")
        signature = server.succeed("tar -xOf /tmp/dist.tar dist/signature").strip()
        expected = server.succeed("printf %s " + shlex.quote(secret) + " | sha256sum | cut -c1-16").strip()
        assert signature == expected, (signature, expected)
        statuses = request(base, "GET", "repos/fixture/project/statuses/" + commit)
        assert any(item["context"] == "cast/publish" and item["status"] == "success" for item in statuses), statuses
    print("CAST_GITEA_FORGE_OK")
  '';
}
