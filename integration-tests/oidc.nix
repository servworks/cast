{ pkgs, package, module }:
let
  kanidm = pkgs.kanidmWithSecretProvisioning_1_9;
  adminPassword = "Fixture-Only-Admin-7f9d3b-Strong-Password";
  userPassword = "Fixture-Only-User-83ab91-Strong-Password";
  clientSecret = pkgs.writeText "muros-test-only-oidc-secret" "fixture-only-oidc-client-secret-7b83cda";
  certs = pkgs.runCommand "muros-test-only-tls" { nativeBuildInputs = [ pkgs.openssl ]; } ''
    mkdir "$out"
    openssl req -x509 -newkey rsa:2048 -nodes -days 3650 -subj '/CN=Muros Fixture CA' \
      -keyout "$out/ca.key" -out "$out/ca.pem" -addext 'basicConstraints=critical,CA:TRUE'
    openssl req -newkey rsa:2048 -nodes -subj '/CN=id.muros.test' \
      -keyout "$out/server.key" -out server.csr
    printf '%s\n' 'subjectAltName=DNS:id.muros.test,DNS:build.muros.test' \
      'basicConstraints=critical,CA:FALSE' 'extendedKeyUsage=serverAuth' > extensions
    openssl x509 -req -in server.csr -CA "$out/ca.pem" -CAkey "$out/ca.key" -CAcreateserial \
      -days 3650 -out "$out/server.pem" -extfile extensions
    openssl req -x509 -newkey rsa:2048 -nodes -days 3650 -subj '/CN=Unrelated Fixture CA' \
      -keyout unrelated.key -out "$out/unrelated.pem" -addext 'basicConstraints=critical,CA:TRUE'
  '';
  browser = pkgs.writeShellScript "muros-kanidm-browser" ''
    export MUROS_TEST_PLAYWRIGHT=${pkgs.playwright-driver}
    export PLAYWRIGHT_BROWSERS_PATH=${pkgs.playwright-driver.browsers-chromium}
    export MUROS_TEST_USER_PASSWORD=${pkgs.lib.escapeShellArg userPassword}
    export KANIDM_PASSWORD=${pkgs.lib.escapeShellArg adminPassword}
    export NODE_EXTRA_CA_CERTS=${certs}/ca.pem
    exec ${pkgs.nodejs}/bin/node ${./oidc-browser.cjs}
  '';
