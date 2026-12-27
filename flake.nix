{
  description = "terabox-rs — native Rust client for TeraBox";

  inputs.nixpkgs.url = "github:NixOS/nixpkgs/nixpkgs-unstable";

  outputs =
    { self, nixpkgs }:
    let
      systems = [
        "x86_64-linux"
        "aarch64-linux"
        "x86_64-darwin"
        "aarch64-darwin"
      ];
      forAllSystems = f: nixpkgs.lib.genAttrs systems f;
      lib = nixpkgs.lib;
      version = (lib.importTOML ./Cargo.toml).workspace.package.version;
      # The desktop face dlopens its platform libraries (fontconfig for system fonts,
      # wayland/x11 for the window, vulkan for the renderer, dbus for the xdg-portal file picker);
      # the CLI needs none of them.
      guiLibs =
        pkgs:
        lib.optionals pkgs.stdenv.hostPlatform.isLinux (
          with pkgs;
          [
            dbus
            fontconfig
            libxkbcommon
            wayland
            vulkan-loader
            libx11
            libxcursor
            libxi
            libxrandr
            libglvnd
          ]
        );
    in
    {
      # The release binary: `nix build` drops it at ./result/bin/terabox, `nix run . -- <args>`
      # executes it straight from the store, `nix profile install .` puts it on PATH.
      packages = forAllSystems (
        system:
        let
          pkgs = nixpkgs.legacyPackages.${system};
          # Only what cargo builds: the repo root also holds local scratch dirs that must never
          # land in a store path — src = ./. would copy them all and rehash them on every change.
          workspaceSrc = lib.fileset.toSource {
            root = ./.;
            fileset = lib.fileset.unions [
              ./Cargo.toml
              ./Cargo.lock
              ./crates
              ./vendor
            ];
          };
        in
        {
          terabox = pkgs.rustPlatform.buildRustPackage {
            pname = "terabox";
            inherit version;
            src = workspaceSrc;
            cargoLock.lockFile = ./Cargo.lock;
            # The workspace also holds the GUI crate, which has system dependencies of its
            # own; the CLI package builds and tests only its own members.
            cargoBuildFlags = [
              "-p"
              "terabox"
            ];
            cargoTestFlags = [
              "-p"
              "terabox"
            ];
            # Nix runs build steps under a pseudoterminal, so `stdout().is_terminal()` — one half
            # of the render layer's colour gate — is true inside the sandbox, and the tests that
            # pin the piped (escape-free) output shape would see colour they must never emit.
            # NO_COLOR is the gate's other half: setting it makes the sandbox behave like the
            # pipe the tests were written against, and keeps doCheck on, so the release binary
            # is a binary whose whole suite passed under this exact toolchain.
            NO_COLOR = "1";
            # No native build inputs on any supported system: rustls keeps OpenSSL out of the
            # dependency graph, the keyring backends are pure-Rust (zbus) on Linux and native
            # frameworks on macOS, and the release profile's lto/strip are cargo's own.
            meta = {
              description = "Native TeraBox client: CLI, JSON, and MCP surface";
              homepage = "https://gitlab.com/terabox-rs/terabox-rs";
              license = with lib.licenses; [
                mit
                asl20
              ];
              mainProgram = "terabox";
            };
          };

          # The desktop face: same workspace, its own package, because the renderer needs
          # fontconfig at build time and the platform libraries wrapped in at runtime.
          terabox-ui = pkgs.rustPlatform.buildRustPackage {
            pname = "terabox-ui";
            inherit version;
            src = workspaceSrc;
            cargoLock.lockFile = ./Cargo.lock;
            cargoBuildFlags = [
              "-p"
              "terabox-ui"
            ];
            cargoTestFlags = [
              "-p"
              "terabox-ui"
            ];
            nativeBuildInputs = [
              pkgs.pkg-config
              pkgs.makeWrapper
              pkgs.python3
            ]
            ++ lib.optionals pkgs.stdenv.hostPlatform.isLinux [ pkgs.copyDesktopItems ];
            buildInputs = lib.optionals pkgs.stdenv.hostPlatform.isLinux [ pkgs.fontconfig ];

            # The launcher entry. Making it part of this package rather than a package of its own
            # is what lets every install route — nix profile install, environment.systemPackages,
            # home.packages — put Tera RS in the start menu without a line of user config; the
            # icon rides in the same output for the same reason.
            desktopItems = lib.optionals pkgs.stdenv.hostPlatform.isLinux [
              (pkgs.makeDesktopItem {
                name = "terabox-ui";
                desktopName = "Tera RS";
                genericName = "Cloud storage client";
                comment = "Browse, upload and download TeraBox files without the Electron client";
                # The PATH name, not the store path: the entry outlives the generation it was built
                # with and resolves against whatever profile put terabox-ui on PATH.
                # %U is what carries a share link to the window (see crates/terabox-ui/src/link.rs).
                exec = "terabox-ui %U";
                # An absolute path rather than the icon name: only NixOS rebuilds the hicolor cache,
                # and the install routes the README documents do not. Why, and the cost: "Desktop
                # integration on Linux" in `terabox-rs-architecture`.
                icon = ./crates/terabox-ui/assets/terabox-ui.svg;
                categories = [
                  "Network"
                  "FileTransfer"
                ];
                # The terabox:// scheme (MimeType=x-scheme-handler/terabox), so a terabox:// link
                # the OS hands to us reaches this window.
                mimeTypes = [ "x-scheme-handler/terabox" ];
                keywords = [
                  "cloud"
                  "drive"
                  "download"
                  "share"
                  "upload"
                ];
                startupNotify = true;
                # X11 groups on WM_CLASS, which winit takes from argv[0] — so the binary name, not
                # the "Tera RS" title. On Wayland this alpha names nothing at all; "Desktop
                # integration on Linux" in `terabox-rs-architecture` has the measurement and what it
                # costs.
                startupWMClass = "terabox-ui";
              })
            ];

            postInstall = lib.optionalString pkgs.stdenv.hostPlatform.isLinux ''
              wrapProgram $out/bin/terabox-ui \
                --prefix LD_LIBRARY_PATH : ${lib.makeLibraryPath (guiLibs pkgs)} \
                --suffix PATH : ${lib.makeBinPath [ pkgs.xdg-utils ]}

              # The themed copy, for the lookups that go by name; the entry points at its own copy.
              install -D -m 644 ./crates/terabox-ui/assets/terabox-ui.svg \
                $out/share/icons/hicolor/scalable/apps/terabox-ui.svg
            '';
            meta = {
              description = "Native TeraBox desktop client on Dioxus Native";
              homepage = "https://gitlab.com/terabox-rs/terabox-rs";
              license = with lib.licenses; [
                mit
                asl20
              ];
              mainProgram = "terabox-ui";
            };
          };
          default = self.packages.${system}.terabox;
        }
      );

      # `nix run` without naming a package; mainProgram above is what it resolves.
      apps = forAllSystems (system: {
        terabox = {
          type = "app";
          program = "${self.packages.${system}.terabox}/bin/terabox";
        };
        terabox-ui = {
          type = "app";
          program = "${self.packages.${system}.terabox-ui}/bin/terabox-ui";
        };
        default = self.apps.${system}.terabox;
      });

      # `programs.terabox` for a NixOS system and for home-manager. The desktop entry needs no
      # module wiring of its own — it lives in `terabox-ui`'s output — so what the modules actually
      # add is one switch per face and the declarative download directories core reads last.
      #
      # The packages come from this flake's locked nixpkgs rather than the host's, passed in as
      # `_module.args.teraboxPackages`; `programs.terabox.{cli,gui}.package` override that.
      nixosModules.terabox = { pkgs, ... }: {
        imports = [ ./nix/terabox-nixos.nix ];
        _module.args.teraboxPackages =
          self.packages.${pkgs.stdenv.hostPlatform.system}
            or (throw "terabox-rs builds no packages for ${pkgs.stdenv.hostPlatform.system}");
      };

      homeManagerModules.terabox = { pkgs, ... }: {
        imports = [ ./nix/terabox-home-manager.nix ];
        _module.args.teraboxPackages =
          self.packages.${pkgs.stdenv.hostPlatform.system}
            or (throw "terabox-rs builds no packages for ${pkgs.stdenv.hostPlatform.system}");
      };

      # `programs.terabox` evaluated on its own: what the declarative file says, where each
      # installer puts it, and that nothing is written when nothing is switched on. Kept in its own
      # file because checking the module needs stub `environment`/`home`/`xdg` option sets, and
      # those do not belong beside the packages.
      checks = forAllSystems (system: {
        terabox-module = import ./nix/module-check.nix {
          pkgs = nixpkgs.legacyPackages.${system};
        };
      });

      devShells = forAllSystems (
        system:
        let
          pkgs = nixpkgs.legacyPackages.${system};
        in
        {
          default = pkgs.mkShell {
            packages = [
              pkgs.cargo
              pkgs.rustc
              pkgs.clippy
              pkgs.rustfmt
              pkgs.rust-analyzer
              # nixpkgs' rustc links through clang; the C toolchain covers build scripts.
              pkgs.clang
              pkgs.stdenv.cc
              pkgs.pkg-config
              # stylo (the CSS engine) generates property code with python at build time.
              pkgs.python3
            ]
            # The GUI crate's build-time and dlopen'd libraries; the CLI ignores them.
            ++ guiLibs pkgs;
            # rustls keeps TLS out of the dependency graph, so no OpenSSL is needed here.
            shellHook = ''
              export CARGO_HOME="''${CARGO_HOME:-$HOME/.cargo}"
              ${lib.optionalString pkgs.stdenv.hostPlatform.isLinux ''export LD_LIBRARY_PATH="${lib.makeLibraryPath (guiLibs pkgs)}:''${LD_LIBRARY_PATH:-}"''}
              echo "terabox-rs dev shell: $(cargo --version), $(rustc --version)"
            '';
          };
        }
      );

      formatter = forAllSystems (system: nixpkgs.legacyPackages.${system}.nixfmt-rfc-style);
    };
}
