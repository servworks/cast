{ pkgs, package, module }:
let
  keys = import (pkgs.path + "/nixos/tests/ssh-keys.nix") pkgs;
  system = pkgs.stdenv.hostPlatform.system;
  pinService = pkgs.fetchurl {
    url = "https://raw.githubusercontent.com/bresilla/nixos/53a704a75e49e4b17eb5c3c8419609872f31da59/shared/services/server/cache/ui.py";
    sha256 = "b47a1f8647225156a45fc40a5288fee6e95bae196a05106336397eb1583905b5";
  };
  atticConfig = (pkgs.formats.toml {}).generate "attic-test.toml" {
    listen = "0.0.0.0:8080";
    api-endpoint = "http://origin:8080/";
    database.url = "sqlite:///var/lib/atticd/server.db?mode=rwc";
    storage = { type = "local"; path = "/var/lib/atticd/storage"; };
    chunking = { nar-size-threshold = 65536; min-size = 16384; avg-size = 65536; max-size = 262144; };
    compression.type = "zstd";
    garbage-collection.interval = "0s";
    jwt = {};
  };
  fixture = pkgs.writeText "publish-flake.nix" ''
    { inputs.nixpkgs.url = "path:${pkgs.path}";
      outputs = { nixpkgs, ... }: let
      pkgs = import nixpkgs { system = "${system}"; };
      version = builtins.replaceStrings [ "\n" ] [ "" ] (builtins.readFile ./version);
      dep = pkgs.runCommand "muros-publish-dep" {} "echo dependency > $out";
    in { checks.${system} = {
      upstream = pkgs.hello;
      custom = pkgs.runCommand ("muros-custom-" + version) {} (
        if version == "broken" then "exit 1"
        else "echo ''${dep} ''${pkgs.hello} > $out"
      );
      large = pkgs.runCommand "muros-large" {} "dd if=/dev/zero of=$out bs=1000000 count=96 status=none";
    }; }; }
  '';
  repoConfig = pkgs.writeText "muros.lua" ''
    muros.branches = { "feature/*" }
    muros.cache = {
      pin = true,
      pin_name = "{name}-{system}",
      no_pin = { "upstream", "large" },
      rules = { { "custom", "custom" }, { "large", "bulk" }, { "*", "packages" } },
    }
    muros.recipe { name = "checks" }
  '';
  upstreamOnly = pkgs.writeText "upstream-only-flake.nix" ''
    { inputs.nixpkgs.url = "path:${pkgs.path}";
      outputs = { nixpkgs, ... }: {
        checks.${system}.upstream = (import nixpkgs { system = "${system}"; }).hello;
      };
    }
  '';
  upstreamPin = pkgs.writeText "upstream-pin.lua" ''
    muros.cache = { pin = true, pin_name = "{name}-{system}" }
    muros.recipe { name = "checks" }
  '';
