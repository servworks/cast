{ pkgs, package, module, source, craneSource, checks }:
let
  system = pkgs.stdenv.hostPlatform.system;
  keys = import (pkgs.path + "/nixos/tests/ssh-keys.nix") pkgs;
  inputs = map (check: check.drvPath) (builtins.attrValues checks);
  atticConfig = (pkgs.formats.toml {}).generate "selfhost-attic.toml" {
    listen = "0.0.0.0:8080"; api-endpoint = "http://origin:8080/";
    database.url = "sqlite:///var/lib/atticd/server.db?mode=rwc";
    storage = { type = "local"; path = "/var/lib/atticd/storage"; };
    chunking = { nar-size-threshold = 65536; min-size = 16384; avg-size = 65536; max-size = 262144; };
    compression.type = "zstd"; garbage-collection.interval = "0s"; jwt = {};
  };
  common = { ... }: {
    nix.settings = { experimental-features = [ "nix-command" "flakes" ]; substituters = pkgs.lib.mkForce []; };
    environment.systemPackages = [ pkgs.jq ];
    virtualisation.additionalPaths = inputs ++ [ pkgs.path craneSource ];
    virtualisation.diskSize = 32768;
  };
in pkgs.testers.runNixOSTest {
  name = "cast-selfhost-ci";
  nodes = {
    origin = { ... }: {
      imports = [ common ];
      systemd.tmpfiles.rules = [ "d /var/lib/atticd 0755 root root -" ];
      systemd.services.atticd = {
        wantedBy = [ "multi-user.target" ];
        environment.ATTIC_SERVER_TOKEN_HS256_SECRET_BASE64 = "MDEyMzQ1Njc4OTAxMjM0NTY3ODkwMTIzNDU2Nzg5MDE=";
        serviceConfig.ExecStart = "${pkgs.attic-server}/bin/atticd -f ${atticConfig}";
      };
      systemd.services.git-fixture = {
        wantedBy = [ "multi-user.target" ]; path = [ pkgs.git pkgs.coreutils pkgs.nix ];
        preStart = ''
          mkdir -p /srv/git/cast/source
          cp -R ${source}/. /srv/git/cast/source/
          chmod -R u+w /srv/git/cast
          cd /srv/git/cast
          cp source/tests/vm/selfhost.cast.lua .cast.lua
          git init -b main; git config user.name fixture; git config user.email fixture@example.org
          git add .
          nix flake lock ./source --override-input nixpkgs path:${pkgs.path} --override-input crane path:${craneSource}
          git add source/flake.lock; git commit -m 'test:offline self-hosted CI'
          chmod -R a+rX /srv/git
        '';
        serviceConfig.ExecStart = "${pkgs.git}/bin/git daemon --reuseaddr --export-all --base-path=/srv/git /srv/git";
      };
      services.nginx = {
        enable = true;
        virtualHosts.upstream = {
          listen = [ { addr = "0.0.0.0"; port = 8081; } ];
          root = pkgs.writeTextDir "nix-cache-info" "StoreDir: /nix/store\n";
        };
        virtualHosts.cache = {
          listen = [ { addr = "0.0.0.0"; port = 8082; } ];
          locations."/" = {
            proxyPass = "http://127.0.0.1:8080";
            extraConfig = ''
              client_max_body_size 0;
              proxy_request_buffering off;
              proxy_set_header X-Attic-Nar-Info-Preamble-Size $http_x_bank_nar_info_preamble_size;
            '';
          };
        };
      };
      environment.systemPackages = [ pkgs.git pkgs.attic-server pkgs.sqlite ];
      networking.firewall.allowedTCPPorts = [ 9418 8080 8081 8082 ];
      virtualisation.memorySize = 2048;
    };
    builder = { ... }: {
      environment.systemPackages = [ pkgs.bash ];
      imports = [ common (import ./worker-node.nix { inherit keys; cores = 4; maxJobs = 1; }) ];
      nix.settings.max-jobs = 1;
      services.openssh.hostKeys = [ { type = "ed25519"; path = "/etc/ssh/test_host_key"; } ];
      systemd.tmpfiles.rules = [ "C /etc/ssh/test_host_key 0600 root root - ${keys.snakeOilEd25519PrivateKey}" ];
      virtualisation.memorySize = 8192;
      virtualisation.cores = 4;
    };
    server = { ... }: {
      imports = [ common module ];
      services.castd = {
        enable = true; inherit package;
        credentials = { token-secret = "/var/lib/cast-token"; builder-key = "/var/lib/cast-ssh"; };
        settings = {
          listen = "127.0.0.1:8090"; polling.spread = "0s";
          eval = { workers = 1; max-memory-size = 1024; memory-limit = 2048 * 1024 * 1024; timeout = "5m"; };
          build = { max-concurrent = 1; timeout = "30m"; max-silent-time = "20m"; ssh-key-file = "/run/credentials/castd.service/builder-key"; };
          publish = {
            bank-endpoint = "http://origin:8082"; direct-endpoint = "http://origin:8082"; upstream = "http://origin:8081";
            bank-token-file = "/var/lib/castd/bank-token";
          };
          token.hs256-secret-file = "/run/credentials/castd.service/token-secret";
        };
      };
      systemd.tmpfiles.rules = [
        "f /var/lib/cast-token 0600 castd castd - 01234567890123456789012345678901"
        "C /var/lib/cast-ssh 0600 castd castd - ${keys.snakeOilPrivateKey}"
      ];
      environment.systemPackages = [ package ];
      virtualisation.memorySize = 4096;
    };
  };
  testScript = ''
    import json
    import shlex
    import time
    expected = json.loads(${builtins.toJSON (builtins.toJSON (builtins.mapAttrs (_: check: {
      drv = check.drvPath; output = check.outPath;
    }) checks))})
    start_all()
    origin.wait_for_unit("git-fixture.service")
    origin.wait_for_unit("atticd.service")
    origin.wait_for_unit("nginx.service")
    builder.wait_for_unit("sshd.service")
    server.wait_for_unit("castd.service")
    for machine in [server, builder]:
        for check in expected.values():
            machine.succeed("nix-store --check-validity " + check["output"])
            machine.succeed("nix-store --delete " + check["output"])
            machine.fail("nix-store --check-validity " + check["output"])
    revision = origin.succeed("git -C /srv/git/cast rev-parse HEAD").strip()
    cache_token = origin.succeed("ATTIC_SERVER_TOKEN_HS256_SECRET_BASE64=MDEyMzQ1Njc4OTAxMjM0NTY3ODkwMTIzNDU2Nzg5MDE= atticadm -f ${atticConfig} make-token --sub selfhost --validity 1h --push '*' --pull '*' --create-cache '*'").strip()
    body = json.dumps({"keypair": "Generate", "is_public": True, "store_dir": "/nix/store", "priority": 40, "upstream_cache_key_names": []})
    origin.succeed(f"curl -fsS -X POST -H 'Authorization: Bearer {cache_token}' -H 'Content-Type: application/json' --data {shlex.quote(body)} http://127.0.0.1:8080/_api/v1/cache-config/cast-ci")
    server.succeed("printf %s " + shlex.quote(cache_token) + " > /var/lib/castd/bank-token; chown castd:castd /var/lib/castd/bank-token; chmod 600 /var/lib/castd/bank-token")
    server.succeed("install -o castd -g castd -m 600 /var/lib/cast-token /var/lib/castd/test-key")
    server.succeed("""printf '[token]\\nhs256-secret-file = "/var/lib/castd/test-key"\\n' > /var/lib/castd/adm.toml""")
    token = server.succeed("cast admin -f /var/lib/castd/adm.toml make-token --sub selfhost --admin '*/*'").strip()

    def api(method, path, body=None):
        command = f"curl -fsS -X {method} -H 'Authorization: Bearer {token}' -H 'Content-Type: application/json' "
        if body is not None:
            command += "--data " + shlex.quote(json.dumps(body)) + " "
        text = server.succeed(command + f"http://127.0.0.1:8090/api/v1/{path}")
        return json.loads(text) if text.strip() else None

    ${import ./enroll-worker.nix { inherit pkgs; }}
    api("POST", "builders", {"name": "remote", "address": "builder", "systems": ["${system}"], "enabled": True, "host_key": "${builtins.concatStringsSep " " (pkgs.lib.take 2 (pkgs.lib.splitString " " keys.snakeOilEd25519PublicKey))}"})
    verify_worker()
    api("POST", "repos", {"owner": "self", "name": "cast", "url": "git://origin/cast", "poll_interval": 2})
    api("PUT", "repos/self/cast/caches", {"caches": ["cast-ci"]})
    try:
        deadline = time.monotonic() + 2700
        next_progress = time.monotonic()
        while time.monotonic() < deadline:
            runs = api("GET", "repos/self/cast/runs")
            if len(runs) == 1 and runs[0]["status"] in {"succeeded", "failed"}:
                break
            if time.monotonic() >= next_progress:
                progress = api("GET", f"runs/{runs[0]['id']}/jobs") if len(runs) == 1 else []
                print("CAST_SELFHOST_PROGRESS", json.dumps([{key: job[key] for key in ["attr", "status", "attempts", "error"]} for job in progress]), flush=True)
                print(builder.succeed("ps -C rustc -o pid,etime,time,pcpu,comm --no-headers || true"), flush=True)
                next_progress = time.monotonic() + 60
            time.sleep(1)
        else:
            raise AssertionError("self-hosted CI exceeded its 2700-second fixture deadline")
        run = api("GET", "repos/self/cast/runs")[0]
        jobs = api("GET", f"runs/{run['id']}/jobs")
        assert run["status"] == "succeeded" and run["commit"] == revision, (run, jobs)
    except Exception:
        print(server.succeed("journalctl -u castd --no-pager -n 150"))
        for run in api("GET", "repos/self/cast/runs"):
            failed_jobs = api("GET", f"runs/{run['id']}/jobs")
            print(failed_jobs)
            for job in failed_jobs:
                if job["log_id"] is not None:
                    print(server.succeed(f"curl -fsS http://127.0.0.1:8090/api/v1/jobs/{job['id']}/log"))
            print(server.succeed(f"curl -fsS http://127.0.0.1:8090/api/v1/runs/{run['id']}/log"))
        raise
    assert {job["source_attr"] for job in jobs} == set(expected), jobs
    assert all(job["recipe"] == "ci" and job["attr"] == "ci::" + job["source_attr"] for job in jobs), jobs
    for job in jobs:
        name = job["source_attr"]
        assert job["drv_path"] == expected[name]["drv"], (job, expected[name])
        assert job["outputs"] == [expected[name]["output"]], job
        assert job["status"] == "succeeded" and job["cache_status"] == "notBuilt" and job["builder"] == "remote", job
        attempts = api("GET", f"jobs/{job['id']}/attempts")
        assert len(attempts) == 1 and attempts[0]["status"] == "succeeded" and attempts[0]["observations_complete"], attempts
        observed = api("GET", f"attempts/{attempts[0]['id']}/observations")["records"]
        assert any(row["kind"] == "execution" and row["derivation"] == job["drv_path"] and row["endpoint"] == "ssh-ng://nix-ssh@builder" and row["authorized"] for row in observed), observed
        assert len(job["publications"]) == 1 and job["publications"][0]["status"] == "succeeded", job
        build_log = builder.succeed("nix-store -l " + shlex.quote(job["drv_path"]))
        assert {"fmt": "cargo fmt", "clippy": "-D warnings", "tests": "test result: ok"}[name] in build_log, build_log
        server.succeed(f"curl -fsS http://127.0.0.1:8090/api/v1/jobs/{job['id']}/log > /tmp/selfhost-{name}.log")
        server.copy_from_vm(f"/tmp/selfhost-{name}.log")
    query = "SELECT o.store_path FROM object o JOIN cache c ON o.cache_id=c.id WHERE c.name='cast-ci';"
    published = origin.succeed("sqlite3 /var/lib/atticd/server.db " + shlex.quote(query)).splitlines()
    closure = set(server.succeed("nix path-info --recursive " + " ".join(check["output"] for check in expected.values())).splitlines())
    assert set(published) == closure, (published, closure)
    report = {"revision": revision, "jobs": jobs, "published": published, "source": "${source}"}
    server.succeed("printf %s " + shlex.quote(json.dumps(report, indent=2)) + " > /tmp/selfhost-report.json")
    server.copy_from_vm("/tmp/selfhost-report.json")
    print("CAST_SELFHOST_CI_OK", json.dumps(report))
  '';
}
