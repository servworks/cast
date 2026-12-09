{ pkgs, package, module }:
let
  kanidm = pkgs.kanidmWithSecretProvisioning_1_9;
  adminPassword = "Fixture-Only-Admin-7f9d3b-Strong-Password";
  userPassword = "Fixture-Only-User-83ab91-Strong-Password";
  clientSecret = pkgs.writeText "cast-test-only-oidc-secret" "fixture-only-oidc-client-secret-7b83cda";
  certs = pkgs.runCommand "cast-test-only-tls" { nativeBuildInputs = [ pkgs.openssl ]; } ''
    mkdir "$out"
    openssl req -x509 -newkey rsa:2048 -nodes -days 3650 -subj '/CN=Cast Fixture CA' \
      -keyout "$out/ca.key" -out "$out/ca.pem" -addext 'basicConstraints=critical,CA:TRUE'
    openssl req -newkey rsa:2048 -nodes -subj '/CN=id.cast.test' \
      -keyout "$out/server.key" -out server.csr
    printf '%s\n' 'subjectAltName=DNS:id.cast.test,DNS:build.cast.test' \
      'basicConstraints=critical,CA:FALSE' 'extendedKeyUsage=serverAuth' > extensions
    openssl x509 -req -in server.csr -CA "$out/ca.pem" -CAkey "$out/ca.key" -CAcreateserial \
      -days 3650 -out "$out/server.pem" -extfile extensions
    openssl req -x509 -newkey rsa:2048 -nodes -days 3650 -subj '/CN=Unrelated Fixture CA' \
      -keyout unrelated.key -out "$out/unrelated.pem" -addext 'basicConstraints=critical,CA:TRUE'
  '';
  browser = pkgs.writeShellScript "cast-kanidm-browser" ''
    export CAST_TEST_PLAYWRIGHT=${pkgs.playwright-driver}
    export PLAYWRIGHT_BROWSERS_PATH=${pkgs.playwright-driver.browsers-chromium}
    export CAST_TEST_USER_PASSWORD=${pkgs.lib.escapeShellArg userPassword}
    export KANIDM_PASSWORD=${pkgs.lib.escapeShellArg adminPassword}
    export NODE_EXTRA_CA_CERTS=${certs}/ca.pem
    exec ${pkgs.nodejs}/bin/node ${./oidc-browser.cjs}
  '';
