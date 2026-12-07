{ pkgs, package, module }:
let
  keys = import (pkgs.path + "/nixos/tests/ssh-keys.nix") pkgs;
  pinService = pkgs.fetchurl {
    url = "https://raw.githubusercontent.com/bresilla/nixos/53a704a75e49e4b17eb5c3c8419609872f31da59/shared/services/server/cache/ui.py";
    sha256 = "b47a1f8647225156a45fc40a5288fee6e95bae196a05106336397eb1583905b5";
  };
  atticConfig = (pkgs.formats.toml {}).generate "recipes-attic.toml" {
    listen = "0.0.0.0:8080"; api-endpoint = "http://builder:8080/";
    database.url = "sqlite:///var/lib/atticd/server.db?mode=rwc";
    storage = { type = "local"; path = "/var/lib/atticd/storage"; };
    chunking = { nar-size-threshold = 65536; min-size = 16384; avg-size = 65536; max-size = 262144; };
    compression.type = "zstd"; garbage-collection.interval = "0s"; jwt = {};
  };
  flake = pkgs.writeText "flake.nix" ''
    { outputs = _: builtins.listToAttrs (map (name: {
      inherit name;
      value.${pkgs.stdenv.hostPlatform.system}.proof = builtins.derivation {
        name = "muros-lua-" + name;
        system = "${pkgs.stdenv.hostPlatform.system}";
        builder = "/bin/sh";
        args = [ "-c" (if name == "broken" then "echo lua-build-failure >&2; exit 1"
          else "echo lua-remote-" + name + " >&2; echo " + name + " > $out") ];
      };
    }) [ "first" "second" "broken" "checks" ]); }
  '';
  config = pkgs.writeText "muros.lua" ''
    local muros = require("muros")
    assert(muros.context.branch == "main")
    assert(muros.context.is_default_branch)
    assert(muros.files.changed("Cargo.toml"))
    assert(muros.files.read("Cargo.toml"):find("fixture"))
    assert(os == nil and io == nil and dofile == nil and loadfile == nil)
    assert(not pcall(function() muros.files.read("/run/credentials/murosd.service/token-secret") end))
    muros.cache = { pin = true, pin_name = "{recipe}-{name}" }
    muros.recipe { name = "first", attribute = "first", cache = { default = "first-cache" } }
    if muros.files.exists("Cargo.toml") then require("rust").register() end
    print("Lua selected two recipes")
  '';
  helper = pkgs.writeText "rust.lua" ''
    local muros = require("muros")
    return { register = function()
      muros.recipe { name = "second", attribute = "second", cache = { default = "second-cache" } }
    end }
  '';
