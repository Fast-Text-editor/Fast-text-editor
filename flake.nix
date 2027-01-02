{
  description = "Fast Text — lightweight multi-frontend text editor (prebuilt release binaries)";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixpkgs-unstable";
  };

  outputs = { self, nixpkgs }:
    let
      version = "0.9.7";

      systems = [
        "x86_64-linux"
        "aarch64-linux"
        "x86_64-darwin"
        "aarch64-darwin"
      ];
      forAllSystems = nixpkgs.lib.genAttrs systems;

      # Target triple and SHA256 of the release tarball for every supported
      # system. Refreshed together with the other packaging manifests by
      # scripts/update-packages.sh when a new version is tagged.
      releaseInfo = {
        "x86_64-linux" = {
          target = "x86_64-unknown-linux-gnu";
          sha256 = "9afc269ddf7195713e9217c6e106ae1a2552633bb4eaa4d11a67a56fdfc649c8";
        };
        "aarch64-linux" = {
          target = "aarch64-unknown-linux-gnu";
          sha256 = "4daa61414d64eaadfa3a83a291e05e6653411a1f7284ce06fa1a48bcc6da38e2";
        };
        "x86_64-darwin" = {
          target = "x86_64-apple-darwin";
          sha256 = "e8eb02e756bb10431df7524a666a660eeb92f56b4175301bacb835ddab2a1f4c";
        };
        "aarch64-darwin" = {
          target = "aarch64-apple-darwin";
          sha256 = "00dc605d66697027b587f8c7c73d5effb2f47ccafc9da5a7d73bfa0dfac049c6";
        };
      };

      # Shared libraries the prebuilt GUI binary needs on Linux. The binaries
      # only link glibc/libgcc (autoPatchelfHook handles those); the GUI
      # (egui/eframe/winit) *dlopens* libxkbcommon, wayland, GL/EGL and the
      # X11 libs at runtime, so they must be on LD_LIBRARY_PATH — hence the
      # wrapProgram below. Darwin binaries link the system frameworks only.
      linuxRuntimeDeps = pkgs: with pkgs; [
        libGL
        libxkbcommon
        wayland
        xorg.libX11
        xorg.libXi
        xorg.libXcursor
        xorg.libXrandr
        xorg.libXinerama
        stdenv.cc.cc.lib
      ];
    in
    {
      packages = forAllSystems (system:
        let
          pkgs = nixpkgs.legacyPackages.${system};
          info = releaseInfo.${system};
          isLinux = pkgs.stdenv.hostPlatform.isLinux;
          fast-text = pkgs.stdenv.mkDerivation {
            pname = "fast-text";
            inherit version;

            src = pkgs.fetchurl {
              url = "https://github.com/Fast-Text-editor/Fast-text-editor/releases/download/v${version}/fast-text-${info.target}.tar.gz";
              inherit (info) sha256;
            };

            # The tarball unpacks into a single fast-text-<target>/ directory.
            sourceRoot = "fast-text-${info.target}";

            nativeBuildInputs = pkgs.lib.optionals isLinux (with pkgs; [ autoPatchelfHook makeWrapper ]);
            buildInputs = pkgs.lib.optionals isLinux (linuxRuntimeDeps pkgs);

            # autoPatchelfHook runs after fixup; the tarball already contains
            # plain executables with no extra build step needed.
            dontBuild = true;

            installPhase = ''
              runHook preInstall
              install -Dm755 fast-text ft fast-text-gui textwrite tw -t "$out/bin"
              install -Dm644 LICENSE README.md -t "$out/share/doc/fast-text"
              runHook postInstall
            '';

            # The GUI dlopens its windowing/graphics libraries, which
            # autoPatchelfHook cannot see (they are not NEEDED entries), so
            # point LD_LIBRARY_PATH at them explicitly.
            postFixup = pkgs.lib.optionalString isLinux ''
              wrapProgram "$out/bin/fast-text-gui" \
                --set LD_LIBRARY_PATH "${pkgs.lib.makeLibraryPath (linuxRuntimeDeps pkgs)}"
            '';

            meta = {
              description = "Lightweight multi-frontend text editor with LSP, TextWrite scripting and VCS support";
              homepage = "https://github.com/Fast-Text-editor/Fast-text-editor";
              license = pkgs.lib.licenses.mit;
              mainProgram = "fast-text";
              platforms = systems;
            };
          };
        in
        {
          default = fast-text;
          inherit fast-text;
        });

      devShells = forAllSystems (system:
        let
          pkgs = nixpkgs.legacyPackages.${system};
          isLinux = pkgs.stdenv.hostPlatform.isLinux;
        in
        {
          default = pkgs.mkShell {
            packages = with pkgs; [
              cargo
              rustc
              rustfmt
              clippy
              pkg-config
            ];
            # GUI link/runtime dependencies (see linuxRuntimeDeps above).
            buildInputs = pkgs.lib.optionals isLinux (linuxRuntimeDeps pkgs);
          };
        });
    };
}