in pkgs.testers.runNixOSTest {
  name = "cast-kanidm-oidc";
  nodes.server = { ... }: {
    imports = [ module ];
    virtualisation.memorySize = 4096;
    virtualisation.cores = 4;
    fonts.packages = [ pkgs.dejavu_fonts ];
    networking.hosts = {
      "127.0.0.1" = [ "build.cast.test" ];
      "127.0.0.2" = [ "id.cast.test" "wrong.cast.test" ];
    };
    security.pki.certificateFiles = [ "${certs}/ca.pem" ];
    services.kanidm = {
      package = kanidm;
      server = {
        enable = true;
        settings = {
          domain = "id.cast.test";
          origin = "https://id.cast.test";
          bindaddress = "127.0.0.2:443";
          tls_chain = "${certs}/server.pem";
          tls_key = "${certs}/server.key";
        };
      };
      client = {
        enable = true;
        settings = {
          uri = "https://id.cast.test";
          ca_path = "${certs}/ca.pem";
          verify_ca = true;
          verify_hostnames = true;
        };
      };
      provision = {
        enable = true;
        instanceUrl = "https://id.cast.test";
        acceptInvalidCerts = false;
        idmAdminPasswordFile = pkgs.writeText "cast-test-only-idm-admin" adminPassword;
        groups = {
          cast_users.members = [ "alice" "bob" ];
          cast_admins.members = [ "alice" ];
        };
        persons = {
          alice.displayName = "Alice Builder";
          bob.displayName = "Bob Reader";
          denied.displayName = "No Build Access";
        };
        systems.oauth2.cast = {
          displayName = "Cast Fixture";
          originUrl = "https://build.cast.test/auth/callback";
          originLanding = "https://build.cast.test/";
          basicSecretFile = clientSecret;
          preferShortUsername = true;
          scopeMaps.cast_users = [ "openid" "profile" ];
          claimMaps.build_role.valuesByGroup.cast_admins = [ "admin" ];
        };
      };
    };
    services.castd = {
      enable = true;
      inherit package;
      database.createLocally = true;
      credentials.oidc = "/run/cast-test-client-secret";
      settings = {
        listen = "127.0.0.1:8090";
        api-endpoint = "https://build.cast.test/";
        allowed-hosts = [ "build.cast.test" ];
        auth.oidc = {
          issuer = "https://id.cast.test/oauth2/openid/cast";
          client-id = "cast";
          client-secret-file = "/run/credentials/castd.service/oidc";
          admin-claim = "build_role";
          admin-value = "admin";
        };
      };
    };
    systemd.services.castd.environment.SSL_CERT_FILE = "${certs}/ca.pem";
    systemd.tmpfiles.rules = [ "C /run/cast-test-client-secret 0400 root root - ${clientSecret}" ];
    services.nginx = {
      enable = true;
      virtualHosts."build.cast.test" = {
        listen = [ { addr = "127.0.0.1"; port = 443; ssl = true; } ];
        forceSSL = true;
        sslCertificate = "${certs}/server.pem";
        sslCertificateKey = "${certs}/server.key";
        locations."/" = {
          proxyPass = "http://127.0.0.1:8090";
          extraConfig = "proxy_set_header Host build.cast.test;";
        };
      };
    };
    environment.systemPackages = [ kanidm pkgs.curl pkgs.jq pkgs.nss.tools pkgs.nodejs ];
  };
  testScript = { nodes, ... }:
    let configFile = (pkgs.formats.toml { }).generate "kanidm-recovery.toml"
      (pkgs.lib.filterAttrsRecursive (_: value: value != null) nodes.server.services.kanidm.server.settings);
    in ''
      start_all()
      server.wait_for_unit("kanidm.service")
      server.wait_for_unit("castd.service")
      server.wait_for_unit("nginx.service")
      server.wait_until_succeeds("curl -fsS https://id.cast.test/oauth2/openid/cast/.well-known/openid-configuration")
      server.succeed("curl -fsS https://build.cast.test/health")
      server.fail("curl -fsS --cacert ${certs}/unrelated.pem https://id.cast.test/")
      server.fail("curl -fsS https://wrong.cast.test/")

      with subtest("Cast rejects an untrusted issuer certificate"):
          server.succeed("mkdir -p /run/systemd/system/castd.service.d /tmp/empty-ca")
          server.succeed("printf '[Service]\\nEnvironment=SSL_CERT_FILE=${certs}/unrelated.pem\\nEnvironment=SSL_CERT_DIR=/tmp/empty-ca\\n' > /run/systemd/system/castd.service.d/ca-test.conf")
          server.succeed("systemctl daemon-reload; systemctl restart castd")
          server.succeed("test $(curl -sS -o /tmp/untrusted-body -w '%{http_code}' https://build.cast.test/auth/login) = 503")
          server.succeed("rm /run/systemd/system/castd.service.d/ca-test.conf; systemctl daemon-reload; systemctl restart castd")
          server.succeed("test $(curl -sS -o /dev/null -w '%{http_code}' https://build.cast.test/auth/login) = 303")

      for person in ["alice", "bob", "denied"]:
          server.succeed("KANIDM_RECOVER_ACCOUNT_PASSWORD=${userPassword} ${kanidm}/bin/kanidmd scripting recover-account -c ${configFile} " + person + " --from-environment >/dev/null")
      server.succeed("KANIDM_PASSWORD=${adminPassword} kanidm login --name idm_admin")
      server.succeed("mkdir -p /root/.pki/nssdb /tmp/kanidm-captures; certutil -N --empty-password -d sql:/root/.pki/nssdb")
      server.succeed("certutil -A -d sql:/root/.pki/nssdb -n cast-fixture -t 'C,,' -i ${certs}/ca.pem")
      try:
          server.succeed("${browser}", timeout=240)
      finally:
          server.copy_from_machine("/tmp/kanidm-captures")
      server.succeed("sudo -u postgres psql castd -tAc 'SELECT count(*) FROM web_session' | grep '^0$'")
      print("CAST_KANIDM_OIDC_OK")
    '';
}
