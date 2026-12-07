{ pkgs, package, module }:
let
  keys = import (pkgs.path + "/nixos/tests/ssh-keys.nix") pkgs;
  hostKey = builtins.concatStringsSep " " (pkgs.lib.take 2 (pkgs.lib.splitString " " keys.snakeOilEd25519PublicKey));
  flake = pkgs.writeText "muros-import-flake.nix" ''
    { outputs = { self }: { checks.${pkgs.stdenv.hostPlatform.system}.proof = assert self ? rev; builtins.derivation {
      name = "muros-import-proof"; system = "${pkgs.stdenv.hostPlatform.system}";
      builder = "/bin/sh"; args = [ "-c" "echo imported-remote-build >&2; echo imported > $out" ];
    }; }; }
  '';
  repos = pkgs.writeText "repos.json" (builtins.toJSON {
    "legacy/project" = {
      name = "legacy/project"; url = "git@builder:project"; default_branch = "main"; poll_interval = 30;
    };
  });
  machines = pkgs.writeText "builders.json" (builtins.toJSON {
    machines = {
      remote = { address = "builder"; user = "nix-ssh"; jobs = 2; speed = 3; features = "kvm,big-parallel"; enabled = true; inherit hostKey; };
      unpinned = { address = "unused"; user = "nix-ssh"; jobs = 1; speed = 1; features = ""; enabled = true; };
    };
    systems = { "${pkgs.stdenv.hostPlatform.system}" = "remote"; riscv64-linux = ""; };
  });
  serverNode = postgres: { ... }: {
    imports = [ module ];
    services.murosd = {
      enable = true; inherit package;
      database.createLocally = postgres;
      credentials = { token-secret = "/var/lib/import-token"; builder-key = "/var/lib/import-key"; };
      settings = {
        listen = "127.0.0.1:8090"; polling.spread = "0s";
        eval = { workers = 1; max-memory-size = 128; memory-limit = 512 * 1024 * 1024; };
        build = { max-concurrent = 1; ssh-key-file = "/run/credentials/murosd.service/builder-key"; };
        token.hs256-secret-file = "/run/credentials/murosd.service/token-secret";
      };
    };
    systemd.tmpfiles.rules = [
      "f /var/lib/import-token 0600 murosd murosd - 01234567890123456789012345678901"
      "C /var/lib/import-key 0600 murosd murosd - ${keys.snakeOilPrivateKey}"
    ];
    programs.ssh.extraConfig = ''
      Host builder
        IdentityFile /var/lib/import-key
        UserKnownHostsFile /etc/import-known-hosts
        StrictHostKeyChecking yes
        IdentitiesOnly yes
    '';
    environment.etc."import-known-hosts".text = "builder ${hostKey}\n";
    environment.systemPackages = [ package pkgs.jq pkgs.git ];
    nix.settings.substituters = pkgs.lib.mkForce [ ];
    virtualisation.memorySize = 1536;
  };
