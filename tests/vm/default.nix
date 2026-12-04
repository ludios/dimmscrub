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

  # Test-only keys from RFC 9500, shipped with nixpkgs for use in VM tests.
  sshKeys = import "${nixpkgs}/nixos/tests/ssh-keys.nix" pkgs;

  machine = { lib, modulesPath, pkgs, ... }: {
    imports = [
      "${modulesPath}/virtualisation/qemu-vm.nix"
      "${modulesPath}/profiles/minimal.nix"
      ../../docs/flipscan.nix
    ];

    system.stateVersion = "26.05";
    networking.hostName = "flipscan-vm";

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
      # Guest physical [0, 2 GiB) is the memfd's first 2 GiB, and the rest of
      # the memfd starts at guest physical 4 GiB.  `tests/vm/vm flip` relies on this.
      qemu.options = [ "-machine max-ram-below-4g=2G" ];
      # This repository (which tests/vm/vm passes), read-only, so that the VM
      # can run what cargo builds, and the helpers in tests/vm.
      sharedDirectories.flipscan = {
        source = ''"''${FLIPSCAN_REPO:?}"'';
        target = "/flipscan";
      };
    };

    # Installed by the module, but started only by tests, so that it doesn't
    # hold a claim while someone runs flipscan by hand.
    systemd.services.flipscan.wantedBy = lib.mkForce [ ];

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

    # For tests/vm/pin.py, and for poking at /proc/PID/pagemap by hand.
    environment.systemPackages = [ pkgs.python3 ];

    networking.firewall.enable = false;
    services.timesyncd.enable = false;
    nix.settings.substituters = lib.mkForce [ ];
  };

  vm = (import "${nixpkgs}/nixos/lib/eval-config.nix" {
    system = pkgs.stdenv.hostPlatform.system;
    modules = [ machine ];
  }).config.system.build.vm;
in
pkgs.runCommand "flipscan-test-vm" { } ''
  mkdir $out
  ln -s ${vm}/bin/run-flipscan-vm-vm $out/run
  ln -s ${sshKeys.snakeOilEd25519PrivateKey} $out/client_key
  echo ${pkgs.lib.escapeShellArg sshKeys.snakeOilEd25519PublicKey} > $out/host_key.pub
''
