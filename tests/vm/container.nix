{ pkgs, package, module }:
let
  system = pkgs.stdenv.hostPlatform.system;
  keys = import (pkgs.path + "/nixos/tests/ssh-keys.nix") pkgs;
  reference = "53a704a75e49e4b17eb5c3c8419609872f31da59";
  storeScript = pkgs.fetchurl {
    url = "https://raw.githubusercontent.com/bresilla/nixos/${reference}/devices/minisforum-hm90/container-store.sh";
    hash = "sha256-P7DkjY5JiDEy8SfMlDwFXYgG/gEkeFXh+H0CLzlZYkA=";
  };
  storePatched = pkgs.runCommand "container-store.sh" { } ''
    substitute ${storeScript} $out \
      --replace-fail "mount --bind /nix" "mount --rbind /nix" \
      --replace-fail "cp -a --link" "cp -a"
  '';
  storeSync = pkgs.writeShellApplication {
    name = "container-store";
    runtimeInputs = [ pkgs.systemd pkgs.nix pkgs.coreutils pkgs.gnugrep pkgs.util-linux ];
    text = ''
      # shellcheck source=/dev/null
      source ${storePatched}
    '';
  };
  fixture = pkgs.writeText "container-flake.nix" ''
    { outputs = { self }: { checks.${system}.proof = assert self ? rev; builtins.derivation {
      name = "muros-container-proof"; system = "${system}";
      builder = "/bin/sh"; args = [ "-c" "echo MUROS_CONTAINER_REMOTE_BUILD >&2; echo remote-only > $out" ];
    }; }; }
  '';
  evaluator = pkgs.writeShellScriptBin "nix-eval-jobs" ''
    set -eu
    test ! -r /run/credentials/murosd.service/token-secret
    test ! -r /var/lib/murosd/server.db
    checked=0
    for proc in /proc/[0-9]*; do
      if [ "$(cat "$proc/comm" 2>/dev/null || true)" = murosd ]; then
        checked=$((checked + 1))
        for file in "$proc/environ" "$proc/mem" "$proc/fd/0" "$proc/root/run/credentials/murosd.service/token-secret"; do
          if (exec 9< "$file") 2>/dev/null; then
            echo "sandbox can open protected daemon process data" >&2
            exit 1
          fi
        done
      fi
    done
    test "$checked" -gt 0
    for file in /proc/[0-9]*/root/run/credentials/murosd.service/token-secret; do
      test ! -r "$file"
    done
    echo MUROS_CONTAINER_SANDBOX_ISOLATED >&2
    exec ${pkgs.nix-eval-jobs}/bin/nix-eval-jobs "$@"
  '';