in pkgs.testers.runNixOSTest {
  name = "muros-lua-recipes";
  nodes = {
    builder = { ... }: {
      imports = [ (import ./worker-node.nix { inherit keys; }) ];
      nix.settings = { experimental-features = [ "nix-command" ]; substituters = pkgs.lib.mkForce [ ]; max-jobs = 2; };
      services.openssh.hostKeys = [ { type = "ed25519"; path = "/etc/ssh/test_host_key"; } ];
      systemd.tmpfiles.rules = [
        "C /etc/ssh/test_host_key 0600 root root - ${keys.snakeOilEd25519PrivateKey}"
        "d /var/lib/atticd 0755 root root -" "d /var/lib/publish-fixture 0755 root root -"
      ];
      environment.systemPackages = [ pkgs.git pkgs.bash pkgs.attic-server pkgs.sqlite ];
      systemd.services.atticd = {
        wantedBy = [ "multi-user.target" ];
        environment.ATTIC_SERVER_TOKEN_HS256_SECRET_BASE64 = "MDEyMzQ1Njc4OTAxMjM0NTY3ODkwMTIzNDU2Nzg5MDE=";
        serviceConfig.ExecStart = "${pkgs.attic-server}/bin/atticd -f ${atticConfig}";
      };
      systemd.services.publish-fixture = {
        wantedBy = [ "multi-user.target" ]; after = [ "atticd.service" ];
        path = [ pkgs.nix pkgs.coreutils ];
        preStart = "mkdir -p /srv/upstream";
        serviceConfig.ExecStart = "${pkgs.python3}/bin/python ${./publish-services.py} ${pinService}";
      };
      systemd.services.git-fixture = {
        wantedBy = [ "multi-user.target" ]; path = [ pkgs.git pkgs.coreutils ];
        preStart = ''
          mkdir -p /srv/git/project/.muros/lua
          cd /srv/git/project
          git init -b main
          git config user.name fixture
          git config user.email fixture@example.org
          git config commit.gpgsign false
          cp ${flake} flake.nix
          cp ${config} .muros.lua
          cp ${helper} .muros/lua/rust.lua
          echo 'fixture' > Cargo.toml
          echo 'attribute = "not-a-valid-attribute"' > .muros.toml
          git add .
          git commit -m 'test:lua recipe fixture'
          chmod -R a+rX /srv/git
        '';
        serviceConfig.ExecStart = "${pkgs.git}/bin/git daemon --reuseaddr --export-all --base-path=/srv/git /srv/git";
      };
      networking.firewall.allowedTCPPorts = [ 9418 8080 8081 8082 8083 8084 8085 ];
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
          lua = { fuel = 100000; timeout-ms = 2000; };
          build = { max-concurrent = 1; ssh-key-file = "/run/credentials/murosd.service/builder-key"; };
          publish = {
            attic-endpoint = "http://builder:8081"; direct-endpoint = "http://builder:8082";
            upstream = "http://builder:8083"; pin-endpoint = "http://builder:8084";
            attic-token-file = "/var/lib/murosd/attic-token"; pin-token-file = "/var/lib/murosd/pin-token";
          };
          token.hs256-secret-file = "/run/credentials/murosd.service/token-secret";
        };
      };
      systemd.tmpfiles.rules = [
        "f /var/lib/muros-token 0600 murosd murosd - 01234567890123456789012345678901"
        "C /var/lib/muros-ssh 0600 murosd murosd - ${keys.snakeOilPrivateKey}"
        "f /var/lib/murosd/pin-token 0600 murosd murosd - fixture-pin-token"
      ];
      nix.settings.substituters = pkgs.lib.mkForce [ ];
      environment.systemPackages = [ package pkgs.jq pkgs.sqlite ];
      virtualisation.memorySize = 2048;
    };
  };
  testScript = ''
    import json
    import shlex
    start_all()
    builder.wait_for_unit("sshd.service")
    builder.wait_for_unit("git-fixture.service")
    builder.wait_for_unit("atticd.service")
    builder.wait_for_unit("publish-fixture.service")
    server.wait_for_unit("murosd.service")
    attic_token = builder.succeed("ATTIC_SERVER_TOKEN_HS256_SECRET_BASE64=MDEyMzQ1Njc4OTAxMjM0NTY3ODkwMTIzNDU2Nzg5MDE= atticadm -f ${atticConfig} make-token --sub fixture --validity 1h --push '*' --pull '*' --create-cache '*'").strip()
    server.succeed("printf %s " + shlex.quote(attic_token) + " > /var/lib/murosd/attic-token; chown murosd:murosd /var/lib/murosd/attic-token; chmod 600 /var/lib/murosd/attic-token")
    for cache in ["first-cache", "second-cache", "packages"]:
        body = json.dumps({"keypair": "Generate", "is_public": True, "store_dir": "/nix/store", "priority": 40, "upstream_cache_key_names": []})
        builder.succeed(f"curl -fsS -X POST -H 'Authorization: Bearer {attic_token}' -H 'Content-Type: application/json' --data " + shlex.quote(body) + f" http://127.0.0.1:8080/_api/v1/cache-config/{cache}")
    server.succeed("install -o murosd -g murosd -m 600 /var/lib/muros-token /var/lib/murosd/test-key")
    server.succeed("""printf '[token]\\nhs256-secret-file = "/var/lib/murosd/test-key"\\n' > /var/lib/murosd/adm.toml""")
    token = server.succeed("muros admin -f /var/lib/murosd/adm.toml make-token --sub test --admin '*/*'").strip()

    def api(method, path, body=None):
        command = f"curl -fsS -X {method} -H 'Authorization: Bearer {token}' -H 'Content-Type: application/json'"
        if body is not None:
            command += " --data-binary " + shlex.quote(json.dumps(body))
        text = server.succeed(command + " http://127.0.0.1:8090/api/v1/" + path)
        return json.loads(text) if text.strip() else None

    def completed(commit, status):
        expression = 'any(.[]; .commit == "' + commit + '" and .status == "' + status + '")'
        server.wait_until_succeeds("curl -fsS http://127.0.0.1:8090/api/v1/runs | jq -e " + shlex.quote(expression), timeout=120)
        return next(run for run in api("GET", "runs") if run["commit"] == commit)

    def commit_script(script, message):
        builder.succeed("printf %s " + shlex.quote(script) + " > /srv/git/project/.muros.lua")
        builder.succeed("git -C /srv/git/project add . && git -C /srv/git/project commit -m " + shlex.quote(message))
        return builder.succeed("git -C /srv/git/project rev-parse HEAD").strip()

    ${import ./enroll-worker.nix { inherit pkgs; }}
    api("POST", "builders", {"name": "remote", "address": "builder", "systems": ["${pkgs.stdenv.hostPlatform.system}"],
        "jobs": 2, "enabled": True, "host_key": "${builtins.concatStringsSep " " (pkgs.lib.take 2 (pkgs.lib.splitString " " keys.snakeOilEd25519PublicKey))}"})
    verify_worker()
    api("POST", "repos", {"owner": "test", "name": "lua", "url": "git://builder/project", "poll_interval": 1})
    api("PUT", "repos/test/lua/caches", {"caches": ["packages", "first-cache", "second-cache"]})
    initial = builder.succeed("git -C /srv/git/project rev-parse HEAD").strip()
    run = completed(initial, "succeeded")
    jobs = api("GET", f"runs/{run['id']}/jobs")
    assert len(jobs) == 2 and all(job["status"] == "succeeded" for job in jobs), jobs
    assert {job["attr"].split("::")[0] for job in jobs} == {"first", "second"}, jobs
    assert len({job["attr"].split("::", 1)[1] for job in jobs}) == 1, jobs
    pins = json.loads(builder.succeed("cat /var/lib/publish-fixture/pins.json"))
    assert set(pins) == {"first-proof", "second-proof"}, pins
    for job in jobs:
        assert job["builder"] == "remote", job
        assert job["recipe"] in {"first", "second"} and job["source_attr"] == "${pkgs.stdenv.hostPlatform.system}.proof", job
        publication = job["publications"][0]
        assert publication["target_cache"] == job["recipe"] + "-cache", publication
        assert publication["pin_name"] == job["recipe"] + "-proof", publication
        assert pins[publication["pin_name"]]["storePath"] == job["outputs"][0]
        published = builder.succeed("sqlite3 /var/lib/atticd/server.db " + shlex.quote("SELECT store_path FROM object o JOIN cache c ON o.cache_id=c.id WHERE c.name='" + publication["target_cache"] + "';")).splitlines()
        assert published == job["outputs"], (published, job)
        for path in job["outputs"]:
            server.succeed("test -f " + shlex.quote(path))
            builder.succeed("test -f " + shlex.quote(path))
    server.succeed("muros login fixture http://127.0.0.1:8090 " + shlex.quote(token))
    shown = json.loads(server.succeed("muros run show " + run["id"]))
    assert len(shown["jobs"]) == 2, shown
    server.succeed("curl -fsS http://127.0.0.1:8090/runs/" + run["id"] + " | grep -F 'first::'")
    chosen, other = jobs
    saved_plan = run["config"]
    server.succeed("sqlite3 /var/lib/murosd/server.db \"UPDATE repo SET default_branch='nonexistent';\"")
    api("POST", f"jobs/{chosen['id']}/restart")
    completed(initial, "succeeded")
    restarted = api("GET", f"runs/{run['id']}/jobs")
    assert {job["id"] for job in restarted} == {job["id"] for job in jobs}
    assert next(job for job in restarted if job["id"] == other["id"])["finished_at"] == other["finished_at"]
    assert api("GET", f"runs/{run['id']}")["config"] == saved_plan
    api("POST", f"runs/{run['id']}/restart")
    replayed = completed(initial, "succeeded")
    assert replayed["config"] == saved_plan
    replay_jobs = api("GET", f"runs/{run['id']}/jobs")
    assert {job["attr"] for job in replay_jobs} == {job["attr"] for job in jobs}
    assert all(job["cache_status"] == "local" or job["status"] == "cached" for job in replay_jobs), replay_jobs
    server.succeed("sqlite3 /var/lib/murosd/server.db \"UPDATE repo SET default_branch='main';\"")
    changed = commit_script("assert(not muros.files.changed('Cargo.toml')); muros.recipe { name = 'first', attribute = 'first' }", "test:changed files")
    reduced = completed(changed, "succeeded")
    assert len(api("GET", f"runs/{reduced['id']}/jobs")) == 1
    empty = commit_script("if muros.files.exists('absent-file') then muros.recipe { name = 'unexpected' } end", "test:empty recipe plan")
    no_jobs = completed(empty, "succeeded")
    assert api("GET", f"runs/{no_jobs['id']}/jobs") == []
    def rejected(commit, text):
        import time
        for _ in range(120):
            settings = api("GET", "repos/test/lua/settings")
            if settings["error"] and text in settings["error"] and settings["commit"] == commit:
                break
            time.sleep(1)
        else:
            raise AssertionError(settings)
        assert "no build was authorized" in settings["decision"], settings
        assert not any(run["commit"] == commit for run in api("GET", "runs")), commit

    bad = commit_script("error('recipe-error-proof')", "test:recipe error")
    rejected(bad, "recipe-error-proof")
    loop = commit_script("while true do end", "test:recipe fuel limit")
    rejected(loop, "instruction budget")
    recovery = commit_script("muros.recipe { name = 'recovered', attribute = 'second' }", "test:recipe recovery")
    recovered = completed(recovery, "succeeded")
    assert len(api("GET", f"runs/{recovered['id']}/jobs")) == 1
    broken_script = "muros.recipe { name = 'ok', attribute = 'first' }; muros.recipe { name = 'broken', attribute = 'broken' }"
    broken = commit_script(broken_script, "test:recipe build failure")
    failed = completed(broken, "failed")
    failed_jobs = api("GET", f"runs/{failed['id']}/jobs")
    bad_job = next(job for job in failed_jobs if job["recipe"] == "broken")
    assert bad_job["attempts"] == 1 and bad_job["status"] == "failed", bad_job
    builder.succeed("git -C /srv/git/project commit --allow-empty -m 'test:recipe failure reuse'")
    repeated = builder.succeed("git -C /srv/git/project rev-parse HEAD").strip()
    reused = completed(repeated, "failed")
    reused_jobs = api("GET", f"runs/{reused['id']}/jobs")
    bad_job = next(job for job in reused_jobs if job["recipe"] == "broken")
    sibling = next(job for job in reused_jobs if job["recipe"] == "ok")
    assert bad_job["reused_from"] is not None and bad_job["attempts"] == 0, bad_job
    api("POST", f"jobs/{bad_job['id']}/restart")
    completed(repeated, "failed")
    retried = api("GET", f"runs/{reused['id']}/jobs")
    assert next(job for job in retried if job["id"] == bad_job["id"])["attempts"] == 1
    assert next(job for job in retried if job["id"] == sibling["id"])["finished_at"] == sibling["finished_at"]
    server.succeed("curl -fsS http://127.0.0.1:8090/health")
    server.succeed("systemctl restart murosd")
    server.wait_for_unit("murosd.service")
    assert api("GET", f"runs/{run['id']}")["config"]["recipes"][0]["name"] == "first"
    with subtest("root flake builds without configuration and ignores obsolete filenames"):
        builder.succeed("cd /srv/git/project; git mv .muros.lua muros.lua; git commit -m 'test:missing canonical recipe'")
        implicit = builder.succeed("git -C /srv/git/project rev-parse HEAD").strip()
        inferred = completed(implicit, "succeeded")
        jobs = api("GET", f"runs/{inferred['id']}/jobs")
        assert len(jobs) == 1 and jobs[0]["attr"] == "checks.${pkgs.stdenv.hostPlatform.system}.proof", jobs
        assert jobs[0]["recipe"] is None and jobs[0]["builder"] == "remote", jobs
        assert jobs[0]["publications"][0]["target_cache"] == "packages", jobs
        builder.succeed("cd /srv/git/project; git rm muros.lua .muros.toml; git commit -m 'test:plain root flake'")
        plain = builder.succeed("git -C /srv/git/project rev-parse HEAD").strip()
        assert len(api("GET", f"runs/{completed(plain, 'succeeded')['id']}/jobs")) == 1
    with subtest("nested flake requires an explicit Lua override"):
        builder.succeed("cd /srv/git/project; mkdir nested; git mv flake.nix nested/flake.nix; git commit -m 'test:nested flake'")
        nested = builder.succeed("git -C /srv/git/project rev-parse HEAD").strip()
        failed = completed(nested, "failed")
        assert "repository needs a root flake.nix or .muros.lua" in failed["error"], failed
        assert api("GET", f"runs/{failed['id']}/jobs") == [], failed
        recovery = commit_script("muros.flake_dir = 'nested'; muros.recipe { name = 'subflake', attribute = 'second' }", "test:explicit subflake recipe")
        assert len(api("GET", f"runs/{completed(recovery, 'succeeded')['id']}/jobs")) == 1
    with subtest("manual trigger fetches new heads and retries unchanged commits without polling"):
        server.succeed("sqlite3 /var/lib/murosd/server.db 'UPDATE repo SET poll_interval=86400;'")
        import time
        time.sleep(2)
        manual = commit_script("muros.flake_dir = 'nested'; muros.recipe { name = 'manual', attribute = 'checks' }", "test:manual trigger head")
        triggered = api("POST", "repos/test/lua/trigger")
        assert triggered["action"] == "queued", triggered
        result = completed(manual, "succeeded")
        assert result["id"] == triggered["run_id"], (result, triggered)
        jobs = api("GET", f"runs/{result['id']}/jobs")
        assert len(jobs) == 1 and jobs[0]["recipe"] == "manual", jobs
        for _ in range(3):
            retriggered = api("POST", "repos/test/lua/trigger")
            assert retriggered["action"] == "restarted" and retriggered["run_id"] == result["id"], retriggered
            completed(manual, "succeeded")
    print("MUROS_MANUAL_TRIGGER_PIPELINE_OK")
    with subtest("Lua release rules override UI defaults before any build is queued"):
        release = commit_script("""
          muros.flake_dir = 'nested'
          muros.trigger = { mode = 'tag', branches = { 'main' }, tags = { 'v*' } }
          muros.cache = { default = 'first-cache', pin = true, pin_name = 'release-{name}-{system}' }
          assert(muros.context.event == 'policy' or muros.context.tag ~= nil)
          muros.recipe { name = 'release', attribute = 'checks' }
        """, "test:release policy")
        api("PUT", "repos/test/lua/settings", {"trigger": {"mode": "push"}, "cache": {"pin": False}})
        server.succeed("sqlite3 /var/lib/murosd/server.db 'UPDATE repo SET poll_interval=1;' && systemctl restart murosd")
        server.wait_until_succeeds("curl -fsS http://127.0.0.1:8090/health")
        time.sleep(3)
        assert not any(run["commit"] == release for run in api("GET", "runs"))
        settings = api("GET", "repos/test/lua/settings")
        assert settings["source"] == ".muros.lua" and settings["effective"]["trigger"]["mode"] == "tag", settings
        builder.succeed("git -C /srv/git/project tag -a v9.0 -m release")
        released = completed(release, "succeeded")
        jobs = api("GET", f"runs/{released['id']}/jobs")
        assert len(jobs) == 1 and jobs[0]["recipe"] == "release", jobs
        assert jobs[0]["publications"][0]["pin_name"] == "release-proof-${pkgs.stdenv.hostPlatform.system}", jobs
        before_count = len(api("GET", "runs"))
        time.sleep(3)
        assert len(api("GET", "runs")) == before_count
    with subtest("UI-only release rules build and pin a repository with no Lua file"):
        api("PUT", "repos/test/lua/settings", {"trigger": {"mode": "tag", "branches": ["main"], "tags": ["v*"], "tags_ignore": ["*-rc*"]},
            "cache": {"default": "first-cache", "pin": True, "pin_name": "ui-{name}-{system}"}})
        builder.succeed("cd /srv/git/project && git rm .muros.lua && git mv nested/flake.nix flake.nix && git commit -m 'test:UI-only release'")
        ui_release = builder.succeed("git -C /srv/git/project rev-parse HEAD").strip()
        builder.succeed("git -C /srv/git/project tag v9.1-rc1")
        time.sleep(3)
        assert not any(run["commit"] == ui_release for run in api("GET", "runs"))
        builder.succeed("git -C /srv/git/project tag -a v9.1 -m release")
        result = completed(ui_release, "succeeded")
        jobs = api("GET", f"runs/{result['id']}/jobs")
        assert len(jobs) == 1 and jobs[0]["recipe"] is None, jobs
        publication = jobs[0]["publications"][0]
        assert publication["pin_name"] == "ui-proof-${pkgs.stdenv.hostPlatform.system}" and publication["status"] == "succeeded", jobs
        settings = api("GET", "repos/test/lua/settings")
        assert settings["source"] == "UI" and settings["effective"]["cache"]["pin"], settings
    print("MUROS_FILE_AND_UI_RELEASE_RULES_OK")
    print("MUROS_LUA_RECIPES_OK")
  '';
}
