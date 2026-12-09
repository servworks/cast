{ pkgs, package, module }:
let
  keys = import (pkgs.path + "/nixos/tests/ssh-keys.nix") pkgs;
  fixture = pkgs.writeText "flake.nix" ''
    { outputs = _: { checks.${pkgs.stdenv.hostPlatform.system} = builtins.listToAttrs (map (name: {
      inherit name; value = builtins.derivation {
        name = "cast-publish-" + name; system = "${pkgs.stdenv.hostPlatform.system}";
        outputs = [ "out" "dev" ]; builder = "/bin/sh";
        args = [ "-c" "echo primary > $out; echo development > $dev" ];
      };
    }) [ "first" "second" ]); }; }
  '';
  record = pkgs.writeShellScript "cast-post-record" ''
    printf '%s\n' "$CI_PUBLICATION_ID" >> recorded
    printf '%s\n' "$CI_OUT" "$CI_REVISION" "$CI_OUTPUTS" > "context-$CI_PUBLICATION_ID"
  '';
  gate = pkgs.writeShellScript "cast-post-gate" ''
    test -f allow || exit 1
    test "$(cat "$CI_OUT")" = primary
    printf '%s\n' "$CI_PUBLICATION_ID" >> completed
  '';
in pkgs.testers.runNixOSTest {
  name = "cast-publish-queue";
  nodes = {
    builder = { ... }: {
      imports = [ (import ./worker-node.nix { inherit keys; }) ];
      nix.settings = { experimental-features = [ "nix-command" ]; substituters = pkgs.lib.mkForce [ ]; max-jobs = 2; };
      services.openssh.hostKeys = [ { type = "ed25519"; path = "/etc/ssh/test_host_key"; } ];
      systemd.tmpfiles.rules = [ "C /etc/ssh/test_host_key 0600 root root - ${keys.snakeOilEd25519PrivateKey}" ];
      environment.systemPackages = [ pkgs.git pkgs.bash ];
      systemd.services.git-fixture = {
        wantedBy = [ "multi-user.target" ]; path = [ pkgs.git pkgs.coreutils ];
        preStart = ''
          mkdir -p /srv/git/project; cd /srv/git/project
          git init -b main; git config user.name fixture; git config user.email fixture@example.org
          cp ${fixture} flake.nix; git add .; git commit -m 'test:publish queue fixture'
          chmod -R a+rX /srv/git
        '';
        serviceConfig.ExecStart = "${pkgs.git}/bin/git daemon --reuseaddr --export-all --base-path=/srv/git /srv/git";
      };
      networking.firewall.allowedTCPPorts = [ 9418 ];
      virtualisation.memorySize = 1536;
    };
    server = { ... }: {
      imports = [ module ];
      services.castd = {
        enable = true; inherit package;
        credentials = { token-secret = "/var/lib/cast-token"; builder-key = "/var/lib/cast-ssh"; };
        settings = {
          listen = "127.0.0.1:8090"; polling.spread = "0s";
          eval = { workers = 1; max-memory-size = 128; memory-limit = 512 * 1024 * 1024; };
          build = {
            max-concurrent = 1; ssh-key-file = "/run/credentials/castd.service/builder-key";
            post-build = [ [ "${record}" ] [ "${gate}" ] ];
          };
          token.hs256-secret-file = "/run/credentials/castd.service/token-secret";
        };
      };
      systemd.tmpfiles.rules = [ "f /var/lib/cast-token 0600 castd castd - 01234567890123456789012345678901" "C /var/lib/cast-ssh 0600 castd castd - ${keys.snakeOilPrivateKey}" ];
      nix.settings.substituters = pkgs.lib.mkForce [ ];
      environment.systemPackages = [ package pkgs.jq pkgs.sqlite ];
      virtualisation.memorySize = 1536;
    };
  };
  testScript = ''
    import json
    import shlex
    start_all()
    builder.wait_for_unit("sshd.service")
    builder.wait_for_unit("git-fixture.service")
    server.wait_for_unit("castd.service")
    server.succeed("install -o castd -g castd -m 600 /var/lib/cast-token /var/lib/castd/test-key")
    server.succeed("""printf '[token]\\nhs256-secret-file = "/var/lib/castd/test-key"\\n' > /var/lib/castd/adm.toml""")
    token = server.succeed("cast admin -f /var/lib/castd/adm.toml make-token --sub test --admin '*/*'").strip()

    def api(method, path, body=None):
        server.succeed("printf %s " + shlex.quote(json.dumps(body)) + " > /tmp/request.json")
        text = server.succeed(f"curl -fsS -X {method} -H 'Authorization: Bearer {token}' -H 'Content-Type: application/json' --data-binary @/tmp/request.json http://127.0.0.1:8090/api/v1/{path}")
        return json.loads(text) if text.strip() else None

    ${import ./enroll-worker.nix { inherit pkgs; }}
    api("POST", "builders", {"name":"remote", "address":"builder", "systems":["${pkgs.stdenv.hostPlatform.system}"], "enabled":True, "host_key":"${builtins.concatStringsSep " " (pkgs.lib.take 2 (pkgs.lib.splitString " " keys.snakeOilEd25519PublicKey))}"})
    verify_worker()
    api("POST", "repos", {"owner":"test", "name":"project", "url":"git://builder/project", "poll_interval":1})
    server.wait_until_succeeds("test $(wc -l < /var/lib/castd/recorded) = 2", timeout=90)
    parent = api("GET", "runs")[0]
    jobs = api("GET", f"runs/{parent['id']}/jobs")
    assert parent["status"] == "building", parent
    assert len(jobs) == 2 and all(j["status"] == "building" and j["attempts"] == 1 for j in jobs), jobs
    for job in jobs:
        assert len(job["outputs"]) == 2, job
        publication = job["publications"][0]
        server.wait_until_succeeds(f"sqlite3 /var/lib/castd/server.db \"SELECT last_error FROM publish_queue WHERE id='{publication['id']}'\" | grep 'command 1'", timeout=15)
        context = server.succeed("cat /var/lib/castd/context-" + publication["id"]).splitlines()
        assert context[1] == parent["commit"], context
        assert json.loads(context[2])["out"] == context[0], context
        server.succeed("test $(cat " + shlex.quote(context[0]) + ") = primary")
    server.succeed("find /var/lib/castd/gcroots /nix/var/nix/gcroots/per-user/cast/runs /nix/var/nix/gcroots/per-user/cast/latest -type l -delete")
    server.succeed("nix-store --gc")
    for job in jobs:
        for output in job["outputs"]:
            server.succeed("nix path-info " + shlex.quote(output))
    server.succeed("test $(find /nix/var/nix/gcroots/per-user/cast/publish -type l | wc -l) = 4")
    server.succeed("systemctl kill --kill-whom=all --signal=KILL castd.service")
    server.wait_until_succeeds("systemctl is-active castd.service", timeout=30)
    server.wait_until_succeeds("curl -fsS http://127.0.0.1:8090/health", timeout=15)
    recovered = api("GET", f"runs/{parent['id']}/jobs")
    assert [(j["id"], j["log_id"], j["attempts"], j["status"]) for j in recovered] == [(j["id"], j["log_id"], j["attempts"], j["status"]) for j in jobs], recovered
    server.succeed("touch /var/lib/castd/allow")
    server.wait_until_succeeds(f"curl -fsS http://127.0.0.1:8090/api/v1/runs/{parent['id']} | jq -e '.status == \"succeeded\"'", timeout=45)
    final = api("GET", f"runs/{parent['id']}/jobs")
    assert all(j["publications"][0]["status"] == "succeeded" for j in final), final
    server.succeed("test $(wc -l < /var/lib/castd/recorded) = 2; test $(wc -l < /var/lib/castd/completed) = 2")
    server.wait_until_succeeds("test -z \"$(find /nix/var/nix/gcroots/per-user/cast/publish -type l)\"")
    api("DELETE", "repos/test/project")
    server.succeed("rm /var/lib/castd/allow")
    api("POST", "repos", {"owner":"test", "name":"project", "url":"git://builder/project", "poll_interval":1})
    server.wait_until_succeeds("test $(wc -l < /var/lib/castd/recorded) = 4", timeout=60)
    parent = api("GET", "runs")[0]
    pending = api("GET", f"runs/{parent['id']}/jobs")
    assert len(pending) == 2 and all(j["status"] == "building" for j in pending), pending
    for job in pending:
        publication = job["publications"][0]
        server.wait_until_succeeds(f"sqlite3 /var/lib/castd/server.db \"SELECT last_error FROM publish_queue WHERE id='{publication['id']}'\" | grep 'command 1'", timeout=15)
    api("DELETE", "repos/test/project")
    server.succeed("test -z \"$(find /nix/var/nix/gcroots/per-user/cast/latest -type l)\"")
    server.succeed("test $(find /nix/var/nix/gcroots/per-user/cast/publish -type l | wc -l) = 4")
    server.succeed("systemctl kill --kill-whom=all --signal=KILL castd.service")
    server.wait_until_succeeds("systemctl is-active castd.service", timeout=30)
    server.wait_until_succeeds("curl -fsS http://127.0.0.1:8090/health", timeout=15)
    assert api("GET", "repos") == []
    server.succeed("test -z \"$(find /var/lib/castd/gcroots /nix/var/nix/gcroots/per-user/cast/latest /nix/var/nix/gcroots/per-user/cast/runs -type l)\"")
    server.succeed("nix-store --gc")
    for job in pending:
        for output in job["outputs"]:
            server.succeed("nix path-info " + shlex.quote(output))
    server.succeed("touch /var/lib/castd/allow")
    server.wait_until_succeeds("test $(wc -l < /var/lib/castd/completed) = 4", timeout=45)
    server.succeed("test $(wc -l < /var/lib/castd/recorded) = 4")
    for job in pending:
        publication = job["publications"][0]
        server.wait_until_succeeds(f"sqlite3 /var/lib/castd/server.db \"SELECT status FROM publish_queue WHERE id='{publication['id']}'\" | grep '^succeeded$'", timeout=15)
    server.wait_until_succeeds("test -z \"$(find /nix/var/nix/gcroots/per-user/cast/publish -type l)\"")
    server.succeed("nix-store --gc")
    for job in pending:
        for output in job["outputs"]:
            server.fail("nix path-info " + shlex.quote(output))
    print("CAST_PUBLISH_QUEUE_OK")
  '';
}
