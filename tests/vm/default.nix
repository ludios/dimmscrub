# The NixOS VM that tests/vm/vm runs, with root over ssh:
#
#     nix-build tests/vm
#
# gives a directory with `run` (the VM's qemu-vm.nix start script),
# `client_key` (ssh's key for root) and `host_key.pub` (the VM's sshd's
# public key).
{ nixpkgs ? <nixpkgs> }:

let
  pkgs = import nixpkgs { };

  # Well-known keys that nixpkgs ships for VM tests (the Ed25519 ones are
  # from OpenSSH's fuzz tests).  Anyone on this machine who can connect to the
  # VM's ssh port can use them.
  #
  # Paths here are joined with `+`, because "${nixpkgs}" would copy all of
  # nixpkgs into the store.
  sshKeys = import (nixpkgs + "/nixos/tests/ssh-keys.nix") pkgs;

  machine = { lib, modulesPath, pkgs, ... }: {
    imports = [
      (modulesPath + "/virtualisation/qemu-vm.nix")
      (modulesPath + "/profiles/minimal.nix")
      ../../docs/dimmscrub.nix
    ];

    system.stateVersion = "26.05";
    networking.hostName = "dimmscrub-vm";

    virtualisation = {
      # Several memory blocks in each of DMA32 and Normal (see max-ram-below-4g).
      memorySize = 3072;
      cores = 2;
      # A root on tmpfs: every boot starts clean.
      diskImage = null;
      graphics = false;
      # Guest RAM in a memfd that `tests/vm/vm flip` can write to, as a failing cell would
      # (virtiofs needs this too).
      qemu.enableSharedMemory = true;
      # Guest RAM below guest physical 2 GiB is at the same offset in the memfd,
      # and the rest of the memfd is at guest physical 4 GiB and up (the PC's
      # firmware and devices have holes in the first range).  `tests/vm/vm flip`
      # relies on this.
      qemu.options = [ "-machine max-ram-below-4g=2G" ];
      # This repository (which tests/vm/vm passes), read-only, so that the VM
      # can run what cargo builds, and the helpers in tests/vm.
      sharedDirectories.dimmscrub = {
        source = ''"''${DIMMSCRUB_REPO:?}"'';
        target = "/dimmscrub";
      };
    };

    # Installed by the module, but started only by tests, so that it doesn't
    # hold a claim while someone runs dimmscrub by hand.
    systemd.services.dimmscrub.wantedBy = lib.mkForce [ ];

    services.openssh = {
      enable = true;
      settings = {
        PasswordAuthentication = false;
        KbdInteractiveAuthentication = false;
      };
      hostKeys = [ { type = "ed25519"; path = "/etc/ssh/ssh_host_ed25519_key"; } ];
    };
    environment.etc."ssh/ssh_host_ed25519_key" = {
      source = sshKeys.snakeOilEd25519PrivateKey;
      mode = "0600";
    };
    users.users.root.openssh.authorizedKeys.keys = [ sshKeys.snakeOilEd25519PublicKey ];

    # For the helpers in tests/vm, and for reading /proc/PID/pagemap by hand.
    environment.systemPackages = [ pkgs.python3 ];

    networking.firewall.enable = false;
    services.timesyncd.enable = false;
    nix.settings.substituters = lib.mkForce [ ];
  };

  vm = (import (nixpkgs + "/nixos/lib/eval-config.nix") {
    system = pkgs.stdenv.hostPlatform.system;
    modules = [ machine ];
  }).config.system.build.vm;
in
pkgs.runCommand "dimmscrub-test-vm" { } ''
  mkdir $out
  ln -s ${vm}/bin/run-dimmscrub-vm-vm $out/run
  ln -s ${sshKeys.snakeOilEd25519PrivateKey} $out/client_key
  echo ${pkgs.lib.escapeShellArg sshKeys.snakeOilEd25519PublicKey} > $out/host_key.pub
''
