{ pkgs, package, module }:
let
  system = pkgs.stdenv.hostPlatform.system;
  check = name: builtins.derivation {
    name = "muros-${name}"; inherit system;
    builder = "${pkgs.bash}/bin/bash";
    args = [ "-c" "echo ${name} > $out" ];
    outputHashMode = "flat"; outputHashAlgo = "sha256";
    outputHash = builtins.hashString "sha256" "${name}\n";
  };
  cache = pkgs.runCommand "muros-retry-cache" { nativeBuildInputs = [ pkgs.nix ]; } (''
    mkdir -p $out/nar
    printf 'StoreDir: /nix/store\nWantMassQuery: 1\nPriority: 40\n' > $out/nix-cache-info
  '' + pkgs.lib.concatMapStrings (name: let output = check name; in ''
    nix-store --dump ${output} > $out/nar/${name}.nar
    hash=$(nix --extra-experimental-features nix-command hash file --type sha256 --base32 $out/nar/${name}.nar)
    size=$(stat -c %s $out/nar/${name}.nar)
    ca=$(nix --extra-experimental-features nix-command hash file --type sha256 --base32 ${output})
    cat > $out/${builtins.substring 0 32 (baseNameOf output)}.narinfo <<EOF
    StorePath: ${output}
    URL: nar/${name}.nar
    Compression: none
    FileHash: sha256:$hash
    FileSize: $size
    NarHash: sha256:$hash
    NarSize: $size
    CA: fixed:sha256:$ca
    EOF
    printf 'References: \n' >> $out/${builtins.substring 0 32 (baseNameOf output)}.narinfo
  '') [ "retry" "never" ]);
  fixture = pkgs.writeText "retry-flake.nix" ''
    { outputs = _: let check = name: builtins.derivation {
      name = "muros-''${name}"; system = "${system}";
      builder = "${pkgs.bash}/bin/bash"; args = [ "-c" "echo ''${name} > $out" ];
      outputHashMode = "flat"; outputHashAlgo = "sha256";
      outputHash = builtins.hashString "sha256" "''${name}\n";
    }; in { checks.${system} = { retry = check "retry"; never = check "never"; }; }; }
  '';
in pkgs.testers.runNixOSTest {
  name = "muros-retry";
  nodes = {
    origin = { ... }: {
      systemd.services.cache-fixture = {
        wantedBy = [ "multi-user.target" ];
        serviceConfig.ExecStart = "${pkgs.python3}/bin/python ${./cache-faults.py} ${cache}";
      };
      systemd.services.git-fixture = {
        wantedBy = [ "multi-user.target" ]; path = [ pkgs.git pkgs.coreutils ];
        preStart = ''
          mkdir -p /srv/git/project; cd /srv/git/project
          git init -b main; git config user.name fixture; git config user.email fixture@example.org
          cp ${fixture} flake.nix; git add .; git commit -m 'test:retry fixture'
          chmod -R a+rX /srv/git
        '';
        serviceConfig.ExecStart = "${pkgs.git}/bin/git daemon --reuseaddr --export-all --base-path=/srv/git /srv/git";
      };
      networking.firewall.allowedTCPPorts = [ 9418 8082 ];
    };
    server = { ... }: {
      imports = [ module ];
      services.murosd = {
        enable = true; inherit package;
        credentials.token-secret = "/var/lib/muros-token";
        settings = {
          listen = "127.0.0.1:8090"; polling.spread = "0s";
          eval = { workers = 1; max-memory-size = 128; memory-limit = 512 * 1024 * 1024; };
          build = { max-concurrent = 1; timeout = "30s"; max-silent-time = "15s"; };
          token.hs256-secret-file = "/run/credentials/murosd.service/token-secret";
        };
      };
      systemd.tmpfiles.rules = [ "f /var/lib/muros-token 0600 murosd murosd - 01234567890123456789012345678901" ];
      nix.settings = { substituters = pkgs.lib.mkForce [ "http://origin:8082" ]; download-attempts = 1; };
      environment.systemPackages = [ package pkgs.jq ];
      virtualisation.memorySize = 1536;
    };
  };
  testScript = ''
    import json
    start_all()
    origin.wait_for_unit("git-fixture.service")
    origin.wait_for_unit("cache-fixture.service")
    server.wait_for_unit("murosd.service")
    server.succeed("install -o murosd -g murosd -m 600 /var/lib/muros-token /var/lib/murosd/test-key")
    server.succeed("""printf '[token]\\nhs256-secret-file = "/var/lib/murosd/test-key"\\n' > /var/lib/murosd/adm.toml""")
    token = server.succeed("murosadm -f /var/lib/murosd/adm.toml make-token --sub test --admin '*/*'").strip()
    server.succeed(f"muros login test http://127.0.0.1:8090 '{token}'")
    server.succeed("muros repo add git://origin/project --owner test --name project --interval 1s")
    server.wait_until_succeeds("""curl -fsS http://127.0.0.1:8090/api/v1/runs | jq -e 'length == 1 and .[0].status == "failed"'""", timeout=90)
    runs = json.loads(server.succeed("curl -fsS http://127.0.0.1:8090/api/v1/runs"))
    jobs = json.loads(server.succeed(f"curl -fsS http://127.0.0.1:8090/api/v1/runs/{runs[0]['id']}/jobs"))
    print(jobs)
    assert len(jobs) == 2 and all(j["attempts"] == 2 for j in jobs), jobs
    retried = next(j for j in jobs if j["attr"].endswith(".retry"))
    failed = next(j for j in jobs if j["attr"].endswith(".never"))
    assert retried["status"] == "cached" and failed["status"] == "failed", jobs
    for job in jobs:
        captured = server.succeed(f"curl -fsS http://127.0.0.1:8090/api/v1/jobs/{job['id']}/log")
        assert captured.count("infrastructure error; retrying once") == 1, captured
        attempts = json.loads(server.succeed(f"muros job attempts {job['id']}"))
        assert len(attempts) == 2 and [row["ordinal"] for row in attempts] == [1, 2], attempts
        assert attempts[0]["status"] == "failed" and attempts[1]["status"] == ("succeeded" if job["status"] == "cached" else "failed"), attempts
        assert all(row["mode"] == "substitute_only" and row["dispatch"]["candidates"] == [] and row["observations_complete"] for row in attempts), attempts
        for attempt in attempts:
            assert json.loads(server.succeed(f"muros job observations {attempt['id']}"))["records"] == []
    counts = json.loads(server.succeed("curl -fsS http://origin:8082/counts"))
    assert counts == {"/nar/retry.nar": 2, "/nar/never.nar": 2}, counts
    server.succeed("grep 'max-jobs = 0' /etc/nix/nix.conf; test ! -s /var/lib/murosd/machines")
    server.succeed("test $(find /nix/var/nix/gcroots/per-user/muros/latest -type l | wc -l) -eq 1")
    server.succeed("test -z \"$(find /var/lib/murosd/gcroots /nix/var/nix/gcroots/per-user/muros/runs -type l -print)\"")
    server.succeed("cat " + retried["outputs"][0] + " | grep retry")
  '';
}
