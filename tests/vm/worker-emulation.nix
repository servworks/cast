{ pkgs, package, module }:
let
  keys = import (pkgs.path + "/nixos/tests/ssh-keys.nix") pkgs;
  arm = import pkgs.path { system = "aarch64-linux"; };
  cross = import pkgs.path { localSystem = "x86_64-linux"; crossSystem = "aarch64-linux"; };
  hostKey = builtins.concatStringsSep " " (pkgs.lib.take 2 (pkgs.lib.splitString " " keys.snakeOilEd25519PublicKey));
in pkgs.testers.runNixOSTest {
  name = "cast-worker-emulation";
  nodes = {
    worker = { lib, ... }: {
      imports = [ (import ./worker-node.nix { inherit keys; }) ];
      services.cast-worker.emulatedSystems = [ "aarch64-linux" ];
      specialisation.without-emulation.configuration.services.cast-worker.emulatedSystems = lib.mkForce [];
      services.openssh.hostKeys = [ { type = "ed25519"; path = "/etc/ssh/test_host_key"; } ];
      systemd.tmpfiles.rules = [ "C /etc/ssh/test_host_key 0600 root root - ${keys.snakeOilEd25519PrivateKey}" ];
      nix.settings = { experimental-features = [ "nix-command" ]; substituters = lib.mkForce []; };
      system.extraDependencies = [ arm.bash cross.pkgsStatic.bash ];
      environment.systemPackages = [ pkgs.bash ];
      virtualisation.memorySize = 1536;
      virtualisation.writableStoreUseTmpfs = false;
    };
    controller = { lib, ... }: {
      imports = [ module ];
      services.castd = {
        enable = true; inherit package;
        credentials = { token-secret = "/var/lib/cast-token"; builder-key = "/var/lib/cast-ssh"; };
        settings = {
          listen = "127.0.0.1:8090";
          token.hs256-secret-file = "/run/credentials/castd.service/token-secret";
          build.ssh-key-file = "/run/credentials/castd.service/builder-key";
        };
      };
      systemd.tmpfiles.rules = [
        "f /var/lib/cast-token 0600 castd castd - 01234567890123456789012345678901"
        "C /var/lib/cast-ssh 0600 castd castd - ${keys.snakeOilPrivateKey}"
      ];
      nix.settings.substituters = lib.mkForce [];
      environment.systemPackages = [ package pkgs.jq ];
      virtualisation.memorySize = 1536;
    };
  };
  testScript = ''
    import json
    worker.start(allow_reboot=True)
    controller.start()
    worker.wait_for_unit("sshd.service")
    worker.wait_for_unit("systemd-binfmt.service")
    controller.wait_for_unit("castd.service")
    controller.succeed("""printf '[token]\\nhs256-secret-file = "/var/lib/cast-token"\\n' > /tmp/adm.toml""")
    token = controller.succeed("cast admin -f /tmp/adm.toml make-token --sub fixture --admin '*/*' --validity 1h").strip()
    controller.succeed("cast login fixture http://127.0.0.1:8090 " + token)
    controller.succeed("cast builder add emulated --address worker --user nix-ssh --systems x86_64-linux,aarch64-linux --host-key '${hostKey}'")
    controller.succeed("cast builder probe emulated --system x86_64-linux", timeout=330)
    controller.succeed("cast builder probe emulated --system aarch64-linux --emulated-on x86_64-linux", timeout=330)
    evidence = json.loads(controller.succeed("cast builder capabilities emulated"))
    assert len(evidence) == 2 and all(row["ready"] for row in evidence), evidence
    arm_proof = next(row for row in evidence if row["system"] == "aarch64-linux")
    assert arm_proof["request"]["mode"] == "emulated", arm_proof
    assert arm_proof["proof"]["report"]["bash_hosttype"] == "aarch64", arm_proof
    worker.succeed("grep '^enabled$' /proc/sys/fs/binfmt_misc/aarch64-linux")
    original_boot = worker.succeed("cat /proc/sys/kernel/random/boot_id").strip()
    worker.reboot()
    worker.wait_for_unit("sshd.service")
    worker.wait_for_unit("systemd-binfmt.service")
    assert worker.succeed("cat /proc/sys/kernel/random/boot_id").strip() != original_boot
    controller.succeed("cast builder probe emulated --system aarch64-linux --emulated-on x86_64-linux", timeout=330)
    after = json.loads(controller.succeed("cast builder capabilities emulated"))
    arm_after = next(row for row in after if row["system"] == "aarch64-linux")
    assert arm_after["ready"] and arm_after["generation"] != arm_proof["generation"], after
    worker.succeed("/run/current-system/specialisation/without-emulation/bin/switch-to-configuration test", timeout=120)
    worker.succeed("test ! -e /proc/sys/fs/binfmt_misc/aarch64-linux")
    controller.fail("cast builder probe emulated --system aarch64-linux --emulated-on x86_64-linux", timeout=330)
    failed = json.loads(controller.succeed("cast builder capabilities emulated"))
    assert not next(row for row in failed if row["system"] == "aarch64-linux")["ready"], failed
    assert next(row for row in failed if row["system"] == "x86_64-linux")["ready"], failed
    controller.succeed("cast builder probe emulated --system x86_64-linux", timeout=330)
    print("CAST_WORKER_EMULATION_OK actual-ARM-Bash sandbox nonce reboot explicit-rollback native-preserved")
  '';
}
