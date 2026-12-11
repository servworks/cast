self: { config, lib, pkgs, ... }:
let
  cfg = config.services.cast-forge;
  format = pkgs.formats.toml { };
  configFile = format.generate "cast-forge.toml" cfg.settings;
in {
  options.services.cast-forge = {
    enable = lib.mkEnableOption "cast-forge, the Gitea and GitHub integration for cast";
    package = lib.mkOption {
      type = lib.types.package;
      default = self.packages.${pkgs.stdenv.hostPlatform.system}.cast;
      description = "Package containing cast-forge.";
    };
    settings = lib.mkOption {
      type = format.type;
      default = { };
      description = "cast-forge TOML settings. Secrets are file references, usually under /run/credentials/cast-forge.service/.";
    };
    credentials = lib.mkOption {
      type = lib.types.attrsOf lib.types.str;
      default = { };
      description = "Credential names mapped to runtime source files for LoadCredential.";
    };
  };
  config = lib.mkIf cfg.enable {
    assertions = [
      {
        assertion = lib.all (path: lib.hasPrefix "/" path && !lib.hasPrefix "/nix/store/" path) (builtins.attrValues cfg.credentials);
        message = "cast-forge credential source files must be absolute runtime paths outside the Nix store.";
      }
    ];
    services.cast-forge.settings.state-directory = lib.mkDefault "/var/lib/cast-forge";
    systemd.services.cast-forge = {
      description = "cast-forge integration";
      wantedBy = [ "multi-user.target" ];
      after = [ "network-online.target" ];
      wants = [ "network-online.target" ];
      serviceConfig = {
        ExecStart = "${cfg.package}/bin/cast forge --config ${configFile}";
        DynamicUser = true;
        StateDirectory = "cast-forge";
        LoadCredential = lib.mapAttrsToList (name: path: "${name}:${path}") cfg.credentials;
        Restart = "always";
        RestartSec = 2;
        NoNewPrivileges = true;
        PrivateTmp = true;
        PrivateDevices = true;
        ProtectSystem = "strict";
        ProtectHome = true;
        ProtectControlGroups = true;
        ProtectKernelModules = true;
        ProtectKernelTunables = true;
        ProtectKernelLogs = true;
        ProtectClock = true;
        RestrictAddressFamilies = [ "AF_INET" "AF_INET6" "AF_UNIX" ];
        RestrictNamespaces = true;
        RestrictRealtime = true;
        RestrictSUIDSGID = true;
        LockPersonality = true;
        MemoryDenyWriteExecute = true;
        SystemCallArchitectures = "native";
        SystemCallFilter = [ "@system-service" ];
        CapabilityBoundingSet = "";
        UMask = "0077";
        MemoryMax = "1G";
        TasksMax = 256;
      };
    };
  };
}
