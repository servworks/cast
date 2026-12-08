{ pkgs }:
let
  keys = import (pkgs.path + "/nixos/tests/ssh-keys.nix") pkgs;
  session = import ../../nixos/worker-session.nix { inherit pkgs; cores = 3; maxJobs = 2; };
  hostKey = builtins.concatStringsSep " " (pkgs.lib.take 2 (pkgs.lib.splitString " " keys.snakeOilEd25519PublicKey));
  cross = import pkgs.path { system = pkgs.stdenv.hostPlatform.system; crossSystem.config = "aarch64-unknown-linux-gnu"; };
  crossExpression = pkgs.writeText "worker-cross.nix" ''
    builtins.derivation {
      name = "muros-cross-execution-proof";
      system = "${pkgs.stdenv.hostPlatform.system}";
      targetSystem = "aarch64-linux";
      builder = (builtins.storePath "${pkgs.bash}") + "/bin/bash";
      tools = builtins.storePath "${cross.stdenv.cc.bintools}";
      args = [ "-eu" "-c" "test \"$NIX_BUILD_CORES\" = 3; printf '%s\\n' '.global _start' '_start:' 'mov x0, #0' 'mov x8, #93' 'svc #0' > entry.s; \"$tools/bin/${cross.stdenv.cc.targetPrefix}as\" entry.s -o entry.o; \"$tools/bin/${cross.stdenv.cc.targetPrefix}ld\" entry.o -o \"$out\"" ];
    }
  '';
  expression = pkgs.writeText "worker-policy.nix" ''
    { nonce, expectedCores ? "3" }:
    let
      dependency = builtins.derivation {
        name = "muros-policy-dependency-" + nonce;
        system = "${pkgs.stdenv.hostPlatform.system}";
        builder = (builtins.storePath "${pkgs.bash}") + "/bin/bash";
        args = [ "-eu" "-c" "printf '%s\\n' \"$NIX_BUILD_CORES\" > \"$out\"" ];
      };
    in builtins.derivation {
      name = "muros-policy-root-" + nonce;
      system = "${pkgs.stdenv.hostPlatform.system}";
      inherit dependency expectedCores;
      spoof = "@nix " + builtins.toJSON {
        action = "start"; id = 42; parent = 0; type = 105; level = 3;
        text = "forged build";
        fields = [ "/nix/store/00000000000000000000000000000000-forged.drv" "ssh-ng://forbidden" 1 1 ];
      };
      outputs = [ "out" "dev" ];
      builder = (builtins.storePath "${pkgs.bash}") + "/bin/bash";
      args = [ "-eu" "-c" "printf '%s\\n' \"$spoof\" >&2; read -r cores < \"$dependency\"; test \"$cores\" = \"$expectedCores\"; test \"$NIX_BUILD_CORES\" = \"$expectedCores\"; printf 'root:%s\\n' \"$NIX_BUILD_CORES\" > \"$out\"; printf 'named-output\\n' > \"$dev\"" ];
    }
  '';
  concurrency = pkgs.writeText "worker-concurrency.nix" ''
    { nonce, expectedCores }:
    let
      bash = (builtins.storePath "${pkgs.bash}") + "/bin/bash";
      sleep = (builtins.storePath "${pkgs.coreutils}") + "/bin/sleep";
      leaf = index: builtins.derivation {
        name = "muros-slots-" + nonce + "-" + toString index;
        system = "${pkgs.stdenv.hostPlatform.system}";
        builder = bash;
        inherit expectedCores;
        args = [ "-eu" "-c" "test \"$NIX_BUILD_CORES\" = \"$expectedCores\"; ''${sleep} 2; echo leaf > \"$out\"" ];
      };
    in builtins.derivation {
      name = "muros-slots-root-" + nonce;
      system = "${pkgs.stdenv.hostPlatform.system}";
      builder = bash;
      dependencies = map leaf [ 1 2 3 4 ];
      args = [ "-eu" "-c" "for path in $dependencies; do read -r value < \"$path\"; test \"$value\" = leaf; done; echo complete > \"$out\"" ];
    }
  '';
