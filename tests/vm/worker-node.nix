{ keys, cores ? 1, maxJobs ? 2 }:
{
  imports = [ ../../nixos/worker.nix ];
  services.muros-worker = {
    enable = true;
    acknowledgeTrustedAccess = true;
    user = "nix-ssh";
    authorizedKeys = [ keys.snakeOilPublicKey ];
    inherit cores maxJobs;
  };
}
