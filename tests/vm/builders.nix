{ pkgs, package, module }:
let
  keys = import (pkgs.path + "/nixos/tests/ssh-keys.nix") pkgs;
in pkgs.testers.runNixOSTest {
  name = "muros-builders";
  nodes = {
    builder = { ... }: {
      imports = [ (import ./worker-node.nix { inherit keys; cores = 3; }) ];
      nix.settings = { experimental-features = [ "nix-command" ]; substituters = pkgs.lib.mkForce [ ]; cores = 3; };
      environment.systemPackages = [ pkgs.bash ];
      services.openssh.hostKeys = [ { type = "ed25519"; path = "/etc/ssh/test_host_key"; } ];
      systemd.tmpfiles.rules = [ "C /etc/ssh/test_host_key 0600 root root - ${keys.snakeOilEd25519PrivateKey}" ];
      virtualisation.memorySize = 1024;
    };
    server = { ... }: {
      imports = [ module ];
      services.murosd = {
        enable = true;
        inherit package;
        credentials = { token-secret = "/var/lib/muros-token"; builder-key = "/var/lib/muros-ssh"; };
        settings = {
          listen = "127.0.0.1:8090";
          build.ssh-key-file = "/run/credentials/murosd.service/builder-key";
          token.hs256-secret-file = "/run/credentials/murosd.service/token-secret";
        };
      };
      systemd.tmpfiles.rules = [
        "f /var/lib/muros-token 0600 murosd murosd - 01234567890123456789012345678901"
        "C /var/lib/muros-ssh 0600 murosd murosd - ${keys.snakeOilPrivateKey}"
      ];
      nix.settings.substituters = pkgs.lib.mkForce [ ];
      environment.systemPackages = [ package pkgs.jq ];
      virtualisation.memorySize = 1024;
    };
  };
  testScript = ''
    import json
    import shlex
    start_all()
    builder.wait_for_unit("sshd.service")
    server.wait_for_unit("murosd.service")
    server.succeed("install -o murosd -g murosd -m 600 /var/lib/muros-token /var/lib/murosd/test-key")
    server.succeed("""printf '[token]\\nhs256-secret-file = "/var/lib/murosd/test-key"\\n' > /var/lib/murosd/adm.toml""")
    token = server.succeed("muros admin -f /var/lib/murosd/adm.toml make-token --sub test --admin '*/*'").strip()
    cli_prefix = "MUROS_CONFIG=/tmp/muros-cli.toml muros"
    server.succeed(cli_prefix + " login fixture http://127.0.0.1:8090 " + shlex.quote(token))

    def cli(*args):
        result = server.succeed(cli_prefix + " " + " ".join(shlex.quote(arg) for arg in args))
        return json.loads(result) if result.strip() else None

    def api(method, path, body=None):
        server.succeed("printf %s " + shlex.quote(json.dumps(body)) + " > /tmp/request.json")
        result = server.succeed(f"curl -fsS -X {method} -H 'Authorization: Bearer {token}' -H 'Content-Type: application/json' --data-binary @/tmp/request.json http://127.0.0.1:8090/api/v1/{path}")
        return json.loads(result) if result.strip() else None

    machine = {"name": "remote", "address": "builder", "systems": ["${pkgs.stdenv.hostPlatform.system}"], "jobs": 1, "enabled": False}
    cli("builder", "add", "remote", "--address", "builder", "--jobs", "1", "--systems", "${pkgs.stdenv.hostPlatform.system}")
    candidate = cli("builder", "hostkey", "remote")
    assert candidate["saved"] is False
    assert candidate["candidate"] == "${builtins.concatStringsSep " " (pkgs.lib.take 2 (pkgs.lib.splitString " " keys.snakeOilEd25519PublicKey))}"
    assert api("GET", "builders")[0]["host_key"] == ""
    machine["host_key"] = candidate["candidate"]
    machine["enabled"] = True
    cli("builder", "add", "remote", "--address", "builder", "--jobs", "1", "--systems", "${pkgs.stdenv.hostPlatform.system}", "--host-key", candidate["candidate"], "--enabled")
    result = cli("builder", "check", "remote")
    assert result["reachable"], result
    server.succeed("test ! -s /var/lib/murosd/machines")
    assert cli("builder", "capabilities", "remote") == []
    inspection = cli("builder", "inspect", "remote")
    assert inspection["inspection_status"] == "available" and inspection["reported_system"] == "${pkgs.stdenv.hostPlatform.system}", inspection
    assert inspection["profile"]["cores"] == 3, inspection
    assert inspection["inventory"]["memory_total_bytes"] > 0 and inspection["inventory"]["store_available_bytes"] > 0, inspection
    assert "not a build allocation" in inspection["resource_scope"], inspection
    assert cli("builder", "capabilities", "remote") == []
    server.succeed("test ! -s /var/lib/murosd/machines")
    proof = cli("builder", "probe", "remote", "--system", "${pkgs.stdenv.hostPlatform.system}")
    assert proof["ready"] and proof["status"] == "verified", proof
    assert proof["proof"]["report"]["nonce"] == proof["generation"], proof
    assert proof["proof"]["report"]["build_cores"] == 1, proof
    assert proof["native_system_source"] == "operator", proof
    builder.succeed("nix path-info " + shlex.quote(proof["proof"]["output"]))
    again = cli("builder", "probe", "remote", "--system", "${pkgs.stdenv.hostPlatform.system}")
    assert again["ready"] and again["generation"] != proof["generation"], again
    assert again["proof"]["derivation"] != proof["proof"]["derivation"], again

    builder.succeed("cp /etc/nix/nix.conf /tmp/original-nix.conf; rm /etc/nix/nix.conf; cp /tmp/original-nix.conf /etc/nix/nix.conf")
    builder.succeed("printf '\\nsystem = unavailable-probe-platform\\nextra-platforms =\\nbuilders = ssh-ng://nix-ssh@127.0.0.1:2222 ${pkgs.stdenv.hostPlatform.system} - 1 1 - -\\n' >> /etc/nix/nix.conf")
    builder.succeed("systemctl restart nix-daemon.service")
    builder.succeed("iptables -I OUTPUT -d 127.0.0.1 -p tcp --dport 2222 -j REJECT")
    server.succeed("status=0; " + cli_prefix + " builder probe remote --system ${pkgs.stdenv.hostPlatform.system} > /tmp/offload-proof.json || status=$?; test $status = 1", timeout=330)
    offload = json.loads(server.succeed("cat /tmp/offload-proof.json"))
    assert offload["status"] == "failed" and not offload["ready"], offload
    assert "required" in offload["error"] or "cannot build" in offload["error"], offload
    builder.succeed("iptables -nvx -L OUTPUT | grep REJECT | awk '{if ($1 != 0) exit 1; found=1} END {if (!found) exit 1}'")
    builder.succeed("cp /tmp/original-nix.conf /etc/nix/nix.conf; iptables -D OUTPUT -d 127.0.0.1 -p tcp --dport 2222 -j REJECT")
    builder.succeed("systemctl restart nix-daemon.service")
    assert cli("builder", "probe", "remote", "--system", "${pkgs.stdenv.hostPlatform.system}")["ready"]
    builder.succeed("printf '\\ntrusted-users = root\\n' >> /etc/nix/nix.conf; systemctl restart nix-daemon.service")
    server.succeed("status=0; " + cli_prefix + " builder probe remote --system ${pkgs.stdenv.hostPlatform.system} > /tmp/untrusted-proof.json || status=$?; test $status = 1", timeout=330)
    untrusted = json.loads(server.succeed("cat /tmp/untrusted-proof.json"))
    assert not untrusted["ready"] and "explicitly trusted" in untrusted["error"], untrusted
    builder.succeed("cp /tmp/original-nix.conf /etc/nix/nix.conf; systemctl restart nix-daemon.service")
    assert cli("builder", "probe", "remote", "--system", "${pkgs.stdenv.hostPlatform.system}")["ready"]
    print("MUROS_EXECUTION_PROBE_OK nonce remote-store nested-offload-disabled")
    cli("system", "set", "${pkgs.stdenv.hostPlatform.system}", "remote")
    assert cli("system", "list")[0]["builder_name"] == "remote"
    before = server.succeed("stat -c '%U:%G:%a' /var/lib/murosd/machines /run/murosd/builder-key; sha256sum /var/lib/murosd/machines /run/murosd/builder-key")
    server.succeed("cp /var/lib/murosd/adm.toml /tmp/check.toml; printf '\\n[build]\\nssh-key-file = \"/var/lib/muros-ssh\"\\n' >> /tmp/check.toml")
    checked = json.loads(server.succeed("muros admin -f /tmp/check.toml check-builders"))
    assert len(checked) == 1 and checked[0]["reachable"], checked
    assert server.succeed("stat -c '%U:%G:%a' /var/lib/murosd/machines /run/murosd/builder-key; sha256sum /var/lib/murosd/machines /run/murosd/builder-key") == before
    builder.succeed("iptables -I INPUT -p tcp --dport 22 -j DROP; ip6tables -I INPUT -p tcp --dport 22 -j DROP")
    pending = cli("builder", "probe", "remote", "--system", "${pkgs.stdenv.hostPlatform.system}", "--no-wait")
    assert pending["status"] == "queued", pending
    cli("builder", "cancel-probe", "remote", "--system", "${pkgs.stdenv.hostPlatform.system}")
    cancelled = cli("builder", "capabilities", "remote")[0]
    assert cancelled["status"] == "cancelled" and not cancelled["ready"], cancelled
    server.succeed("status=0; " + cli_prefix + " builder check remote > /tmp/cli-timeout.json || status=$?; test $status = 1", timeout=50)
    timeout_result = json.loads(server.succeed("cat /tmp/cli-timeout.json"))
    assert timeout_result["reachable"] is False and "timed out" in timeout_result["error"], timeout_result
    server.succeed("mkdir -m 700 /tmp/adm-private; (status=0; TMPDIR=/tmp/adm-private muros admin -f /tmp/check.toml check-builders > /tmp/adm-interrupt.json 2>&1 & pid=$!; echo $pid > /tmp/adm-pid; wait $pid || status=$?; echo $status > /tmp/adm-status) > /tmp/adm-wrapper 2>&1 &")
    server.wait_until_succeeds("find /tmp/adm-private -name builder-key | grep .; kill -0 $(cat /tmp/adm-pid)")
    server.wait_until_succeeds("pgrep -P $(cat /tmp/adm-pid) -f nix; sleep 0.2; kill -0 $(cat /tmp/adm-pid)")
    server.succeed("kill -INT $(cat /tmp/adm-pid)")
    try:
        server.wait_until_succeeds("test $(cat /tmp/adm-status) = 130; test -z \"$(find /tmp/adm-private -mindepth 1 -print)\"", timeout=10)
    finally:
        print(server.succeed("cat /tmp/adm-status /tmp/adm-interrupt.json /tmp/adm-wrapper; find /tmp/adm-private -mindepth 1 -print"))
    builder.succeed("iptables -D INPUT -p tcp --dport 22 -j DROP; ip6tables -D INPUT -p tcp --dport 22 -j DROP")
    assert cli("builder", "probe", "remote", "--system", "${pkgs.stdenv.hostPlatform.system}")["ready"]
    server.succeed("grep 'ssh-ng://nix-ssh@builder?remote-program=muros-worker-v2-build-.* ${pkgs.stdenv.hostPlatform.system}' /var/lib/murosd/machines")
    server.succeed("grep 'max-jobs = 0' /etc/nix/nix.conf")
    server.succeed("test $(stat -c %a /run/murosd/builder-key) = 600; test $(stat -c %a /run/murosd) = 700")
    expr = 'derivation { name = "muros-remote-proof"; system = "${pkgs.stdenv.hostPlatform.system}"; builder = "/bin/sh"; args = [ "-c" "echo remote-only > $out" ]; }'
    server.succeed("printf %s " + shlex.quote(expr) + " > /var/lib/murosd/proof.nix; chmod 644 /var/lib/murosd/proof.nix")
    controller_flags = "--max-jobs 0 --option system muros-controller --option extra-platforms " + shlex.quote("")
    output = server.succeed("runuser -u murosd -- nix build --no-link --print-out-paths " + controller_flags + " --file /var/lib/murosd/proof.nix 2>/tmp/build.log || { cat /tmp/build.log >&2; exit 1; }").strip()
    server.succeed("grep 'remote-only' " + shlex.quote(output))
    server.succeed("grep 'ssh-ng://nix-ssh@builder' /tmp/build.log")
    builder.succeed("nix path-info " + shlex.quote(output))
    preferred = expr.replace("muros-remote-proof", "muros-remote-preferred").replace('builder =', 'preferLocalBuild = true; builder =')
    server.succeed("printf %s " + shlex.quote(preferred) + " > /var/lib/murosd/preferred.nix; chmod 644 /var/lib/murosd/preferred.nix")
    preferred_output = server.succeed("runuser -u murosd -- nix build --no-link --print-out-paths " + controller_flags + " --file /var/lib/murosd/preferred.nix 2>/tmp/preferred.log || { cat /tmp/preferred.log >&2; exit 1; }").strip()
    builder.succeed("nix path-info " + shlex.quote(preferred_output))
    server.succeed("grep 'ssh-ng://nix-ssh@builder' /tmp/preferred.log")
    server.succeed("printf stale > /var/lib/murosd/machines; systemctl restart murosd")
    server.wait_for_unit("murosd.service")
    server.succeed("grep 'ssh-ng://nix-ssh@builder' /var/lib/murosd/machines")
    machine["host_key"] = "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA"
    api("POST", "builders", machine)
    assert not cli("builder", "capabilities", "remote")[0]["current"]
    server.succeed("status=0; " + cli_prefix + " builder probe remote --system ${pkgs.stdenv.hostPlatform.system} > /tmp/unpinned-proof.json || status=$?; test $status = 1", timeout=330)
    unpinned = json.loads(server.succeed("cat /tmp/unpinned-proof.json"))
    assert unpinned["status"] == "failed" and not unpinned["ready"], unpinned
    rejected = api("POST", "builders/remote/check")
    assert rejected["reachable"] is False, rejected
    assert "Host key verification failed" in rejected["error"] or "HOST IDENTIFICATION HAS CHANGED" in rejected["error"], rejected
    server.succeed("status=0; " + cli_prefix + " builder check remote > /tmp/cli-rejected.json || status=$?; test $status = 1")
    assert json.loads(server.succeed("cat /tmp/cli-rejected.json"))["reachable"] is False
    server.succeed("status=0; " + cli_prefix + " builder inspect remote > /tmp/inspection-rejected.json || status=$?; test $status = 1")
    rejected_inventory = json.loads(server.succeed("cat /tmp/inspection-rejected.json"))
    assert rejected_inventory["inspection_status"] == "unavailable", rejected_inventory
    assert "Host key verification failed" in rejected_inventory["error"] or "HOST IDENTIFICATION HAS CHANGED" in rejected_inventory["error"], rejected_inventory
    server.succeed("status=0; muros admin -f /tmp/check.toml check-builders > /tmp/adm-rejected.json || status=$?; test $status = 1")
    assert json.loads(server.succeed("cat /tmp/adm-rejected.json"))[0]["reachable"] is False
    machine["host_key"] = candidate["candidate"]
    machine["enabled"] = False
    api("POST", "builders", machine)
    server.succeed("test ! -s /var/lib/murosd/machines")
    server.succeed("sed -i s/remote-proof/no-local-fallback/ /var/lib/murosd/proof.nix")
    server.fail("timeout 15 runuser -u murosd -- nix build --no-link " + controller_flags + " --file /var/lib/murosd/proof.nix > /tmp/no-builder.log 2>&1")
    print(server.succeed("cat /tmp/no-builder.log"))
    server.succeed("grep -Ei 'no available machine|no available builder|unable to start any build|cannot build' /tmp/no-builder.log")
    cli("builder", "remove", "remote")
    assert cli("builder", "list") == []
    assert cli("system", "list") == []
    print("MUROS_CLI_BUILDERS_OK")
  '';
}
