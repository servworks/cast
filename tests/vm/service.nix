{ pkgs, package, module }:
pkgs.testers.runNixOSTest {
  name = "muros-service";
  nodes = {
    sqlite = { ... }: {
      imports = [ module ];
      services.murosd = {
        enable = true;
        inherit package;
        settings.listen = "127.0.0.1:8090";
      };
      environment.systemPackages = [ package ];
      virtualisation.memorySize = 1024;
    };
    postgres = { ... }: {
      imports = [ module ];
      services.murosd = {
        enable = true;
        inherit package;
        database.createLocally = true;
        settings.listen = "[::1]:8190";
      };
      systemd.services.postgresql-setup.preStart = "${pkgs.coreutils}/bin/sleep 3";
      virtualisation.memorySize = 1024;
    };
  };
  testScript = ''
    start_all()
    for machine, address in [(sqlite, "127.0.0.1:8090"), (postgres, "[::1]:8190")]:
        machine.wait_for_unit("murosd.service")
        machine.succeed("test $(systemctl show murosd -p NRestarts --value) = 0")
        machine.succeed(f"curl -fsS http://{address}/health | grep '\"status\":\"ok\"'")
        machine.succeed(f"curl -fsS http://{address}/api/v1/repos | grep '\\[\\]'")
        machine.succeed("grep 'max-jobs = 0' /etc/nix/nix.conf")
        machine.succeed("test $(systemctl show murosd -p User --value) = murosd")
        machine.succeed("systemctl restart murosd")
        machine.wait_for_unit("murosd.service")
        machine.succeed(f"curl -fsS http://{address}/health")
    sqlite.succeed("test -f /var/lib/murosd/server.db")
    sqlite.succeed("muros --help; muros admin --help; muros serve --help")
    postgres.succeed("sudo -u postgres psql murosd -c 'SELECT * FROM seaql_migrations'")
    print("MUROS_SERVICE_OK")
  '';
}
