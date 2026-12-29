{
  description = "CLI for searching, managing, and bulk-operating on emails via IMAP";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixpkgs-unstable";
    flake-utils.url = "github:numtide/flake-utils";
  };

  outputs = { self, nixpkgs, flake-utils }:
    flake-utils.lib.eachDefaultSystem (system:
      let
        pkgs = nixpkgs.legacyPackages.${system};
        fs = pkgs.lib.fileset;
        src = fs.toSource {
          root = ./.;
          fileset = fs.difference
            (fs.fromSource (pkgs.lib.cleanSource ./.))
            (fs.unions (map fs.maybeMissing [
              ./target
              ./static
              ./docs
              ./review.md
            ]));
        };
      in
      {
        packages.default = pkgs.rustPlatform.buildRustPackage {
          pname = "slashmail";
          version = "0.10.0";
          inherit src;
          cargoLock.lockFile = ./Cargo.lock;
          nativeBuildInputs = [ pkgs.pkg-config ];
          buildInputs = [ pkgs.openssl ]
            ++ pkgs.lib.optional pkgs.stdenv.hostPlatform.isDarwin pkgs.apple-sdk;
          meta = {
            description = "CLI for searching, managing, and bulk-operating on emails via IMAP";
            homepage = "https://github.com/mwmdev/slashmail";
            license = with pkgs.lib.licenses; [ mit asl20 ];
            mainProgram = "slashmail";
          };
        };

        devShells.default = pkgs.mkShell {
          buildInputs = with pkgs; [
            rustc
            cargo
            clippy
            rustfmt
            pkg-config
            openssl
            cargo-deny
          ];
        };
      }
    );
}
