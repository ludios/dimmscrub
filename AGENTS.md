<!-- clank-right
languages = ["rust", "nix"]
-->

# Project map

flipscan is a background scanner that tests the physical RAM of a running Linux machine without ECC for bits that don't hold their value. README.md explains how it reaches RAM that it doesn't own, and is the user's documentation.

- `src/main.rs`: all of the program, with its unit tests at the end.
- `docs/flipscan.service`: the systemd unit that README.md tells users to install.
- `docs/flipscan.nix`: a NixOS module that builds the package and runs it as a service.

When changing the flags or the requirements, update README.md, and also `docs/flipscan.service` and `docs/flipscan.nix` if they are affected.

The code isn't formatted by rustfmt (some lines are longer than 100 columns); don't run `cargo fmt`, which would rewrite much of the file.

Running the program for real requires root and takes memory blocks offline on this machine, so ask the user first. `--no-claim --passes 1 --hold 1` is the least disruptive real run.

# Before committing

At the workspace root:

	cargo clippy
	cargo test

If you changed `docs/flipscan.nix`, `Cargo.toml`, or `Cargo.lock`, also build the module's package:

	nix-build --no-out-link -E 'let pkgs = import <nixpkgs> {}; m = import ./docs/flipscan.nix { inherit pkgs; lib = pkgs.lib; }; in pkgs.runCommand "flipscan-check" {} "${m.systemd.services.flipscan.serviceConfig.ExecStart} --help > $out 2>&1 || true"'
