# NixOS module; tests/vm/test starts its unit in a VM (by hand, not at boot). Usage: imports = [ ./flipscan/docs/flipscan.nix ];
{ pkgs, lib, ... }:
let
  flipscan = pkgs.rustPlatform.buildRustPackage {
    pname = "flipscan";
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
  # For `flipscan watch` and `flipscan status`.
  environment.systemPackages = [ flipscan ];

  systemd.services.flipscan = {
    description = "Background RAM bit-flip scanner";
    wantedBy = [ "multi-user.target" ];
    serviceConfig = {
      ExecStart = "${flipscan}/bin/flipscan";
      Restart = "on-failure";
      # flipscan exits with 1 when something that waiting won't fix keeps it from starting, with
      # 2 for bad arguments, and with 75 after a failure that may go away by itself (its log
      # says why).
      RestartPreventExitStatus = "1 2";
      RestartSec = "5min";
      # When stopped, flipscan may still have to finish putting a block back in its zone: up to
      # three changes of the block's state, each of which it gives 60 s.
      TimeoutStopSec = "4min";
      # Gives flipscan /var/lib/flipscan, to keep the current pass's progress across restarts.
      StateDirectory = "flipscan";
    };
  };
}
