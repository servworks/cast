self: { config, lib, pkgs, ... }:
let
  cfg = config.services.cast;
  format = pkgs.formats.toml { };
  configFile = format.generate "cast.toml" cfg.settings;
  state = cfg.settings.state.path;
  roots = cfg.settings.build.gc-roots;
  localPostgres = cfg.database.createLocally;
  grace = cfg.settings.build.shutdown-grace or "0s";
  graceParts = builtins.match "([0-9]+)(s|m|min|h)" grace;
  graceSeconds = if graceParts == null then 0 else
    lib.toInt (builtins.elemAt graceParts 0) * { s = 1; m = 60; min = 60; h = 3600; }.${builtins.elemAt graceParts 1};
  allowedHosts = cfg.settings.allowed-hosts or [ ];
  healthHost = if allowedHosts != [ ] then builtins.head allowedHosts else "localhost";
  health = pkgs.writeShellScript "cast-health" ''
    exec ${pkgs.curl}/bin/curl --fail --silent --show-error \
      --retry 30 --retry-delay 1 --retry-connrefused \
      --header ${lib.escapeShellArg "Host: ${healthHost}"} \
      ${lib.escapeShellArg cfg.healthCheckUrl}
  '';
  castAdminWrapper = pkgs.writeShellScriptBin "cast-admin" ''
    io_flag="--pipe"
    if [ -t 0 ] && [ -t 1 ]; then
      io_flag="--pty"
    fi
    exec systemd-run \
      "$io_flag" \
      --quiet --wait --collect --service-type=exec \
      -p User=cast -p Group=cast \
      -p StateDirectory=cast -p WorkingDirectory=${lib.escapeShellArg state} \
      ${lib.concatMapStringsSep " " (c: "-p LoadCredential=${lib.escapeShellArg c}") (lib.mapAttrsToList (n: p: "${n}:${p}") cfg.credentials)} \
      -- ${cfg.package}/bin/cast -f ${configFile} admin "$@"
  '';
