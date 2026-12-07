{ pkgs, package, module }:
let
  keys = import (pkgs.path + "/nixos/tests/ssh-keys.nix") pkgs;
  system = pkgs.stdenv.hostPlatform.system;
  fixture = pkgs.writeText "fairness-flake.nix" ''
    { outputs = _: let
      owner = builtins.replaceStrings [ "\n" ] [ "" ] (builtins.readFile ./owner);
      job = index: builtins.derivation {
        name = "muros-fairness-''${owner}-''${index}"; system = "${system}";
        builder = "/bin/sh";
        args = [ "-c" "echo fairness-start-''${owner}-''${index} >&2; while [ ! -e /run/fairness/''${owner}-''${index} ]; do ${pkgs.busybox}/bin/sleep 0.1; done; echo ''${owner}-''${index} > $out" ];
      };
    in { checks.${system} = { one = job "one"; two = job "two"; three = job "three"; }; }; }
  '';
in pkgs.testers.runNixOSTest {
  name = "muros-scheduler-fairness";
  nodes = {
    builder = { ... }: {
      environment.systemPackages = [ pkgs.bash ];
      imports = [ (import ./worker-node.nix { inherit keys; }) ];
      nix.settings = {
        experimental-features = [ "nix-command" ]; substituters = pkgs.lib.mkForce []; max-jobs = 2;
        extra-sandbox-paths = [ "/run/fairness" "${pkgs.busybox}" ];
      };
      services.openssh.hostKeys = [ { type = "ed25519"; path = "/etc/ssh/test_host_key"; } ];
      systemd.tmpfiles.rules = [
        "C /etc/ssh/test_host_key 0600 root root - ${keys.snakeOilEd25519PrivateKey}"
        "d /run/fairness 0755 root root -"
      ];
      systemd.services.git-fixture = {
        wantedBy = [ "multi-user.target" ]; path = [ pkgs.git pkgs.coreutils ];
        preStart = ''
          for repo in alpha beta gamma; do
            mkdir -p /srv/git/$repo; cd /srv/git/$repo
            git init -b main; git config user.name fixture; git config user.email fixture@example.org
            cp ${fixture} flake.nix; echo "$repo" > owner
            git add .; git commit -m 'test:scheduler fairness'
          done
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
          build = { max-concurrent = 1; timeout = "3m"; max-silent-time = "2m"; ssh-key-file = "/run/credentials/murosd.service/builder-key"; };
          token.hs256-secret-file = "/run/credentials/murosd.service/token-secret";
        };
      };
      systemd.tmpfiles.rules = [
        "f /var/lib/muros-token 0600 murosd murosd - 01234567890123456789012345678901"
        "C /var/lib/muros-ssh 0600 murosd murosd - ${keys.snakeOilPrivateKey}"
      ];
      nix.settings.substituters = pkgs.lib.mkForce [];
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
    token = server.succeed("muros admin -f /var/lib/murosd/adm.toml make-token --sub fairness --admin '*/*'").strip()

    def api(method, path, body=None):
        command = f"curl -fsS -X {method} -H 'Authorization: Bearer {token}' -H 'Content-Type: application/json' "
        if body is not None:
            command += "--data " + shlex.quote(json.dumps(body)) + " "
        text = server.succeed(command + f"http://127.0.0.1:8090/api/v1/{path}")
        return json.loads(text) if text.strip() else None

    ${import ./enroll-worker.nix { inherit pkgs; }}
    api("POST", "builders", {"name": "remote", "address": "builder", "systems": ["${system}"], "jobs": 2, "enabled": True, "host_key": "${builtins.concatStringsSep " " (pkgs.lib.take 2 (pkgs.lib.splitString " " keys.snakeOilEd25519PublicKey))}"})
    verify_worker()
    runs = {}
    for owner in ["alpha", "beta", "gamma"]:
        api("POST", "repos", {"owner": "test", "name": owner, "url": f"git://builder/{owner}", "poll_interval": 1})
        server.wait_until_succeeds(f"""curl -fsS http://127.0.0.1:8090/api/v1/repos/test/{owner}/runs | jq -e 'length == 1 and .[0].status == "building"'""", timeout=60)
        runs[owner] = api("GET", f"repos/test/{owner}/runs")[0]["id"]
        server.wait_until_succeeds(f"""curl -fsS http://127.0.0.1:8090/api/v1/runs/{runs[owner]}/jobs | jq -e 'length == 3'""", timeout=30)
        if owner == "alpha":
            server.wait_until_succeeds(f"""curl -fsS http://127.0.0.1:8090/api/v1/runs/{runs[owner]}/jobs | jq -e 'any(.[]; .status == "building")'""", timeout=30)

    def all_jobs():
        return [(owner, job) for owner, run_id in runs.items() for job in api("GET", f"runs/{run_id}/jobs")]

    assert sum(job["status"] == "queued" for _, job in all_jobs()) == 8
    sequence = []
    for expected_owner in ["alpha", "beta", "gamma"] * 3:
        server.wait_until_succeeds(f"""curl -fsS http://127.0.0.1:8090/api/v1/runs/{runs[expected_owner]}/jobs | jq -e 'any(.[]; .status == "building")'""", timeout=30)
        active = [(owner, job) for owner, job in all_jobs() if job["status"] == "building"]
        assert len(active) == 1 and active[0][0] == expected_owner, active
        owner, job = active[0]
        name = job["attr"].rsplit(".", 1)[1]
        marker = f"{owner}-{name}"
        server.wait_until_succeeds(f"curl -fsS http://127.0.0.1:8090/api/v1/jobs/{job['id']}/log | grep fairness-start-{marker}", timeout=30)
        server.sleep(1)
        assert sum(j["status"] == "building" for _, j in all_jobs()) == 1
        builder.succeed("touch /run/fairness/" + marker)
        server.wait_until_succeeds(f"""curl -fsS http://127.0.0.1:8090/api/v1/runs/{runs[owner]}/jobs | jq -e 'any(.[]; .id == "{job["id"]}" and .status == "succeeded")'""", timeout=30)
        builder.succeed("nix-store -l " + shlex.quote(job["drv_path"]) + " | grep fairness-start-" + marker)
        sequence.append({"owner": owner, "attr": job["attr"], "drv": job["drv_path"]})
    assert len({entry["drv"] for entry in sequence}) == 9, sequence
    server.wait_until_succeeds("""curl -fsS http://127.0.0.1:8090/api/v1/runs | jq -e 'length == 3 and all(.[]; .status == "succeeded")'""", timeout=30)
    server.succeed("printf %s " + shlex.quote(json.dumps(sequence, indent=2)) + " > /tmp/fairness-report.json")
    server.copy_from_vm("/tmp/fairness-report.json")
    print("MUROS_FAIRNESS_OK", json.dumps(sequence))
  '';
}
