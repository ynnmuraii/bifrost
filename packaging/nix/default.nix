{ lib
, rustPlatform
, fetchFromGitHub
, cmake
, pkg-config
, version ? "0.6.1"
, srcHash
}:

# `srcHash` must be the SRI hash of the `v${version}` source archive, and it cannot be known
# before that tag exists — so a placeholder must fail loudly instead of building a wrong
# artifact. A well-formed all-zero `sha256-…=` string is still a *wrong* hash: `fetchFromGitHub`
# would download the archive and then refuse it with a hash mismatch, which is loud but late and
# reads like an upstream problem. Refusing at evaluation time says exactly what to do.
#
# To obtain the real value, run `nix build` once: the failure prints the expected hash for the
# downloaded archive ("got: sha256-…"), and that string is what goes into `flake.nix`'s
# `srcHash` together with `version`. `nix-prefetch-url --unpack
# https://github.com/ynnmuraii/bifrost/archive/refs/tags/v${version}.tar.gz` prints the same
# value. No hash is recorded in this repository: there is no file that could state it truthfully
# before the tag is published.
assert srcHash != "sha256-AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=" || throw ''
  packaging/nix: srcHash is still the placeholder.
  Set it in packaging/nix/flake.nix to the SRI hash of the v${version} source archive:
    nix build            # prints the expected hash in its mismatch error
    nix-prefetch-url --unpack https://github.com/ynnmuraii/bifrost/archive/refs/tags/v${version}.tar.gz
'';

rustPlatform.buildRustPackage rec {
  pname = "bifrost";
  inherit version;

  # A flake in a subdirectory cannot read the repository root, so the tree is pinned to the
  # release tag. `srcHash` is the SRI hash of that tag's source archive; see the assertion
  # above for how to obtain it.
  src = fetchFromGitHub {
    owner = "ynnmuraii";
    repo = "bifrost";
    rev = "v${version}";
    hash = srcHash;
  };

  # `Cargo.lock` is tracked, so the fixed output hash comes from the pinned lock file instead of
  # a vendor directory. A lock-file change shows up as a build failure, never as a silent drift.
  cargoLock.lockFile = "${src}/Cargo.lock";

  nativeBuildInputs = [ cmake pkg-config ];

  # The default `audio` feature builds vendored Opus through `opusic-sys`, whose only build
  # dependency is CMake; system libopus is not needed. Build with `--no-default-features` to
  # drop both audio and CMake.
  buildFeatures = [ "audio" ];

  # X11, GL, Wayland and PipeWire are loaded at runtime with dlopen: no build-time linkage, no
  # -dev packages, and an absent library degrades honestly instead of failing to start. glibc
  # is the only hard runtime dependency of the release build.
  buildInputs = [ ];

  # The store path is immutable and this derivation owns the executable, so the in-app updater
  # must never try to replace it. The marker is what tells it so; it is named after the binary
  # so a shared directory cannot make another package's file look package-managed.
  postInstall = ''
    printf 'nix\n' > $out/bin/bifrost.package-managed
    chmod 0644 $out/bin/bifrost.package-managed
    install -Dm644 packaging/bifrost.desktop $out/share/applications/bifrost.desktop
    install -Dm644 packaging/bifrost.svg $out/share/icons/hicolor/scalable/apps/bifrost.svg
    for size in 16 20 24 32 40 48 64 256; do
      install -Dm644 apps/bifrost/assets/icon-''${size}.png \
        $out/share/icons/hicolor/''${size}x''${size}/apps/bifrost.png
    done
    install -Dm644 packaging/README_RU.txt $out/share/doc/bifrost/README_RU.txt
    install -Dm644 licenses/THIRD_PARTY_NOTICES.md $out/share/doc/bifrost/THIRD_PARTY_NOTICES.md
    install -Dm644 crates/config/examples-data/config.example.toml \
      $out/share/doc/bifrost/config.example.toml
  '';

  meta = with lib; {
    description = "Share one keyboard, mouse and clipboard across a trusted LAN";
    homepage = "https://github.com/ynnmuraii/bifrost";
    license = licenses.mit;
    platforms = [ "x86_64-linux" ];
    mainProgram = "bifrost";
  };
}