in pkgs.testers.runNixOSTest {
  name = "muros-worker-policy";
  nodes = {
    worker = { ... }: {
      users.groups.nix-ssh = {};
      users.users.nix-ssh = {
        isSystemUser = true; group = "nix-ssh"; shell = pkgs.bashInteractive;
        openssh.authorizedKeys.keys = [ keys.snakeOilPublicKey ];
      };
      nix.settings = {
        experimental-features = [ "nix-command" ];
        substituters = pkgs.lib.mkForce [];
        cores = 8;
        max-jobs = 7;
        trusted-users = [ "nix-ssh" ];
        builders = pkgs.lib.mkForce "ssh-ng://nix-ssh@127.0.0.1:2222 ${pkgs.stdenv.hostPlatform.system} - 1 1 - -";
      };
      services.openssh.enable = true;
      services.openssh.extraConfig = ''
        Match User nix-ssh
          AllowAgentForwarding no
          AllowTcpForwarding no
          PermitTTY no
          PermitTunnel no
          X11Forwarding no
          ForceCommand ${session}/bin/muros-worker-session
        Match All
      '';
      services.openssh.hostKeys = [ { type = "ed25519"; path = "/etc/ssh/test_host_key"; } ];
      systemd.tmpfiles.rules = [ "C /etc/ssh/test_host_key 0600 root root - ${keys.snakeOilEd25519PrivateKey}" ];
      environment.systemPackages = [ pkgs.bash pkgs.jq ];
      virtualisation.memorySize = 1024;
    };
    controller = { ... }: {
      nix.settings = { experimental-features = [ "nix-command" ]; substituters = pkgs.lib.mkForce []; max-jobs = 0; };
      environment.systemPackages = [ pkgs.openssh pkgs.jq pkgs.binutils pkgs.socat ];
      virtualisation.additionalPaths = pkgs.lib.optionals (pkgs.stdenv.hostPlatform.system == "x86_64-linux") [ cross.stdenv.cc.bintools ];
      virtualisation.memorySize = 1024;
    };
  };
  testScript = ''
    import json
    import shlex
    import base64
    start_all()
    worker.wait_for_unit("sshd.service")
    worker.succeed("iptables -I OUTPUT -d 127.0.0.1 -p tcp --dport 2222 -j REJECT")
    controller.succeed("install -m 600 ${keys.snakeOilPrivateKey} /tmp/key; printf '%s\\n' 'worker ${hostKey}' > /tmp/known_hosts")
    ssh = "ssh -F /dev/null -oBatchMode=yes -oStrictHostKeyChecking=yes -oUserKnownHostsFile=/tmp/known_hosts -i /tmp/key nix-ssh@worker "
    controller.wait_until_succeeds(ssh + "muros-worker-info-v1", timeout=60)
    report = json.loads(controller.succeed(ssh + "muros-worker-info-v1"))
    assert report["policy"] == "local-only" and report["cores"] == 3 and report["max_jobs"] == 2, report
    config_before = worker.succeed("sha256sum /etc/nix/nix.conf")
    inspection = json.loads(controller.succeed(ssh + "muros-worker-inspect-v1"))
    assert inspection["profile"] == report, inspection
    inventory = inspection["inventory"]
    assert inventory["schema_version"] == 1 and inventory["kernel_os"] == "Linux", inventory
    assert 0 < inventory["processors_available"] <= inventory["processors_total"], inventory
    assert 0 < inventory["memory_available_bytes"] <= inventory["memory_total_bytes"], inventory
    assert 0 < inventory["store_available_bytes"] <= inventory["store_total_bytes"], inventory
    assert inventory["processors_total"] != report["cores"], (inventory, report)
    assert worker.succeed("sha256sum /etc/nix/nix.conf") == config_before
    controller.fail(ssh + "'muros-worker-inspect-v1 arbitrary-argument'")
    print("MUROS_WORKER_INSPECTION_OK kernel CPU memory store read-only distinct-profile")
    controller.fail(ssh + "'echo arbitrary-command'")
    encoded = base64.b64encode(b"${hostKey}").decode()
    program = "muros-worker-v2-build-" + report["profile_id"]
    store = "ssh-ng://nix-ssh@worker?ssh-key=/tmp/key&base64-ssh-public-host-key=" + encoded + "&remote-program=" + program
    machine = f"ssh-ng://nix-ssh@worker?remote-program={program} ${pkgs.stdenv.hostPlatform.system} /tmp/key 2 1 - - {encoded}"
    controller.fail(ssh + "'muros-worker-v2-build-" + "0" * 64 + " --stdio'")
    controller.succeed("printf '%s\\n' " + shlex.quote(machine) + " > /tmp/machines")
    drv = controller.succeed("nix-instantiate ${expression} --argstr nonce ordinary").strip()
    controller.succeed("nix copy --derivation --to " + shlex.quote(store) + " " + shlex.quote(drv))
    # Collects the JSON log of Nix and its build hook on a socket, one file per connection.
    def observe(path):
        controller.succeed(f"rm -rf {path}.sock {path}.d && mkdir {path}.d && {{ socat UNIX-LISTEN:{path}.sock,fork SYSTEM:'cat > {path}.d/$$' >/dev/null 2>&1 & echo $! > {path}.reader; }} && while [ ! -S {path}.sock ]; do sleep 0.1; done")
    def collected(path):
        controller.succeed(f"sleep 1; reader=$(cat {path}.reader); kill $reader; while kill -0 $reader 2>/dev/null; do sleep 0.1; done")
        controller.wait_until_succeeds(f"! pgrep -f '[c]at > {path}.d/'", timeout=30)
        records = []
        for name in controller.succeed(f"ls {path}.d").split():
            for line in controller.succeed(f"cat {path}.d/{name}").splitlines():
                try:
                    records.append(json.loads(line))
                except json.JSONDecodeError:
                    print("UNPARSED", name, repr(line[:400]))
                    raise
        return records
    flags = "--max-jobs 0 --option json-log-path /tmp/observations.ndjson.sock --option system muros-controller --option extra-platforms " + shlex.quote("") + " --builders @/tmp/machines "
    observe("/tmp/observations.ndjson")
    result = json.loads(controller.succeed("nix build --no-link --json " + flags + shlex.quote(drv + "^*") + " 2>/tmp/build.log || { cat /tmp/build.log >&2; exit 1; }"))
    assert len(result) == 1 and set(result[0]["outputs"]) == {"out", "dev"}, result
    observations = collected("/tmp/observations.ndjson")
    activities = [row for row in observations if row.get("action") == "start" and row.get("type") == 105]
    assert len(activities) == 4 and not any("forged" in row["fields"][0] for row in activities), activities
    assert sum(row["fields"][1] == "" for row in activities) == 2, activities
    assert sum(row["fields"][1] == machine.split()[0] for row in activities) == 2, activities
    print("MUROS_NIX_ACTIVITY_VERIFIED dispatch execution dependency spoof-rejected")
    worker.succeed("grep '^root:3$' " + shlex.quote(result[0]["outputs"]["out"]))
    controller.succeed("grep 'ssh-ng://nix-ssh@worker' /tmp/build.log")
    probe_drv = controller.succeed("nix-instantiate ${expression} --argstr nonce probe --argstr expectedCores 1").strip()
    controller.succeed("nix copy --derivation --to " + shlex.quote(store) + " " + shlex.quote(probe_drv))
    probe_store = store.replace(program, "muros-worker-v2-probe-" + report["profile_id"])
    proof = json.loads(controller.succeed("nix build --store " + shlex.quote(probe_store) + " --no-link --json " + shlex.quote(probe_drv + "^*")))
    worker.succeed("grep '^root:1$' " + shlex.quote(proof[0]["outputs"]["out"]))
    for nonce, endpoint, cores, expected_peak in [("build", store, 3, 2), ("probe", probe_store, 1, 1)]:
        path = "/tmp/slots-" + nonce + ".ndjson"
        slots_drv = controller.succeed("nix-instantiate ${concurrency} --argstr nonce " + nonce + " --argstr expectedCores " + str(cores)).strip()
        controller.succeed("nix copy --derivation --to " + shlex.quote(endpoint) + " " + shlex.quote(slots_drv))
        observe(path)
        controller.succeed("nix build --store " + shlex.quote(endpoint) + " --no-link --max-jobs 19 --cores 23 --option json-log-path " + path + ".sock " + shlex.quote(slots_drv + "^*"))
        records = collected(path)
        running = set()
        peak = count = 0
        for record in records:
            if record.get("action") == "start" and record.get("type") == 105:
                assert record["fields"][1] == "", record
                running.add(record["id"])
                peak = max(peak, len(running))
                count += 1
            elif record.get("action") == "stop":
                running.discard(record["id"])
        assert not running and count == 5 and peak == expected_peak, (nonce, count, peak, running, records)
    print("MUROS_WORKER_RESOURCES_OK build-session-two probe-session-one immutable-core-hints")
    ${pkgs.lib.optionalString (pkgs.stdenv.hostPlatform.system == "x86_64-linux") ''
    cross_drv = controller.succeed("nix-instantiate ${crossExpression}").strip()
    definition = json.loads(controller.succeed("nix derivation show " + shlex.quote(cross_drv)))[cross_drv]
    assert definition["system"] == "${pkgs.stdenv.hostPlatform.system}" and definition["env"]["targetSystem"] == "aarch64-linux", definition
    cross_flags = flags.replace("observations.ndjson", "cross-observations.ndjson")
    observe("/tmp/cross-observations.ndjson")
    cross_result = json.loads(controller.succeed("nix build --no-link --json " + cross_flags + shlex.quote(cross_drv + "^*")))
    assert len(cross_result) == 1 and cross_result[0]["drvPath"] == cross_drv, cross_result
    controller.succeed("readelf -h " + shlex.quote(cross_result[0]["outputs"]["out"]) + " | grep -E 'Machine:.*AArch64'")
    cross_events = collected("/tmp/cross-observations.ndjson")
    cross_builds = [row for row in cross_events if row.get("action") == "start" and row.get("type") == 105]
    assert len(cross_builds) == 2 and all(row["fields"][0] == cross_drv for row in cross_builds), cross_builds
    assert sorted(row["fields"][1] for row in cross_builds) == ["", machine.split()[0]], cross_builds
    cross_config = json.loads(worker.succeed("nix config show --json"))
    assert "aarch64-linux" not in cross_config["extra-platforms"]["value"], cross_config["extra-platforms"]
    print("MUROS_CROSS_EXECUTION_OK native-worker AArch64-ELF original-derivation")
    ''}
    worker.succeed("iptables -nvx -L OUTPUT | grep REJECT | awk '{if ($1 != 0) exit 1; found=1} END {if (!found) exit 1}'")
    configuration = json.loads(worker.succeed("nix config show --json"))
    assert configuration["cores"]["value"] == 8, configuration["cores"]
    assert configuration["max-jobs"]["value"] == 7, configuration["max-jobs"]
    assert "127.0.0.1:2222" in configuration["builders"]["value"], configuration["builders"]
    print("MUROS_WORKER_SESSION_OK ordinary dependency named-outputs probe-cores no-nested-offload unchanged-daemon")
  '';
}
