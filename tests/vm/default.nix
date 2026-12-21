# The NixOS VM that tests/vm/vm runs, with root over ssh:
#
#     nix-build tests/vm --argstr linux /absolute/path/of/linux
#
# gives a directory with `run` (the VM's qemu-vm.nix start script),
# `client_key` (ssh's key for root) and `host_key.pub` (the VM's sshd's
# public key).
#
# The VM runs a kernel that has the ramclaim driver, which dimmscrub needs: commit
# `linuxRev` of branch `prime` of github.com/ludios/linux, taken from the clone of
# that repository at `linux` (tests/vm/vm passes it).  Building that kernel takes
# about half an hour, once for each `linuxRev`.  Move `linuxRev` to the tip of
# `prime` when the driver changes, and when `prime` has been rebased and no
# longer has the commit.  The clone must have the commit: fetch `prime` first.
{ nixpkgs ? <nixpkgs>
, linux
, linuxRev ? "8c14f5ad2edd9fa856902adcb821babf24c421c9"
}:

let
  pkgs = import nixpkgs { };

  linuxSrc = builtins.fetchGit {
    url = "file://${linux}";
    ref = "prime";
    rev = linuxRev;
    # Without the branch's history, which is all of Linux's.
    shallow = true;
  };
  # "VERSION = 6" and so on, at the top of the kernel's Makefile.
  makefileNumber = name:
    builtins.head (builtins.match ".*\n${name} = ([0-9]+)\n.*" (builtins.readFile "${linuxSrc}/Makefile"));
  linuxVersion = pkgs.lib.concatMapStringsSep "." makefileNumber [ "VERSION" "PATCHLEVEL" "SUBLEVEL" ];
  kernel = pkgs.linux_6_18.override {
    # The branch has the fork's own patches, which some states of our nixpkgs still apply to the
    # 6.18 kernel; these two are NixOS's.
    kernelPatches = [ pkgs.kernelPatches.bridge_stp_helper pkgs.kernelPatches.request_key_helper ];
    argsOverride = {
      src = linuxSrc;
      version = linuxVersion;
      modDirVersion = linuxVersion;
    };
    structuredExtraConfig.RAMCLAIM = pkgs.lib.kernel.module;
  };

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

    boot.kernelPackages = pkgs.linuxPackagesFor kernel;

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
    # The unit loads the driver when it starts; a dimmscrub run by hand needs
    # the driver too.
    boot.kernelModules = [ "ramclaim" ];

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