in pkgs.testers.runNixOSTest {
  name = "muros-kanidm-oidc";
  nodes.server = { ... }: {
    imports = [ module ];
    virtualisation.memorySize = 4096;
    virtualisation.cores = 4;
    fonts.packages = [ pkgs.dejavu_fonts ];
    networking.hosts = {
      "127.0.0.1" = [ "build.muros.test" ];
      "127.0.0.2" = [ "id.muros.test" "wrong.muros.test" ];
    };
    security.pki.certificateFiles = [ "${certs}/ca.pem" ];
    services.kanidm = {
      package = kanidm;
      server = {
        enable = true;
        settings = {
          domain = "id.muros.test";
          origin = "https://id.muros.test";
          bindaddress = "127.0.0.2:443";
          tls_chain = "${certs}/server.pem";
          tls_key = "${certs}/server.key";
        };
      };
      client = {
        enable = true;
        settings = {
          uri = "https://id.muros.test";
          ca_path = "${certs}/ca.pem";
          verify_ca = true;
          verify_hostnames = true;
        };
      };
      provision = {
        enable = true;
        instanceUrl = "https://id.muros.test";
        acceptInvalidCerts = false;
        idmAdminPasswordFile = pkgs.writeText "muros-test-only-idm-admin" adminPassword;
        groups = {
          muros_users.members = [ "alice" "bob" ];
          muros_admins.members = [ "alice" ];
        };
        persons = {
          alice.displayName = "Alice Builder";
          bob.displayName = "Bob Reader";
          denied.displayName = "No Build Access";
        };
        systems.oauth2.muros = {
          displayName = "Muros Fixture";
          originUrl = "https://build.muros.test/auth/callback";
          originLanding = "https://build.muros.test/";
          basicSecretFile = clientSecret;
          preferShortUsername = true;
          scopeMaps.muros_users = [ "openid" "profile" ];
          claimMaps.build_role.valuesByGroup.muros_admins = [ "admin" ];
        };
      };
    };
    services.murosd = {
      enable = true;
      inherit package;
      database.createLocally = true;
      credentials.oidc = "/run/muros-test-client-secret";
      settings = {
        listen = "127.0.0.1:8090";
        api-endpoint = "https://build.muros.test/";
        allowed-hosts = [ "build.muros.test" ];
        auth.oidc = {
          issuer = "https://id.muros.test/oauth2/openid/muros";
          client-id = "muros";
          client-secret-file = "/run/credentials/murosd.service/oidc";
          admin-claim = "build_role";
          admin-value = "admin";
        };
      };
    };
    systemd.services.murosd.environment.SSL_CERT_FILE = "${certs}/ca.pem";
    systemd.tmpfiles.rules = [ "C /run/muros-test-client-secret 0400 root root - ${clientSecret}" ];
    services.nginx = {
      enable = true;
      virtualHosts."build.muros.test" = {
        listen = [ { addr = "127.0.0.1"; port = 443; ssl = true; } ];
        forceSSL = true;
        sslCertificate = "${certs}/server.pem";
        sslCertificateKey = "${certs}/server.key";
        locations."/" = {
          proxyPass = "http://127.0.0.1:8090";
          extraConfig = "proxy_set_header Host build.muros.test;";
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
      server.wait_for_unit("murosd.service")
      server.wait_for_unit("nginx.service")
      server.wait_until_succeeds("curl -fsS https://id.muros.test/oauth2/openid/muros/.well-known/openid-configuration")
      server.succeed("curl -fsS https://build.muros.test/health")
      server.fail("curl -fsS --cacert ${certs}/unrelated.pem https://id.muros.test/")
      server.fail("curl -fsS https://wrong.muros.test/")

      with subtest("Muros rejects an untrusted issuer certificate"):
          server.succeed("mkdir -p /run/systemd/system/murosd.service.d /tmp/empty-ca")
          server.succeed("printf '[Service]\\nEnvironment=SSL_CERT_FILE=${certs}/unrelated.pem\\nEnvironment=SSL_CERT_DIR=/tmp/empty-ca\\n' > /run/systemd/system/murosd.service.d/ca-test.conf")
          server.succeed("systemctl daemon-reload; systemctl restart murosd")
          server.succeed("test $(curl -sS -o /tmp/untrusted-body -w '%{http_code}' https://build.muros.test/auth/login) = 503")
          server.succeed("rm /run/systemd/system/murosd.service.d/ca-test.conf; systemctl daemon-reload; systemctl restart murosd")
          server.succeed("test $(curl -sS -o /dev/null -w '%{http_code}' https://build.muros.test/auth/login) = 303")

      for person in ["alice", "bob", "denied"]:
          server.succeed("KANIDM_RECOVER_ACCOUNT_PASSWORD=${userPassword} ${kanidm}/bin/kanidmd scripting recover-account -c ${configFile} " + person + " --from-environment >/dev/null")
      server.succeed("KANIDM_PASSWORD=${adminPassword} kanidm login --name idm_admin")
      server.succeed("mkdir -p /root/.pki/nssdb /tmp/kanidm-captures; certutil -N --empty-password -d sql:/root/.pki/nssdb")
      server.succeed("certutil -A -d sql:/root/.pki/nssdb -n muros-fixture -t 'C,,' -i ${certs}/ca.pem")
      try:
          server.succeed("${browser}", timeout=240)
      finally:
          server.copy_from_machine("/tmp/kanidm-captures")
      server.succeed("sudo -u postgres psql murosd -tAc 'SELECT count(*) FROM web_session' | grep '^0$'")
      print("MUROS_KANIDM_OIDC_OK")
    '';
}