in pkgs.testers.runNixOSTest {
  name = "muros-import-state";
  nodes = {
    sqlite = serverNode false;
    postgres = serverNode true;
    builder = { ... }: {
      imports = [ (import ./worker-node.nix { inherit keys; }) ];
      nix.settings = { experimental-features = [ "nix-command" ]; substituters = pkgs.lib.mkForce [ ]; };
      users.users.git = { isNormalUser = true; openssh.authorizedKeys.keys = [ keys.snakeOilPublicKey ]; };
      services.openssh.hostKeys = [ { type = "ed25519"; path = "/etc/ssh/test_host_key"; } ];
      systemd.tmpfiles.rules = [ "C /etc/ssh/test_host_key 0600 root root - ${keys.snakeOilEd25519PrivateKey}" ];
      environment.systemPackages = [ pkgs.git pkgs.bash ];
      virtualisation.memorySize = 1024;
    };
  };
  testScript = ''
    import json
    import shlex
    start_all()
    builder.wait_for_unit("sshd.service")
    builder.succeed("install -d -o git -g users /home/git/project; cp ${flake} /home/git/project/flake.nix; chown git:users /home/git/project/flake.nix")
    builder.succeed("printf %s " + shlex.quote('muros.recipe { name = "checks" }') + " > /home/git/project/.muros.lua; chown git:users /home/git/project/.muros.lua")
    builder.succeed("sudo -u git git -C /home/git/project init -b main; sudo -u git git -C /home/git/project add .; sudo -u git git -C /home/git/project -c user.name=Fixture -c user.email=fixture@example.test commit -m test:import")
    commit = builder.succeed("sudo -u git git -C /home/git/project rev-parse HEAD").strip()
    builder.succeed("test ! -e /project")
    for machine, database in [(sqlite, "sqlite:///var/lib/murosd/server.db?mode=rwc"), (postgres, "postgresql:///murosd?host=/run/postgresql&user=murosd")]:
        with subtest(machine.name + " offline import, daemon reconciliation, CLI activation and actual SCP fetch"):
            machine.wait_for_unit("murosd.service")
            machine.succeed("systemctl stop murosd; mkdir /tmp/snapshot; cp ${repos} /tmp/snapshot/repos.json; cp ${machines} /tmp/snapshot/builders.json; chmod -R a+rX /tmp/snapshot")
            before = machine.succeed("sha256sum /tmp/snapshot/*.json")
            preview = json.loads(machine.succeed("muros admin -f /not-present import-state /tmp/snapshot --dry-run"))
            assert preview["repositories"][0]["url"] == "git@builder:project", preview
            config = '[database]\nurl = ' + json.dumps(database) + '\n[token]\nhs256-secret-file = "/var/lib/import-token"\n'
            machine.succeed("printf %s " + shlex.quote(config) + " > /tmp/admin.toml")
            adm = "sudo -u murosd muros admin -f /tmp/admin.toml"
            result = json.loads(machine.succeed(adm + " import-state /tmp/snapshot"))
            assert result["inserted"] == {"repositories":1,"builders":2,"systems":1}, result
            assert any("unpinned" in warning for warning in result["warnings"]), result
            repeated = json.loads(machine.succeed(adm + " import-state /tmp/snapshot"))
            assert repeated["inserted"] == {"repositories":0,"builders":0,"systems":0}, repeated
            assert repeated["unchanged"] == result["inserted"], repeated
            assert machine.succeed("sha256sum /tmp/snapshot/*.json") == before
            machine.succeed("test ! -s /var/lib/murosd/machines; systemctl start murosd")
            machine.wait_for_unit("murosd.service")
            machine.succeed("test ! -s /var/lib/murosd/machines")
            machine.succeed("grep 'max-jobs = 0' /etc/nix/nix.conf; test $(stat -c %a /run/murosd/builder-key) = 600")
            token = machine.succeed(adm + " make-token --sub import-fixture --admin '*/*'").strip()
            cli = "MUROS_CONFIG=/tmp/client.toml muros"
            machine.succeed(cli + " login fixture http://127.0.0.1:8090 " + shlex.quote(token))
            repositories = json.loads(machine.succeed(cli + " repo list"))
            assert len(repositories) == 1 and repositories[0]["enabled"] is False, repositories
            assert repositories[0]["url"] == "git@builder:project", repositories
            assert json.loads(machine.succeed(cli + " run list --all")) == []
            assert json.loads(machine.succeed(cli + " builder check remote"))["reachable"] is True
            proof = json.loads(machine.succeed(cli + " builder probe remote --system ${pkgs.stdenv.hostPlatform.system}", timeout=330))
            assert proof["ready"] is True
            expected = "ssh-ng://nix-ssh@builder?remote-program=muros-worker-v2-build-" + proof["proof"]["profile"]["profile_id"] + " ${pkgs.stdenv.hostPlatform.system}"
            machine.succeed("grep -F " + shlex.quote(expected) + " /var/lib/murosd/machines; test $(wc -l < /var/lib/murosd/machines) = 1")
            machine.succeed(cli + " repo enable legacy/project")
            machine.wait_until_succeeds("curl -fsS http://127.0.0.1:8090/api/v1/runs | jq -e 'length == 1 and .[0].status == \"succeeded\"'", timeout=120)
            runs = json.loads(machine.succeed(cli + " run list --all"))
            assert runs[0]["commit"] == commit, runs
            run_id = runs[0]["id"]
            detail = json.loads(machine.succeed(cli + " run show " + run_id))
            assert len(detail["jobs"]) == 1 and detail["jobs"][0]["builder"] == "remote", detail
            assert detail["jobs"][0]["status"] == "succeeded", detail
            outputs = detail["jobs"][0]["outputs"]
            assert len(outputs) == 1, outputs
            output = outputs[0]
            machine.succeed("grep imported " + shlex.quote(output))
            builder.succeed("nix path-info " + shlex.quote(output))
            machine.succeed("systemctl restart murosd")
            machine.wait_for_unit("murosd.service")
            assert len(json.loads(machine.succeed(cli + " run list --all"))) == 1
    print("MUROS_IMPORT_VM_OK")
  '';
}
