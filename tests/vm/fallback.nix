{ pkgs, package, module }:
let
  keys = import (pkgs.path + "/nixos/tests/ssh-keys.nix") pkgs;
  system = pkgs.stdenv.hostPlatform.system;
  hostKey = builtins.concatStringsSep " " (pkgs.lib.take 2 (pkgs.lib.splitString " " keys.snakeOilEd25519PublicKey));
  fixture = pkgs.writeText "fallback-flake.nix" ''
    { outputs = _: let
      step = builtins.replaceStrings [ "\n" ] [ "" ] (builtins.readFile ./step);
    in { checks.${system}.step = builtins.derivation {
      name = "cast-fallback-''${step}"; system = "${system}";
      builder = "/bin/sh"; args = [ "-c" "echo ''${step} > $out" ];
    }; }; }
  '';
  worker = { ... }: {
    imports = [ (import ./worker-node.nix { inherit keys; }) ];
    nix.settings = { experimental-features = [ "nix-command" ]; substituters = pkgs.lib.mkForce [ ]; };
    services.openssh.hostKeys = [ { type = "ed25519"; path = "/etc/ssh/test_host_key"; } ];
    systemd.tmpfiles.rules = [ "C /etc/ssh/test_host_key 0600 root root - ${keys.snakeOilEd25519PrivateKey}" ];
  };
in pkgs.testers.runNixOSTest {
  name = "cast-builder-fallback";
  nodes = {
    first = worker;
    second = worker;
    origin = { ... }: {
      environment.systemPackages = [ pkgs.git ];
      systemd.services.git-fixture = {
        wantedBy = [ "multi-user.target" ]; path = [ pkgs.git pkgs.coreutils ];
        preStart = ''
          mkdir -p /srv/git/project; cd /srv/git/project
          git init -b main; git config user.name fixture; git config user.email fixture@example.org
          cp ${fixture} flake.nix; echo one > step
          git add .; git commit -m 'test:builder fallback'
          chmod -R a+rX /srv/git
        '';
        serviceConfig.ExecStart = "${pkgs.git}/bin/git daemon --reuseaddr --export-all --base-path=/srv/git /srv/git";
      };
      networking.firewall.allowedTCPPorts = [ 9418 ];
    };
    server = { ... }: {
      imports = [ module ];
      services.cast = {
        enable = true; inherit package;
        credentials = { token-secret = "/var/lib/cast-token"; builder-key = "/var/lib/cast-ssh"; };
        settings = {
          listen = "127.0.0.1:8090"; polling.spread = "0s";
          eval = { workers = 1; max-memory-size = 128; memory-limit = 512 * 1024 * 1024; };
          build = { max-concurrent = 1; timeout = "120s"; max-silent-time = "60s"; ssh-key-file = "/run/credentials/cast.service/builder-key"; };
          token.hs256-secret-file = "/run/credentials/cast.service/token-secret";
        };
      };
      systemd.tmpfiles.rules = [
        "f /var/lib/cast-token 0600 cast cast - 01234567890123456789012345678901"
        "C /var/lib/cast-ssh 0600 cast cast - ${keys.snakeOilPrivateKey}"
      ];
      nix.settings.substituters = pkgs.lib.mkForce [ ];
      environment.systemPackages = [ package pkgs.jq ];
      virtualisation.memorySize = 1536;
    };
  };
  testScript = ''
    import json
    import shlex
    start_all()
    origin.wait_for_unit("git-fixture.service")
    first.wait_for_unit("sshd.service")
    second.wait_for_unit("sshd.service")
    server.wait_for_unit("cast.service")
    server.succeed("install -o cast -g cast -m 600 /var/lib/cast-token /var/lib/cast/test-key")
    server.succeed("""printf '[token]\\nhs256-secret-file = "/var/lib/cast/test-key"\\n' > /var/lib/cast/adm.toml""")
    token = server.succeed("cast admin -f /var/lib/cast/adm.toml make-token --sub fallback --admin '*/*'").strip()
    server.succeed(f"cast login test http://127.0.0.1:8090 '{token}'")

    def api(method, path, body=None):
        command = f"curl -fsS -X {method} -H 'Authorization: Bearer {token}' -H 'Content-Type: application/json' "
        if body is not None:
            command += "--data " + shlex.quote(json.dumps(body)) + " "
        text = server.succeed(command + f"http://127.0.0.1:8090/api/v1/{path}")
        return json.loads(text) if text.strip() else None

    ${import ./enroll-worker.nix { inherit pkgs; }}
    for name in ["second", "first"]:
        api("POST", "builders", {"name": name, "address": name, "systems": ["${system}"], "enabled": True, "host_key": "${hostKey}"})
        verify_worker(name)
    server.succeed("cast builder system set ${system} first second")
    route = json.loads(server.succeed("cast --json builder system ls"))[0]
    assert route["builder_name"] == "first" and [b["name"] for b in route["builders"]] == ["first", "second"], route

    def scheduled():
        return server.succeed("cat /var/lib/cast/machines")

    def built(count):
        server.wait_until_succeeds(f"""curl -fsS http://127.0.0.1:8090/api/v1/runs | jq -e 'length == {count} and all(.[]; .status | IN("succeeded", "failed"))'""", timeout=180)
        run = max(api("GET", "runs"), key=lambda run: run["created_at"])
        job = api("GET", f"runs/{run['id']}/jobs")[0]
        output = server.succeed(f"curl -fsS http://127.0.0.1:8090/api/v1/jobs/{job['id']}/log")
        assert job["status"] == "succeeded", (job, output)
        return job["builder"], output

    def push(step):
        server.sleep(1)
        origin.succeed(f"cd /srv/git/project && echo {step} > step && git commit -qam 'test:{step}'")

    api("POST", "repos", {"owner": "test", "name": "project", "url": "git://origin/project", "poll_interval": 1})
    builder, output = built(1)
    assert builder == "first" and "passed over" not in output, (builder, output)
    assert "@first" in scheduled() and "@second" not in scheduled(), scheduled()

    with subtest("an outage no health check has seen yet"):
        first.succeed("iptables -I INPUT -p tcp --dport 22 -j DROP; ip6tables -I INPUT -p tcp --dport 22 -j DROP")
        push("two")
        builder, output = built(2)
        assert builder == "second" and "building on fallback builder second" in output, (builder, output)
        second.succeed("ls /nix/store | grep cast-fallback-two")

    with subtest("a known outage"):
        assert api("POST", "builders/first/check")["reachable"] is False
        assert "@second" in scheduled() and "@first" not in scheduled(), scheduled()
        push("three")
        assert built(3)[0] == "second"

    with subtest("the first choice takes over again"):
        first.succeed("iptables -D INPUT -p tcp --dport 22 -j DROP; ip6tables -D INPUT -p tcp --dport 22 -j DROP")
        assert api("POST", "builders/first/check")["reachable"] is True
        push("four")
        builder, output = built(4)
        assert builder == "first" and "passed over" not in output, (builder, output)
        first.succeed("ls /nix/store | grep cast-fallback-four")
    print("CAST_FALLBACK_OK")
  '';
}
