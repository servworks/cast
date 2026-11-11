{ config, lib, pkgs, ... }:
let
  cfg = config.services.muros-worker;
  session = import ./worker-session.nix { inherit pkgs; inherit (cfg) cores maxJobs; };
in {
  options.services.muros-worker = {
    enable = lib.mkEnableOption "the restricted Muros SSH worker session";
    acknowledgeTrustedAccess = lib.mkEnableOption "root-equivalent Nix trusted-user access for the dedicated account";
    user = lib.mkOption { type = lib.types.str; default = "muros-worker"; description = "Dedicated SSH worker account."; };
    authorizedKeys = lib.mkOption { type = lib.types.listOf lib.types.str; default = []; description = "Explicitly authorized controller public keys."; };
    cores = lib.mkOption { type = lib.types.ints.between 1 1024; default = 1; description = "Compiler core hint per worker build session, not a CPU quota."; };
    maxJobs = lib.mkOption { type = lib.types.ints.between 1 1024; default = 1; description = "Nix build concurrency per worker session."; };
    emulatedSystems = lib.mkOption { type = lib.types.listOf lib.types.str; default = []; description = "Explicitly approved Linux binfmt platforms; empty installs no emulation."; };
  };
  config = lib.mkIf cfg.enable {
    assertions = [
      { assertion = cfg.acknowledgeTrustedAccess; message = "Muros worker access is root-equivalent Nix trust; explicitly acknowledge it or use a dedicated builder VM."; }
      { assertion = cfg.authorizedKeys != []; message = "Muros workers require explicit controller public keys."; }
      { assertion = cfg.user != "root" && builtins.match "[a-z_][a-z0-9_-]*" cfg.user != null; message = "Muros requires a dedicated non-root Unix account name."; }
      { assertion = cfg.user != "nix-ssh" || !config.nix.sshServe.enable; message = "Disable nix.sshServe before reusing nix-ssh for the fixed Muros worker session, or choose a dedicated user."; }
    ];
    users.groups.${cfg.user} = {};
    users.users.${cfg.user} = {
      isSystemUser = true;
      group = cfg.user;
      shell = pkgs.bashInteractive;
      openssh.authorizedKeys.keys = cfg.authorizedKeys;
    };
    nix.settings.trusted-users = [ cfg.user ];
    services.openssh.enable = true;
    services.openssh.extraConfig = ''
      Match User ${cfg.user}
        AllowAgentForwarding no
        AllowTcpForwarding no
        AllowStreamLocalForwarding no
        PermitTTY no
        PermitTunnel no
        X11Forwarding no
        ForceCommand ${session}/bin/muros-worker-session
      Match All
    '';
    boot.binfmt.emulatedSystems = cfg.emulatedSystems;
  };
}
