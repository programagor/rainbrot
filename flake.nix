{
  description = "Quaternion burning ship nebulabrot renderer";
  inputs.nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";
  outputs = { self, nixpkgs }:
    let
      systems = [ "x86_64-linux" "aarch64-linux" "aarch64-darwin" ];
      # Loaded when a program starts: Vulkan for rendering, the rest for windows
      libraries = pkgs: pkgs.lib.makeLibraryPath (with pkgs; [
        vulkan-loader libGL libxkbcommon wayland
        libx11 libxcursor libxi libxrandr libxcb
      ]);
      each = f: nixpkgs.lib.genAttrs systems (s: f nixpkgs.legacyPackages.${s});
    in {
      packages = each (pkgs: {
        default = pkgs.rustPlatform.buildRustPackage {
          pname = "rainbrot";
          version = "0.1.0";
          src = self;
          cargoLock.lockFile = ./Cargo.lock;
          cargoBuildFlags = [ "--workspace" ];
          nativeBuildInputs = [ pkgs.makeWrapper pkgs.pkg-config ];
          buildInputs = [ pkgs.zstd ];
          nativeCheckInputs = [ pkgs.ffmpeg ];
          postInstall = pkgs.lib.optionalString pkgs.stdenv.isLinux ''
            for program in $out/bin/*; do
              wrapProgram $program --prefix LD_LIBRARY_PATH : ${libraries pkgs}
            done
          '';
          meta.mainProgram = "rainbrot";
        };
      });
      devShells = each (pkgs: {
        default = pkgs.mkShell {
          packages = with pkgs; [ cargo rustc rustfmt clippy rust-analyzer ffmpeg ];
          LD_LIBRARY_PATH = pkgs.lib.optionalString pkgs.stdenv.isLinux (libraries pkgs);
        };
      });
    };
}
