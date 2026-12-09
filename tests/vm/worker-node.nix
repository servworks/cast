{ keys, cores ? 1, maxJobs ? 2 }:
{
  imports = [ ../../nix/worker.nix ];
  services.cast-worker = {
    enable = true;
    acknowledgeTrustedAccess = true;
    user = "nix-ssh";
    authorizedKeys = [ keys.snakeOilPublicKey ];
    inherit cores maxJobs;
  };
}
