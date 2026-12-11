{
  description = "pg-zfsd: PostgreSQL instances from ZFS clones of template databases";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";
    # Provides the exact toolchain pinned in rust-toolchain.toml, which nixpkgs may not have.
    rust-overlay = {
      url = "github:oxalica/rust-overlay";
      inputs.nixpkgs.follows = "nixpkgs";
    };
  };

  outputs = { self, nixpkgs, rust-overlay }:
    let
      systems = [ "x86_64-linux" "aarch64-linux" ];
      forAllSystems = f: nixpkgs.lib.genAttrs systems (system:
        f (import nixpkgs {
          inherit system;
          overlays = [ rust-overlay.overlays.default ];
        }));

      toolchainFor = pkgs: pkgs.rust-bin.fromRustupToolchainFile ./rust-toolchain.toml;

      cargoToml = builtins.fromTOML (builtins.readFile ./Cargo.toml);

      pgzfsdFor = pkgs:
        let
          toolchain = toolchainFor pkgs;
          rustPlatform = pkgs.makeRustPlatform { cargo = toolchain; rustc = toolchain; };
        in
        rustPlatform.buildRustPackage {
          pname = "pg-zfsd";
          version = cargoToml.workspace.package.version;

          src = pkgs.lib.fileset.toSource {
            root = ./.;
            fileset = pkgs.lib.fileset.unions [
              ./Cargo.toml
              ./Cargo.lock
              ./crates
              ./packaging
            ];
          };

          cargoLock.lockFile = ./Cargo.lock;

          # nixpkgs' Rust build links rusqlite against the system SQLite instead of the bundled one.
          nativeBuildInputs = [ pkgs.pkg-config ];
          buildInputs = [ pkgs.sqlite ];

          # Unit tests and the FakeZfs contract suite; the e2e feature needs root and PostgreSQL.
          doCheck = true;

          postInstall = ''
            install -Dm0644 ${./packaging/pgzfsd.sysusers} $out/lib/sysusers.d/pgzfsd.conf
            install -Dm0644 ${./packaging/config.example.toml} $out/share/doc/pg-zfsd/config.example.toml
            install -Dm0644 ${./packaging/pgzfsd.service} $out/share/doc/pg-zfsd/pgzfsd.service
            install -Dm0644 ${./LICENSE} $out/share/doc/pg-zfsd/LICENSE
          '';

          meta = {
            description = "Single-host daemon that provisions PostgreSQL instances from ZFS clones of template databases";
            homepage = "https://github.com/lollotec/pg-zfsd";
            platforms = pkgs.lib.platforms.linux;
            mainProgram = "pgzfs";
            license = pkgs.lib.licenses.mit;
          };
        };
    in
    {
      packages = forAllSystems (pkgs: rec {
        pg-zfsd = pgzfsdFor pkgs;
        default = pg-zfsd;
      });

      overlays.default = final: prev: {
        pg-zfsd = self.packages.${final.stdenv.hostPlatform.system}.pg-zfsd;
      };

      devShells = forAllSystems (pkgs: {
        default = pkgs.mkShell {
          packages = [
            (toolchainFor pkgs)
            pkgs.postgresql_18
            pkgs.gh
          ];
          # The e2e tests look for PostgreSQL binaries here (see README).
          shellHook = ''
            export PGZFSD_TEST_PG_BIN=${pkgs.postgresql_18}/bin
          '';
        };
      });

      formatter = forAllSystems (pkgs: pkgs.nixfmt-rfc-style);
    };
}
