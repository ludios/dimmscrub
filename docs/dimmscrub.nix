# NixOS module; tests/vm/test starts its unit in a VM (by hand, not at boot). Usage: imports = [ ./dimmscrub/docs/dimmscrub.nix ];
{ pkgs, lib, ... }:
let
  dimmscrub = pkgs.rustPlatform.buildRustPackage {
    pname = "dimmscrub";
    version = "0.1.0";
    src = lib.fileset.toSource {
      root = ../.;
      fileset = lib.fileset.unions [ ../src ../Cargo.toml ../Cargo.lock ];
    };
    cargoLock.lockFile = ../Cargo.lock;
    # The unit tests lock memory, which the build sandbox may refuse.
    doCheck = false;
    meta.license = lib.licenses.cc0;
  };
in
{
  # For `dimmscrub watch` and `dimmscrub status`.
  environment.systemPackages = [ dimmscrub ];

  systemd.services.dimmscrub = {
    description = "Background RAM bit-flip scanner";
    wantedBy = [ "multi-user.target" ];
    serviceConfig = {
      ExecStart = "${dimmscrub}/bin/dimmscrub";
      Restart = "on-failure";
      # dimmscrub exits with 1 when a check at start fails, with 2 for bad arguments, and with 75
      # after any other failure, which a later start may get past (its log says why).
      RestartPreventExitStatus = "1 2";
      RestartSec = "5min";
      # When stopped, dimmscrub may still have to finish putting a block back in its zone: up to
      # three changes of the block's state, each of which it gives 60 s.
      TimeoutStopSec = "4min";
      # Gives dimmscrub /var/lib/dimmscrub, to keep the current pass's progress across restarts.
      StateDirectory = "dimmscrub";
    };
  };
}