in pkgs.testers.runNixOSTest {
  name = "muros-publish";
  nodes = {
    origin = { ... }: {
      imports = [ (import ./worker-node.nix { inherit keys; }) ];
      nix.settings = { experimental-features = [ "nix-command" "flakes" ]; substituters = pkgs.lib.mkForce []; max-jobs = 2; };
      services.openssh.hostKeys = [ { type = "ed25519"; path = "/etc/ssh/test_host_key"; } ];
      systemd.tmpfiles.rules = [
        "C /etc/ssh/test_host_key 0600 root root - ${keys.snakeOilEd25519PrivateKey}"
        "d /var/lib/atticd 0755 root root -" "d /var/lib/publish-fixture 0755 root root -"
      ];
      systemd.services.atticd = {
        wantedBy = [ "multi-user.target" ];
        environment.ATTIC_SERVER_TOKEN_HS256_SECRET_BASE64 = "MDEyMzQ1Njc4OTAxMjM0NTY3ODkwMTIzNDU2Nzg5MDE=";
        serviceConfig.ExecStart = "${pkgs.attic-server}/bin/atticd -f ${atticConfig}";
      };
      systemd.services.publish-fixture = {
        wantedBy = [ "multi-user.target" ]; after = [ "atticd.service" ];
        path = [ pkgs.nix pkgs.coreutils ];
        preStart = "mkdir -p /srv/upstream; nix copy --to file:///srv/upstream ${pkgs.hello}";
        serviceConfig.ExecStart = "${pkgs.python3}/bin/python ${./publish-services.py} ${pinService}";
      };
      systemd.services.git-fixture = {
        wantedBy = [ "multi-user.target" ]; path = [ pkgs.git pkgs.coreutils pkgs.nix ];
        preStart = ''
          mkdir -p /srv/git/project; cd /srv/git/project
          git init -b main; git config user.name fixture; git config user.email fixture@example.org
          cp ${fixture} flake.nix; cp ${repoConfig} .muros.lua; echo one > version
          git add .; nix flake lock; git add flake.lock
          git commit -m 'test:publish fixture'; chmod -R a+rX /srv/git
        '';
        serviceConfig.ExecStart = "${pkgs.git}/bin/git daemon --reuseaddr --export-all --base-path=/srv/git /srv/git";
      };
      environment.systemPackages = [ pkgs.git pkgs.bash pkgs.sqlite pkgs.jq pkgs.attic-server pkgs.hello ];
      system.extraDependencies = [ pkgs.stdenvNoCC ];
      networking.firewall.allowedTCPPorts = [ 9418 8080 8081 8082 8083 8084 8085 ];
      virtualisation.memorySize = 2048;
    };
    server = { ... }: {
      imports = [ module ];
      services.murosd = {
        enable = true; inherit package;
        database.createLocally = true;
        credentials = { token-secret = "/var/lib/muros-token"; builder-key = "/var/lib/muros-ssh"; };
        settings = {
          listen = "127.0.0.1:8090"; polling.spread = "0s";
          eval = { workers = 1; max-memory-size = 512; memory-limit = 1024 * 1024 * 1024; };
          build = { max-concurrent = 1; timeout = "2m"; max-silent-time = "1m"; ssh-key-file = "/run/credentials/murosd.service/builder-key"; };
          publish = {
            attic-endpoint = "http://origin:8081"; direct-endpoint = "http://origin:8082";
            upstream = "http://origin:8083"; pin-endpoint = "http://origin:8084";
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
      nix.settings.substituters = pkgs.lib.mkForce [];
      environment.systemPackages = [ package pkgs.jq pkgs.sqlite ];
      virtualisation.additionalPaths = [ pkgs.hello pkgs.path ];
      system.extraDependencies = [ pkgs.stdenvNoCC ];
      virtualisation.memorySize = 2048;
    };
    consumer = { ... }: {
      nix.settings = { experimental-features = [ "nix-command" ]; substituters = pkgs.lib.mkForce []; };
      virtualisation.memorySize = 768;
    };
  };
  testScript = ''
    import json
    import shlex
    start_all()
    origin.wait_for_unit("atticd.service")
    origin.wait_for_unit("publish-fixture.service")
    origin.wait_for_unit("git-fixture.service")
    origin.wait_for_unit("sshd.service")
    server.wait_for_unit("murosd.service")
    attic_token = origin.succeed("ATTIC_SERVER_TOKEN_HS256_SECRET_BASE64=MDEyMzQ1Njc4OTAxMjM0NTY3ODkwMTIzNDU2Nzg5MDE= atticadm -f ${atticConfig} make-token --sub fixture --validity 1h --push '*' --pull '*' --create-cache '*' --configure-cache '*'").strip()
    server.succeed("printf %s " + shlex.quote(attic_token) + " > /var/lib/murosd/attic-token; chown murosd:murosd /var/lib/murosd/attic-token; chmod 600 /var/lib/murosd/attic-token")
    cache_keys = {}
    for cache in ["custom", "bulk", "packages"]:
        body = json.dumps({"keypair":"Generate", "is_public":True, "store_dir":"/nix/store", "priority":40, "upstream_cache_key_names":[]})
        origin.succeed(f"curl -fsS -X POST -H 'Authorization: Bearer {attic_token}' -H 'Content-Type: application/json' --data " + shlex.quote(body) + f" http://127.0.0.1:8080/_api/v1/cache-config/{cache}")
        cache_keys[cache] = json.loads(origin.succeed(f"curl -fsS -H 'Authorization: Bearer {attic_token}' http://127.0.0.1:8080/_api/v1/cache-config/{cache}"))["public_key"]
    server.succeed("install -o murosd -g murosd -m 600 /var/lib/muros-token /var/lib/murosd/test-key")
    server.succeed("""printf '[token]\\nhs256-secret-file = "/var/lib/murosd/test-key"\\n[database]\\nurl = "postgresql:///murosd?host=/run/postgresql&user=murosd"\\n' > /var/lib/murosd/adm.toml""")
    token = server.succeed("sudo -u murosd muros admin -f /var/lib/murosd/adm.toml make-token --sub test --admin '*/*'").strip()

    def api(method, path, body=None):
        server.succeed("printf %s " + shlex.quote(json.dumps(body)) + " > /tmp/request.json")
        text = server.succeed(f"curl -fsS -X {method} -H 'Authorization: Bearer {token}' -H 'Content-Type: application/json' --data-binary @/tmp/request.json http://127.0.0.1:8090/api/v1/{path}")
        return json.loads(text) if text.strip() else None

    def events():
        return json.loads(origin.succeed("curl -fsS http://127.0.0.1:8085"))

    def pins():
        return json.loads(origin.succeed("cat /var/lib/publish-fixture/pins.json"))

    def wait_run(revision, status="succeeded"):
        try:
            server.wait_until_succeeds(f"curl -fsS http://127.0.0.1:8090/api/v1/runs | jq -e 'any(.[]; .commit == \"{revision}\" and (.status == \"{status}\" or .status == \"failed\"))'", timeout=180)
        except Exception:
            for parent in api("GET", "runs"):
                if parent["commit"] == revision:
                    print(parent)
                    print(api("GET", f"runs/{parent['id']}/jobs"))
            print(events())
            print(origin.succeed("journalctl -u atticd -u publish-fixture --no-pager -n 100"))
            raise
        parent = next(r for r in api("GET", "runs") if r["commit"] == revision)
        if parent["status"] != status:
            print(parent)
            print(api("GET", f"runs/{parent['id']}/jobs"))
            print(server.succeed(f"curl -fsS http://127.0.0.1:8090/api/v1/runs/{parent['id']}/log"))
            raise AssertionError("run failed before expected checkpoint")
        return parent, api("GET", f"runs/{parent['id']}/jobs")

    def change(version, branch="main"):
        origin.succeed(f"cd /srv/git/project; git checkout {branch}; echo {version} > version; git add version; git commit -m 'test:{version}'")
        return origin.succeed("git -C /srv/git/project rev-parse HEAD").strip()

    ${import ./enroll-worker.nix { inherit pkgs; }}
    api("POST", "builders", {"name":"remote", "address":"origin", "systems":["${system}"], "enabled":True, "host_key":"${builtins.concatStringsSep " " (pkgs.lib.take 2 (pkgs.lib.splitString " " keys.snakeOilEd25519PublicKey))}"})
    verify_worker()
    api("POST", "repos", {"owner":"test", "name":"project", "url":"git://origin/project", "poll_interval":1})
    api("PUT", "repos/test/project/caches", {"caches": ["packages", "custom", "bulk"]})
    revision = origin.succeed("git -C /srv/git/project rev-parse HEAD").strip()
    parent, jobs = wait_run(revision)
    by_name = {j["attr"].rsplit(".", 1)[1]:j for j in jobs}
    assert len(jobs) == 3 and all(j["publications"][0]["status"] == "succeeded" for j in jobs), jobs
    uploads = [e for e in events() if e["kind"] == "upload"]
    custom = [e for e in uploads if e["metadata"]["cache"] == "custom"]
    assert len(custom) == 2 and len(uploads) == 3, uploads
    assert all(e["status"] == 200 for e in uploads), uploads
    large = next(e for e in uploads if e["metadata"]["cache"] == "bulk")
    assert large["size"] > 95_000_000 and large["port"] == 8082, large
    assert all(e["port"] == 8081 for e in custom), custom
    assert not any(e.get("leaked") for e in events()), events()
    assert by_name["upstream"]["outputs"] == ["${pkgs.hello}"], by_name
    original_pin = by_name["custom"]["outputs"][0]
    upstream_closure = set(origin.succeed("nix path-info --recursive ${pkgs.hello}").splitlines())
    custom_closure = set(server.succeed("nix path-info --recursive " + shlex.quote(original_pin)).splitlines())
    assert {e["metadata"]["store_path"] for e in custom} == custom_closure - upstream_closure
    queried = {e["path"] for e in events() if e["kind"] == "head"}
    assert all("/" + path.split("/")[-1][:32] + ".narinfo" in queried for path in upstream_closure)
    pin_name = "custom-${system}"
    assert pins()[pin_name]["storePath"] == original_pin
    assert set(pins()) == {pin_name}
    for cache, expected in [("packages", 0), ("custom", 2), ("bulk", 1)]:
        assert int(origin.succeed(f"sqlite3 /var/lib/atticd/server.db \"SELECT count(*) FROM object o JOIN cache c ON o.cache_id=c.id WHERE c.name='{cache}';\"")) == expected

    origin.succeed("touch /var/lib/publish-fixture/fail-upstream")
    revision = change("two")
    pending, _ = wait_run(revision, "building")
    server.wait_until_succeeds(f"curl -fsS http://127.0.0.1:8090/api/v1/runs/{pending['id']}/jobs | jq -e '[.[].publications[]] | any(.[]; (.last_error // \"\") | contains(\"503\"))'", timeout=90)
    server.wait_until_succeeds(f"curl -fsS http://127.0.0.1:8090/api/v1/runs/{pending['id']}/jobs | jq -e 'length == 3 and all(.[]; (.publications | length) == 1)'", timeout=90)
    assert pins()[pin_name]["storePath"] == original_pin
    assert len([e for e in events() if e["kind"] == "upload"]) == 3
    server.succeed("systemctl kill --kill-whom=all --signal=KILL murosd.service")
    server.wait_until_succeeds("systemctl is-active murosd.service", timeout=30)
    server.wait_until_succeeds("curl -fsS http://127.0.0.1:8090/health", timeout=15)
    origin.succeed("touch /var/lib/publish-fixture/fail-after-upload; rm /var/lib/publish-fixture/fail-upstream")
    parent, jobs = wait_run(revision)
    new_job = next(j for j in jobs if j["attr"].endswith(".custom"))
    new_pin = new_job["outputs"][0]
    assert new_job["publications"][0]["attempts"] >= 3, new_job
    assert pins()[pin_name]["storePath"] == new_pin != original_pin
    uploads = [e for e in events() if e["kind"] == "upload" and e["metadata"]["store_path"] == new_pin]
    assert len(uploads) == 1 and uploads[0]["backend_status"] == 200 and uploads[0]["status"] == 503, uploads

    origin.succeed("git -C /srv/git/project branch feature/proof")
    revision = change("feature", "feature/proof")
    _, jobs = wait_run(revision)
    assert pins()[pin_name]["storePath"] == new_pin
    assert all(j["publications"][0]["pin_name"] is None for j in jobs), jobs
    revision = change("broken")
    _, jobs = wait_run(revision, "failed")
    broken = next(j for j in jobs if j["attr"].endswith(".custom"))
    assert broken["status"] == "failed" and broken["attempts"] == 1 and broken["publications"] == [], broken
    assert pins()[pin_name]["storePath"] == new_pin

    origin.succeed("touch /var/lib/publish-fixture/fail-target /var/lib/publish-fixture/fail-pin")
    revision = change("five")
    pending, _ = wait_run(revision, "building")
    server.wait_until_succeeds(f"curl -fsS http://127.0.0.1:8090/api/v1/runs/{pending['id']}/jobs | jq -e '[.[].publications[]] | any(.[]; (.last_error // \"\") | contains(\"503\"))'", timeout=90)
    assert pins()[pin_name]["storePath"] == new_pin
    origin.succeed("rm /var/lib/publish-fixture/fail-target")
    origin.wait_until_succeeds("curl -fsS http://127.0.0.1:8085 | jq -e 'any(.[]; .kind == \"pin\" and .status == 503)'", timeout=45)
    assert pins()[pin_name]["storePath"] == new_pin
    origin.succeed("rm /var/lib/publish-fixture/fail-pin")
    _, jobs = wait_run(revision)
    final_pin = next(j for j in jobs if j["attr"].endswith(".custom"))["outputs"][0]
    assert pins()[pin_name]["storePath"] == final_pin

    origin.succeed("touch /var/lib/publish-fixture/delay-old")
    revision = change("delayed")
    old_run, _ = wait_run(revision, "building")
    server.wait_until_succeeds(f"curl -fsS http://127.0.0.1:8090/api/v1/runs/{old_run['id']}/jobs | jq -e 'length == 3 and all(.[]; (.publications | length) == 1) and any(.[].publications[]; (.last_error // \"\") | contains(\"503\"))'", timeout=90)
    revision = change("newest")
    _, jobs = wait_run(revision)
    final_pin = next(j for j in jobs if j["attr"].endswith(".custom"))["outputs"][0]
    assert pins()[pin_name]["storePath"] == final_pin
    pin_writes = len([e for e in events() if e["kind"] == "pin"])
    origin.succeed("rm /var/lib/publish-fixture/delay-old")
    server.wait_until_succeeds(f"curl -fsS http://127.0.0.1:8090/api/v1/runs/{old_run['id']}/jobs | jq -e 'all(.[].publications[]; .status == \"succeeded\")'", timeout=90)
    assert pins()[pin_name]["storePath"] == final_pin
    assert len([e for e in events() if e["kind"] == "pin"]) == pin_writes
    assert set(pins()) == {pin_name}
    consumer.fail("nix path-info " + shlex.quote(final_pin))
    consumer.fail("nix path-info " + shlex.quote(by_name["large"]["outputs"][0]))
    consumer.succeed("nix copy --no-check-sigs --from http://origin:8083 ${pkgs.hello}")
    consumer.succeed("nix-store --realise --option substituters 'http://origin:8080/custom http://origin:8083' --option trusted-public-keys " + shlex.quote(cache_keys["custom"]) + " " + shlex.quote(final_pin))
    consumer.succeed("grep ${pkgs.hello} " + shlex.quote(final_pin))
    consumer.succeed("nix-store --realise --option substituters http://origin:8080/bulk --option trusted-public-keys " + shlex.quote(cache_keys["bulk"]) + " " + shlex.quote(by_name["large"]["outputs"][0]))
    consumer.succeed("test $(stat -c %s " + shlex.quote(by_name["large"]["outputs"][0]) + ") = 96000000")

    upload_count = len([e for e in events() if e["kind"] == "upload"])
    origin.succeed("cd /srv/git/project; cp ${upstreamOnly} flake.nix; cp ${upstreamPin} .muros.lua; git add .; git commit -m 'test:upstream-only pin'")
    revision = origin.succeed("git -C /srv/git/project rev-parse HEAD").strip()
    _, jobs = wait_run(revision, "failed")
    publications = [item for job in jobs for item in job["publications"]]
    assert publications and all(item["status"] == "failed" and "409" in (item["last_error"] or "") for item in publications), jobs
    assert all(job["error"].startswith("publication failed:") for job in jobs if job["publications"]), jobs
    assert len([e for e in events() if e["kind"] == "upload"]) == upload_count
    assert set(pins()) == {pin_name} and pins()[pin_name]["storePath"] == final_pin
    server.wait_until_succeeds("test -z \"$(find /nix/var/nix/gcroots/per-user/muros/publish -type l)\"")
    print("MUROS_PUBLISH_OK")
  '';
}