in pkgs.testers.runNixOSTest {
  name = "muros-container";
  nodes = {
    builder = { ... }: {
      imports = [ (import ./worker-node.nix { inherit keys; maxJobs = 1; }) ];
      nix.settings = { experimental-features = [ "nix-command" ]; substituters = pkgs.lib.mkForce []; max-jobs = 1; };
      services.openssh.hostKeys = [ { type = "ed25519"; path = "/etc/ssh/test_host_key"; } ];
      systemd.tmpfiles.rules = [ "C /etc/ssh/test_host_key 0600 root root - ${keys.snakeOilEd25519PrivateKey}" ];
      systemd.services.git-fixture = {
        wantedBy = [ "multi-user.target" ]; path = [ pkgs.git pkgs.coreutils ];
        preStart = ''
          mkdir -p /srv/git/project; cd /srv/git/project
          git init -b main; git config user.name fixture; git config user.email fixture@example.org
          cp ${fixture} flake.nix
          git add .; git commit -m 'test:container fixture'
          chmod -R a+rX /srv/git
        '';
        serviceConfig.ExecStart = "${pkgs.git}/bin/git daemon --reuseaddr --export-all --base-path=/srv/git /srv/git";
      };
      environment.systemPackages = [ pkgs.git pkgs.bash ];
      networking.firewall.allowedTCPPorts = [ 9418 ];
      virtualisation.memorySize = 1536;
    };
    host = { config, ... }: {
      virtualisation = { memorySize = 4096; writableStore = true; diskSize = 8192; };
      networking.resolvconf.enable = false;
      environment.etc."resolv.conf".text = "";
      networking.nat = { enable = true; internalInterfaces = [ "ve-ci" ]; externalInterface = "eth1"; };
      nix.settings.allowed-users = [ "root" "@wheel" ];
      environment.systemPackages = [ pkgs.jq pkgs.nixos-container ];
      containers.ci = {
        autoStart = true; privateUsers = 524288; privateNetwork = true;
        extraFlags = [
          "--private-users-ownership=auto"
          "--drop-capability=CAP_NET_RAW,CAP_MKNOD,CAP_AUDIT_CONTROL,CAP_NET_ADMIN"
          "--no-new-privileges=yes"
          "--network-veth"
          "--tmpfs=/nix/var/nix/db"
          "--tmpfs=/nix/var/nix/daemon-socket"
          "--tmpfs=/nix/var/nix/gcroots"
          "--overlay=/var/lib/nixos-containers/ci.store/lower:/var/lib/nixos-containers/ci.store/upper:/nix/store"
        ] ++ map (call: "--system-call-filter=~${call}") [
          "@obsolete" "@cpu-emulation" "@debug" "@swap" "@raw-io" "@reboot" "@module"
          "bpf" "userfaultfd" "keyctl" "add_key" "request_key"
        ];
        config = {
          imports = [ module ];
          system.stateVersion = "26.05";
          networking.useHostResolvConf = false;
          networking.firewall.allowedTCPPorts = [ 8090 ];
          boot.nixStoreMountOpts = [ "nodev" "nosuid" ];
          services.logrotate.enable = false;
          nix.enable = true;
          nix.settings.substituters = pkgs.lib.mkForce [];
          systemd.services.store-register = {
            unitConfig.DefaultDependencies = false;
            after = [ "local-fs.target" ];
            before = [ "nix-daemon.socket" "sockets.target" ];
            wantedBy = [ "sockets.target" ];
            serviceConfig.Type = "oneshot";
            script = "${pkgs.nix}/bin/nix-store --load-db < /var/lib/container-store/registration";
          };
          services.murosd = {
            enable = true; inherit package;
            credentials = { token-secret = "/var/lib/muros-token"; builder-key = "/var/lib/muros-ssh"; };
            settings = {
              listen = "0.0.0.0:8090"; polling.spread = "0s";
              eval = {
                workers = 1; max-memory-size = 128; memory-limit = 512 * 1024 * 1024;
                timeout = "30s"; procfs = "parent-read-only";
              };
              build = { max-concurrent = 1; ssh-key-file = "/run/credentials/murosd.service/builder-key"; };
              token.hs256-secret-file = "/run/credentials/murosd.service/token-secret";
            };
          };
          systemd.services.murosd.path = pkgs.lib.mkBefore [ evaluator ];
          systemd.tmpfiles.rules = [
            "f /var/lib/muros-token 0600 murosd murosd - 01234567890123456789012345678901"
            "C /var/lib/muros-ssh 0600 murosd murosd - ${keys.snakeOilPrivateKey}"
          ];
          environment.systemPackages = [ package pkgs.jq ];
        };
      };
      systemd.services."container@ci" = {
        requires = [ "container-store-ci.service" ]; after = [ "container-store-ci.service" ];
        serviceConfig = {
          MemoryMax = "3G"; TasksMax = 8192;
          BindReadOnlyPaths = [ "/nix/var/nix/container-stores/ci:/nix/store" ];
          RestrictAddressFamilies = [ "AF_UNIX" "AF_NETLINK" "AF_INET" "AF_INET6" ];
        };
        postStart = pkgs.lib.mkAfter ''
          pid=$(${pkgs.systemd}/bin/machinectl show ci -p Leader --value)
          inside() { ${pkgs.util-linux}/bin/nsenter -t "$pid" -n ${pkgs.iproute2}/bin/ip "$@"; }
          inside link set host0 name eth0
          inside link set eth0 up
          inside addr add 10.231.2.2 dev eth0
          inside route add 10.231.2.1 dev eth0
          inside route add default via 10.231.2.1
          ${pkgs.iproute2}/bin/ip link set ve-ci up
          ${pkgs.iproute2}/bin/ip addr add 10.231.2.1 dev ve-ci
          ${pkgs.iproute2}/bin/ip route add 10.231.2.2 dev ve-ci
        '';
      };
      systemd.services.container-store-ci = {
        environment = { INSTANCE = "ci"; OWN_NIX = "1"; };
        serviceConfig = {
          Type = "oneshot"; PrivateMounts = true;
          EnvironmentFile = "/etc/nixos-containers/ci.conf";
          ExecStart = "${storeSync}/bin/container-store";
        };
      };
    };
  };
  testScript = ''
    import json
    import shlex
    start_all()
    builder.wait_for_unit("sshd.service")
    builder.wait_for_unit("git-fixture.service")
    host.wait_for_unit("container@ci.service")

    def inside(command):
        return host.succeed("nixos-container run ci -- sh -ec " + shlex.quote(command))

    host.wait_until_succeeds("curl -fsS -H 'Host: localhost' http://10.231.2.2:8090/health", timeout=60)
    inside("test $(systemctl show murosd -p NRestarts --value) = 0")
    inside("test $(systemctl show murosd -p NoNewPrivileges --value) = yes; test -z \"$(systemctl show murosd -p CapabilityBoundingSet --value)\"")
    inside("grep 'max-jobs = 0' /etc/nix/nix.conf")
    inside("install -o murosd -g murosd -m 600 /var/lib/muros-token /var/lib/murosd/test-key")
    inside("""printf '[token]\\nhs256-secret-file = "/var/lib/murosd/test-key"\\n' > /var/lib/murosd/adm.toml""")
    token = inside("muros admin -f /var/lib/murosd/adm.toml make-token --sub container --admin '*/*'").strip()

    def api(method, path, body=None):
        command = f"curl -fsS -X {method} -H 'Host: localhost' -H 'Authorization: Bearer {token}' -H 'Content-Type: application/json' "
        if body is not None:
            command += "--data " + shlex.quote(json.dumps(body)) + " "
        result = host.succeed(command + f"http://10.231.2.2:8090/api/v1/{path}")
        return json.loads(result) if result.strip() else None

    ${import ./enroll-worker.nix { inherit pkgs; }}
    api("POST", "builders", {"name": "remote", "address": "192.168.1.1", "systems": ["${system}"], "enabled": True, "host_key": "${builtins.concatStringsSep " " (pkgs.lib.take 2 (pkgs.lib.splitString " " keys.snakeOilEd25519PublicKey))}"})
    verify_worker()
    api("POST", "repos", {"owner": "test", "name": "project", "url": "git://192.168.1.1/project", "poll_interval": 2})
    host.wait_until_succeeds("""curl -fsS -H 'Host: localhost' http://10.231.2.2:8090/api/v1/runs | jq -e 'length == 1 and (.[0].status == "succeeded" or .[0].status == "failed")'""", timeout=90)
    run = api("GET", "runs")[0]
    jobs = api("GET", f"runs/{run['id']}/jobs")
    eval_log = host.succeed(f"curl -fsS -H 'Host: localhost' http://10.231.2.2:8090/api/v1/runs/{run['id']}/log")
    assert run["status"] == "succeeded", (run, jobs, eval_log)
    assert "MUROS_CONTAINER_SANDBOX_ISOLATED" in eval_log, eval_log
    assert len(jobs) == 1 and jobs[0]["status"] == "succeeded" and jobs[0]["builder"] == "remote", jobs
    assert "MUROS_CONTAINER_REMOTE_BUILD" in builder.succeed("nix-store -l " + shlex.quote(jobs[0]["drv_path"]))
    inside("test -z \"$(find /sys/fs/cgroup/system.slice/murosd.service -maxdepth 1 -name 'eval-*' -print)\"")
    inside("systemctl restart murosd; systemctl is-active murosd")
    assert api("GET", "runs")[0]["id"] == run["id"]
    output = jobs[0]["outputs"][0]
    inside("nix-store --check-validity " + shlex.quote(output))
    host.succeed("systemctl restart container@ci.service")
    host.wait_until_succeeds("curl -fsS -H 'Host: localhost' http://10.231.2.2:8090/health", timeout=60)
    inside("! nix-store --check-validity " + shlex.quote(output))
    assert api("GET", "runs")[0]["id"] == run["id"]
    api("POST", f"runs/{run['id']}/restart")
    host.wait_until_succeeds(f"""curl -fsS -H 'Host: localhost' http://10.231.2.2:8090/api/v1/runs/{run['id']} | jq -e '.status == "succeeded" or .status == "failed"'""", timeout=90)
    replay = api("GET", f"runs/{run['id']}")
    replay_jobs = api("GET", f"runs/{run['id']}/jobs")
    assert replay["status"] == "succeeded", (replay, replay_jobs)
    assert len(replay_jobs) == 1 and replay_jobs[0]["outputs"] == [output], replay_jobs
    assert replay_jobs[0]["id"] != jobs[0]["id"], (jobs, replay_jobs)
    inside("nix-store --check-validity " + shlex.quote(output))
    report = {"deployment_reference": "${reference}", "private_users": 524288, "run": run, "jobs": jobs, "eval_log": eval_log, "replay_jobs": replay_jobs}
    script = "assert(muros.files.exists('flake.nix')); assert(io == nil and os == nil); muros.recipe { name = 'nested' }; print('MUROS_NESTED_LUA_OK')"
    builder.succeed("printf %s " + shlex.quote(script) + " > /srv/git/project/.muros.lua; git -C /srv/git/project add .; git -C /srv/git/project -c commit.gpgsign=false commit -m 'test:nested Lua worker'")
    revision = builder.succeed("git -C /srv/git/project rev-parse HEAD").strip()
    host.wait_until_succeeds("curl -fsS -H 'Host: localhost' http://10.231.2.2:8090/api/v1/runs | jq -e " + shlex.quote('any(.[]; .commit == "' + revision + '" and (.status == "succeeded" or .status == "failed"))'), timeout=90)
    lua_run = next(row for row in api("GET", "runs") if row["commit"] == revision)
    lua_jobs = api("GET", f"runs/{lua_run['id']}/jobs")
    assert lua_run["status"] == "succeeded" and len(lua_jobs) == 1, (lua_run, lua_jobs)
    assert lua_jobs[0]["recipe"] == "nested" and lua_jobs[0]["outputs"] == [output], lua_jobs
    lua_log = host.succeed(f"curl -fsS -H 'Host: localhost' http://10.231.2.2:8090/api/v1/runs/{lua_run['id']}/log")
    assert "MUROS_NESTED_LUA_OK" in lua_log, lua_log
    report.update(lua_run=lua_run, lua_jobs=lua_jobs, lua_log=lua_log)
    host.succeed("printf %s " + shlex.quote(json.dumps(report, indent=2)) + " > /tmp/container-report.json")
    host.copy_from_vm("/tmp/container-report.json")
    print("MUROS_CONTAINER_OK")
  '';
}