in {
  options.services.cast = {
    enable = lib.mkEnableOption "cast remote Nix builder";
    package = lib.mkOption {
      type = lib.types.package;
      default = self.packages.${pkgs.stdenv.hostPlatform.system}.cast;
      description = "Package containing cast.";
    };
    settings = lib.mkOption {
      type = format.type;
      default = { };
      description = "cast TOML settings. Secret values must be file references.";
    };
    environmentFile = lib.mkOption {
      type = lib.types.nullOr lib.types.str;
      default = null;
      description = "Runtime environment file outside the Nix store.";
    };
    credentials = lib.mkOption {
      type = lib.types.attrsOf lib.types.str;
      default = { };
      description = "Credential names mapped to runtime source files for LoadCredential.";
    };
    mode = lib.mkOption {
      type = lib.types.enum [ "monolithic" ];
      default = "monolithic";
      description = "Daemon operating mode.";
    };
    logFormat = lib.mkOption {
      type = lib.types.enum [ "pretty" "json" ];
      default = "pretty";
      description = "Structured log output format for cast (sets CAST_LOG_FORMAT).";
    };
    database.createLocally = lib.mkEnableOption "a local PostgreSQL database with peer authentication";
    healthCheckUrl = lib.mkOption {
      type = lib.types.str;
      default = "http://${builtins.replaceStrings [ "[::]" "0.0.0.0" ] [ "[::1]" "127.0.0.1" ] cfg.settings.listen}/healthz";
      description = "Local health URL used by ExecStartPost.";
    };
    memoryMax = lib.mkOption {
      type = lib.types.str;
      default = "16G";
      description = "MemoryMax for cast, including its evaluation cgroup; at least eval.memory-limit plus headroom.";
    };
    memoryHigh = lib.mkOption {
      type = lib.types.nullOr lib.types.str;
      default = null;
      description = "Optional MemoryHigh throttling threshold below memoryMax.";
    };
    tasksMax = lib.mkOption {
      type = lib.types.int;
      default = 8192;
      description = "TasksMax for cast and its evaluator and Git subprocesses.";
    };
    secretsKeyFile = lib.mkOption {
      type = lib.types.nullOr lib.types.str;
      default = null;
      example = "/var/lib/cast-secrets/key";
      description = "Runtime file with the 32-byte job secrets key, passed to cast as the systemd credential secrets-key.";
    };
    stepPackages = lib.mkOption {
      type = lib.types.attrsOf lib.types.package;
      default = { };
      example = lib.literalExpression ''{ aarch64-linux = cast.packages.aarch64-linux.cast-static; }'';
      description = "Packages providing bin/cast-step for CI workers of other native systems, built from the same cast.";
    };
  };

  config = lib.mkIf cfg.enable {
    assertions = [
      {
        assertion = cfg.environmentFile == null || (lib.hasPrefix "/" cfg.environmentFile && !lib.hasPrefix "/nix/store/" cfg.environmentFile);
        message = "cast environmentFile must be an absolute runtime path outside the Nix store.";
      }
      {
        assertion = graceParts != null;
        message = "services.cast.settings.build.shutdown-grace must be a whole number of s, m, min or h, so the module can give systemd a longer stop timeout.";
      }
      {
        assertion = allowedHosts != [ ];
        message = "services.cast.settings.allowed-hosts must contain at least one hostname.";
      }
      {
        assertion = lib.all (path: lib.hasPrefix "/" path && !lib.hasPrefix "/nix/store/" path) (builtins.attrValues cfg.credentials);
        message = "cast credential source files must be absolute runtime paths outside the Nix store.";
      }
      {
        assertion =
          let
            tokenCfg = cfg.settings.auth.token or { };
            proxyCfg = cfg.settings.auth.proxy or { };
            s3Cfg = cfg.settings.storage.s3 or { };
            secretFiles = lib.filter (p: p != null) [
              (tokenCfg.hs512-secret-file or null)
              (tokenCfg.mldsa65-secret-file or null)
              (tokenCfg.hs256-secret-file or null)
              (tokenCfg.revocations-bearer-token-file or null)
              (tokenCfg.revocation-webhook-secret-file or null)
              (proxyCfg.proxy-secret-file or null)
              (s3Cfg.access-key-file or null)
              (s3Cfg.secret-key-file or null)
              (s3Cfg.token-file or null)
            ];
          in
          lib.all (p: !lib.hasPrefix "/nix/store/" (toString p)) secretFiles;
        message = "services.cast secret file paths must not point into /nix/store/.";
      }
    ];
    services.cast.settings = {
      listen = lib.mkDefault "[::]:8090";
      api-endpoint = lib.mkDefault "http://localhost:8090/";
      allowed-hosts = lib.mkDefault [ "localhost" "127.0.0.1" "[::1]" ];
      state.path = lib.mkDefault "/var/lib/cast";
      build.gc-roots = lib.mkDefault "/nix/var/nix/gcroots/per-user/cast";
      build.probe-expression = lib.mkDefault (toString (pkgs.writeText "cast-worker-probe.nix" (import ./worker-probe.nix { nixpkgs = pkgs.path; })));
      database.url = lib.mkDefault (if localPostgres then
        "postgresql:///cast?host=/run/postgresql&user=cast"
        else "sqlite://${state}/server.db?mode=rwc");
      jobs.cast-step = lib.mapAttrs (_: package: "${package}/bin/cast") cfg.stepPackages;
      secrets = lib.mkIf (cfg.secretsKeyFile != null) {
        key-file = "/run/credentials/cast.service/secrets-key";
      };
    };
    services.cast.credentials = lib.mkIf (cfg.secretsKeyFile != null) {
      secrets-key = cfg.secretsKeyFile;
    };
    users.groups.cast = { };
    users.users.cast = { isSystemUser = true; group = "cast"; home = state; };
    environment.systemPackages = [ cfg.package castAdminWrapper ];
    nix.settings = {
      trusted-users = [ "cast" ];
      max-jobs = lib.mkForce 0;
      builders = lib.mkForce "@${state}/machines";
      builders-use-substitutes = true;
      extra-substituters = cfg.settings.build.extra-substituters or [ ];
      experimental-features = [ "nix-command" "flakes" ];
    };
    systemd.tmpfiles.rules = [
      "d ${state} 0750 cast cast -"
      "f ${state}/machines 0640 cast cast -"
      "d ${roots} 0750 cast cast -"
    ];
    services.postgresql = lib.mkIf localPostgres {
      enable = true;
      ensureDatabases = [ "cast" ];
      ensureUsers = [ { name = "cast"; ensureDBOwnership = true; } ];
    };
    systemd.services.nix-daemon.environment.NIX_SSHOPTS = lib.mkDefault "-F /dev/null -oBatchMode=yes -oStrictHostKeyChecking=yes -oIdentitiesOnly=yes";
    systemd.services.cast = {
      wantedBy = [ "multi-user.target" ];
      wants = [ "network-online.target" ];
      after = [ "network-online.target" "nix-daemon.socket" ] ++ lib.optional localPostgres "postgresql.target";
      requires = lib.optional localPostgres "postgresql.target";
      path = with pkgs; [ nix nix-eval-jobs bubblewrap git openssh zstd bash ];
      environment = {
        HOME = state;
        CAST_LOG_FORMAT = cfg.logFormat;
      };
      serviceConfig = {
        User = "cast";
        Group = "cast";
        DynamicUser = false;
        StateDirectory = "cast";
        StateDirectoryMode = "0750";
        RuntimeDirectory = "cast";
        RuntimeDirectoryMode = "0700";
        WorkingDirectory = state;
        ExecStart = "${cfg.package}/bin/cast serve -f ${configFile} --mode ${cfg.mode}";
        ExecStartPost = health;
        LoadCredential = lib.mapAttrsToList (name: path: "${name}:${path}") cfg.credentials;
        EnvironmentFile = lib.mkIf (cfg.environmentFile != null) cfg.environmentFile;
        Restart = "on-failure";
        RestartSec = 5;
        ProtectSystem = "strict";
        ProtectHome = true;
        ReadWritePaths = [ state roots ];
        NoNewPrivileges = true;
        PrivateTmp = true;
        PrivateDevices = true;
        CapabilityBoundingSet = "";
        UMask = "0077";
        Delegate = "memory";
        MemoryMax = cfg.memoryMax;
        MemoryHigh = lib.mkIf (cfg.memoryHigh != null) cfg.memoryHigh;
        TasksMax = cfg.tasksMax;
        ProtectKernelModules = true;
        ProtectClock = true;
        LockPersonality = true;
        RestrictRealtime = true;
        RestrictSUIDSGID = true;
        SystemCallArchitectures = "native";
        SystemCallFilter = [ "@system-service" "@mount" "unshare" "setns" "sethostname" ];
        SystemCallErrorNumber = "EPERM";
        RestrictAddressFamilies = [ "AF_UNIX" "AF_INET" "AF_INET6" "AF_NETLINK" ];
        TimeoutStopSec = graceSeconds + 30;
      };
    };
  };
}
