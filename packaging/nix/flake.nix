{
  description = "Bifrost — share one keyboard, mouse and clipboard across a trusted LAN";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";
    flake-utils.url = "github:numtide/flake-utils";
  };

  outputs = { self, nixpkgs, flake-utils }:
    flake-utils.lib.eachDefaultSystem (system:
      let
        pkgs = import nixpkgs { inherit system; };
        # PLACEHOLDER — `srcHash` is the SRI hash of the `v0.6.1` source archive, which does not
        # exist until that tag is published; it must never be guessed. `default.nix` refuses to
        # evaluate while this is the all-zero placeholder, so `nix build` fails immediately and
        # prints what to do instead of producing a wrong artifact.
        #
        # To obtain the real value: run `nix build` and copy the hash it prints in its mismatch
        # error ("got: sha256-…"), or run
        #   nix-prefetch-url --unpack https://github.com/ynnmuraii/bifrost/archive/refs/tags/v0.6.1.tar.gz
        # Update it together with `version`.
        bifrost = pkgs.callPackage ./default.nix {
          version = "0.6.1";
          srcHash = "sha256-AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=";
        };
      in
      {
        packages = {
          default = bifrost;
          inherit bifrost;
        };
        apps.default = {
          type = "app";
          program = "${bifrost}/bin/bifrost";
        };
        devShells.default = pkgs.mkShell {
          buildInputs = [ pkgs.cargo pkgs.rustc pkgs.cmake pkgs.pkg-config ];
        };
      });
}
