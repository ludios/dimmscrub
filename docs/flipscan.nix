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
  systemd.services.flipscan = {
    description = "Background RAM bit-flip scanner";
    wantedBy = [ "multi-user.target" ];
    serviceConfig = {
      ExecStart = "${flipscan}/bin/flipscan";
      Restart = "on-failure";
      # flipscan exits with 1 when it gives up (its log says why), and with 2 for bad arguments.
      RestartPreventExitStatus = "1 2";
      RestartSec = "5min";
      # Gives flipscan /var/lib/flipscan, to keep the current pass's progress across restarts.
      StateDirectory = "flipscan";
    };
  };
}
