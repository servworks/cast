{ pkgs, package, module }:
let
  server = postgres: { ... }: {
    imports = [ module ];
    services.murosd = {
      enable = true;
      inherit package;
      database.createLocally = postgres;
      settings = {
        listen = "0.0.0.0:8090";
        api-endpoint = "http://localhost:8091/";
        allowed-hosts = [ "localhost" ];
        auth.proxy = {
          header = "X-Test-User";
          groups-header = "X-Test-Groups";
          trusted-proxies = [ "127.0.0.1" ];
          admin-group = "admin";
        };
      };
    };
    services.nginx = {
      enable = true;
      virtualHosts.localhost = {
        listen = [ { addr = "0.0.0.0"; port = 8091; } ];
        locations."/" = {
          proxyPass = "http://127.0.0.1:8090";
          extraConfig = ''
            proxy_set_header Host localhost;
            proxy_set_header X-Test-User alice;
            proxy_set_header X-Test-Groups admin;
          '';
        };
        locations."/reader/" = {
          proxyPass = "http://127.0.0.1:8090/";
          extraConfig = ''
            proxy_set_header Host localhost;
            proxy_set_header X-Test-User alice;
            proxy_set_header X-Test-Groups users;
          '';
        };
      };
    };
    networking.firewall.allowedTCPPorts = [ 8090 8091 ];
    virtualisation.memorySize = 1024;
  };
in pkgs.testers.runNixOSTest {
  name = "muros-proxy-auth";
  nodes = {
    sqlite = server false;
    postgres = server true;
    client = { ... }: { environment.systemPackages = [ pkgs.curl ]; };
  };
  testScript = ''
    import json
    import shlex

    start_all()
    for machine in [sqlite, postgres]:
        machine.wait_for_unit("murosd.service")
        machine.wait_for_unit("nginx.service")
        client.wait_until_succeeds(f"curl -fsS -H 'Host: localhost' http://{machine.name}:8091/health")
        jar = f"/tmp/{machine.name}.cookies"

        def send(method, path, body=None, csrf=None, origin="http://localhost:8091", direct=False, form=False, extra=None):
            port = 8090 if direct else 8091
            args = ["curl", "-sS", "-D", "/tmp/headers", "-o", "/tmp/body", "-w", "%{http_code}",
                    "-X", method, "-H", "Host: localhost", "-b", jar, "-c", jar]
            if origin is not None:
                args += ["-H", "Origin: " + origin]
            if csrf is not None:
                args += ["-H", "X-CSRF-Token: " + csrf]
            if body is not None:
                args += ["-H", "Content-Type: " + ("application/x-www-form-urlencoded" if form else "application/json"),
                         "--data", body if form else json.dumps(body)]
            for value in extra or []:
                args += ["-H", value]
            args += [f"http://{machine.name}:{port}{path}"]
            status = int(client.succeed(shlex.join(args)))
            return status, client.succeed("cat /tmp/body"), client.succeed("cat /tmp/headers")

        forged = ["X-Test-User: mallory", "X-Test-Groups: admin", "X-Forwarded-For: 127.0.0.1"]
        status, body, _ = send("GET", "/auth/me", direct=True, extra=forged)
        assert status == 200 and json.loads(body)["subject"] == ""
        status, body, headers = send("GET", "/auth/me", extra=forged)
        who = json.loads(body)
        assert status == 200 and who["subject"] == "alice" and who["admin"]
        assert "HttpOnly" in headers and "SameSite=Lax" in headers and "no-store" in headers
        csrf = who["csrf"]
        status, _, _ = send("POST", "/api/v1/repos", {"url": "https://example.org/team/project.git", "owner": "team", "name": "project"}, csrf=csrf)
        assert status == 201
        status, body, headers = send("GET", "/")
        assert status == 200 and "team/project" in body and "Add repository" in body
        assert "same-origin" in headers and "frame-ancestors" in headers
        assert send("GET", "/assets/style.css")[0] == 200
        assert send("GET", "/assets/log.js")[0] == 200
        assert send("GET", "/favicon.svg")[0] == 200
        status, body, _ = send("GET", "/reader/")
        assert status == 200 and "team/project" in body and "Add repository" not in body
        form_path = "/actions/repos/team/project/toggle"
        form_body = "csrf=" + csrf + "&enabled=false"
        assert send("POST", form_path, form_body, form=True)[0] == 303
        assert send("POST", form_path, form_body, form=True, origin=None)[0] == 403
        assert send("POST", "/reader" + form_path, form_body, form=True)[0] == 403
        path = "/api/v1/repos/team/project"
        for token, origin, expected in [(None, "http://localhost:8091", 403), ("invalid", "http://localhost:8091", 403),
                                         (csrf, "https://evil.example", 403), (csrf, None, 403), (csrf, "http://localhost:8091", 200)]:
            assert send("PATCH", path, {"enabled": False}, csrf=token, origin=origin)[0] == expected
        assert send("PATCH", path, {"enabled": False}, csrf=csrf, direct=True, extra=forged)[0] == 401
        assert send("PATCH", "/reader" + path, {"enabled": False}, csrf=csrf)[0] == 403
        machine.succeed("systemctl kill --kill-whom=main --signal=SIGKILL murosd")
        machine.wait_until_succeeds("test $(systemctl show murosd -p NRestarts --value) -ge 1")
        machine.wait_until_succeeds("systemctl is-active murosd")
        client.wait_until_succeeds(f"curl -fsS -H 'Host: localhost' http://{machine.name}:8091/health")
        status, body, headers = send("GET", "/auth/me")
        assert status == 200 and json.loads(body)["csrf"] == csrf and "set-cookie:" not in headers.lower()
        assert send("PATCH", path, {"enabled": False}, csrf=csrf)[0] == 200
        assert send("GET", "/auth/logout")[0] == 405
        assert send("POST", "/auth/logout", "csrf=wrong", form=True)[0] == 403
        client.succeed(f"cp {jar} /tmp/stale.cookies")
        status, _, headers = send("POST", "/auth/logout", "csrf=" + csrf, form=True)
        assert status == 303 and "Max-Age=0" in headers and "/oauth2/sign_out" in headers
        client.succeed(f"cp /tmp/stale.cookies {jar}")
        assert send("PATCH", path, {"enabled": False}, csrf=csrf)[0] == 403
        if machine == postgres:
            machine.succeed("sudo -u postgres psql murosd -tAc 'SELECT count(*) FROM web_session' | grep '^0$'")
            machine.succeed("sudo -u postgres psql murosd -tAc 'SELECT max(version) FROM seaql_migrations' | grep '^m0023_forge_free$'")
    print("MUROS_PROXY_AUTH_OK")
  '';
}
