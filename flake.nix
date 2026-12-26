{
  description = "Postrust – PostgREST-compatible REST and GraphQL API server";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixpkgs-unstable";
    flake-utils.url = "github:numtide/flake-utils";
  };

  outputs =
    {
      self,
      nixpkgs,
      flake-utils,
    }:
    flake-utils.lib.eachSystem [ "x86_64-linux" ] (
      system:
      let
        pkgs = nixpkgs.legacyPackages.${system};

        # Build the postrust-server binary with the same feature selection as Dockerfile.alpine
        # (`-p postrust-server --features admin-ui`).
        #
        # Note: nixpkgs builds against the host libc (glibc on Linux) rather than musl,
        # so musl-specific cfg branches (such as mimalloc in crates/postrust-server/Cargo.toml)
        # are not enabled here.
        postrust = pkgs.rustPlatform.buildRustPackage {
          pname = "postrust";
          version = (fromTOML (builtins.readFile ./Cargo.toml)).workspace.package.version;

          src = pkgs.lib.fileset.toSource {
            root = ./.;
            fileset = pkgs.lib.fileset.unions [
              ./Cargo.toml
              ./Cargo.lock
              ./crates
              ./vendor
            ];
          };

          # Uses the Cargo.lock in the repo directly; no separate hash needed.
          cargoLock = {
            lockFile = ./Cargo.lock;
          };

          # Build only the server binary, with the same feature set as Dockerfile.alpine.
          cargoBuildFlags = [
            "--package"
            "postrust-server"
            "--features"
            "admin-ui"
          ];

          # Integration tests require a live PostgreSQL instance (DATABASE_URL);
          # unit tests run via `checks.default` (`nix flake check`).
          doCheck = false;

          nativeBuildInputs = with pkgs; [
            cmake # required by aws-lc-sys
            perl # required by aws-lc-sys
            pkg-config
            rustPlatform.bindgenHook
          ];

          meta = with pkgs.lib; {
            description = "PostgREST-compatible REST and GraphQL API server for PostgreSQL";
            homepage = "https://postrust.org/";
            license = licenses.mit;
            maintainers = [ ];
            mainProgram = "postrust";
          };
        };
      in
      {
        packages = {
          inherit postrust;
          default = postrust;
        };

        checks = {
          default = postrust.overrideAttrs (_: {
            doCheck = true;
            preCheck = ''
              unset AWS_LC_SYS_USE_SYSTEM
            '';
          });
        };

        # `nix run` support
        apps.default =
          (flake-utils.lib.mkApp {
            drv = postrust;
            name = "postrust";
          })
          // {
            meta = postrust.meta;
          };

        # Development shell (rustc and cargo are provided via inputsFrom)
        devShells.default = pkgs.mkShell {
          inputsFrom = [ postrust ];
          buildInputs = with pkgs; [
            clippy
            rustfmt
            rust-analyzer
            postgresql
          ];
        };
      }
    );
}
