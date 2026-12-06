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
    meta.license = lib.licenses.cc0;
  };
in
{
  # For `dimmscrub watch` and `dimmscrub status`.
  environment.systemPackages = [ dimmscrub ];

  systemd.services.dimmscrub = {
    description = "Background RAM bit-flip scanner";
    wantedBy = [ "multi-user.target" ];
    # dimmscrub claims RAM through /dev/ramclaim. The kernel must have the driver
    # (github.com/ludios/linux has it); the unit only loads it, before each start. On a kernel
    # without the driver, modprobe fails quietly, and dimmscrub exits at start.
    wants = [ "modprobe@ramclaim.service" ];
    after = [ "modprobe@ramclaim.service" ];
    serviceConfig = {
      ExecStart = "${dimmscrub}/bin/dimmscrub";
      Restart = "on-failure";
      # dimmscrub exits with 1 when a check at start fails, with 2 for bad arguments, and with 75
      # after any other failure, which a later start may get past (its log says why).
      RestartPreventExitStatus = "1 2";
      RestartSec = "5min";
      # Gives dimmscrub /var/lib/dimmscrub, to keep the current pass's progress, and a record of
      # each of the last passes, across restarts.
      StateDirectory = "dimmscrub";
    };
  };
}
