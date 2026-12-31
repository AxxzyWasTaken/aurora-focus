{
  description = "Keep apps that are not on screen on the efficiency cores";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";
  };

  outputs = { self, nixpkgs }:
    let
      systems = [ "aarch64-linux" "x86_64-linux" ];
      forAllSystems = f: nixpkgs.lib.genAttrs systems (system: f system);

      bloodVersion = "0.0.24";
      bloodArchives = {
        "x86_64-linux" = {
          host = "linux-x86_64";
          sha256 = "sha256:e17a873659d8efbc8b772a50fdfda5d4caa34918f03d69b7bbc519028aceda94";
        };
        "aarch64-linux" = {
          host = "linux-arm64";
          sha256 = "sha256:668b100fa33ad18a6ecd06977bf758c0c24eccdcdf2ea8f813d37d83c7f483d9";
        };
      };

      mkBloodToolchain = pkgs:
        let
          info = bloodArchives.${pkgs.stdenv.hostPlatform.system};
        in
        pkgs.stdenv.mkDerivation {
          pname = "blood-toolchain";
          version = bloodVersion;

          src = pkgs.fetchurl {
            url = "https://github.com/anomalyco/blood/releases/download/v${bloodVersion}/blood-${bloodVersion}-${info.host}.tar.gz";
            inherit (info) sha256;
          };

          sourceRoot = ".";
          nativeBuildInputs = [ pkgs.autoPatchelfHook ];

          dontConfigure = true;
          dontBuild = true;

          installPhase = ''
            runHook preInstall
            mkdir -p "$out"
            cp -a blood std-store "$out/"
            if [ -e blood-dev ]; then cp -a blood-dev "$out/"; fi
            if [ -d share ]; then cp -a share "$out/"; fi
            chmod +x "$out/blood"
            runHook postInstall
          '';
        };

      mkPackage = pkgs:
        let
          blood = mkBloodToolchain pkgs;
          gnomeExtension = pkgs.stdenvNoCC.mkDerivation {
            pname = "aurora-focus-gnome-extension";
            version = "0.3.0";
            src = ./gnome-extension;
            dontBuild = true;
            installPhase = ''
              runHook preInstall
              install -Dm644 extension.js metadata.json \
                -t "$out/share/gnome-shell/extensions/aurora-focus@axxzywastaken.github.io"
              runHook postInstall
            '';
            meta = with pkgs.lib; {
              description = "GNOME Shell visibility extension for aurora-focus";
              homepage = "https://github.com/AxxzyWasTaken/aurora-focus";
              license = licenses.mit;
              platforms = platforms.linux;
            };
          };
        in
        pkgs.stdenv.mkDerivation {
          pname = "aurora-focus";
          version = "0.3.0";
          src = self;

          nativeBuildInputs = [ pkgs.clang ];

          dontConfigure = true;

          buildPhase = ''
            runHook preBuild
            export HOME="$TMPDIR"
            export BLOOD_DB="$TMPDIR/blood-db"
            export BLOOD_CC="${pkgs.clang}/bin/clang"
            ${pkgs.lib.optionalString pkgs.stdenv.hostPlatform.isAarch64 ''export BLOOD_CPU="generic"''}
            mkdir -p build
            "${blood}/blood" build --release -o build/aurora-focus
            runHook postBuild
          '';

          installPhase = ''
            runHook preInstall
            install -Dm755 build/aurora-focus "$out/bin/aurora-focus"

            install -Dm644 systemd/aurora-focus.service \
              "$out/lib/systemd/user/aurora-focus.service"
            substituteInPlace "$out/lib/systemd/user/aurora-focus.service" \
              --replace-fail "%h/.local/lib/aurora-focus/aurora-focus" "$out/bin/aurora-focus"

            for prefix in app dbus; do
              for kind in scope service; do
                install -Dm644 "systemd/aurora-focus-$kind.conf" \
                  "$out/lib/systemd/user/$prefix-.$kind.d/aurora-focus.conf"
              done
            done

            install -Dm644 gnome-extension/extension.js gnome-extension/metadata.json \
              -t "$out/share/gnome-shell/extensions/aurora-focus@axxzywastaken.github.io"
            runHook postInstall
          '';

          passthru = {
            inherit gnomeExtension;
          };

          meta = with pkgs.lib; {
            description = "Keep apps that are not on screen on the efficiency cores";
            homepage = "https://github.com/AxxzyWasTaken/aurora-focus";
            license = licenses.mit;
            platforms = platforms.linux;
            mainProgram = "aurora-focus";
          };
        };
    in
    {
      packages = forAllSystems (system:
        let
          pkgs = nixpkgs.legacyPackages.${system};
          pkg = mkPackage pkgs;
        in
        {
          default = pkg;
          aurora-focus = pkg;
          gnome-extension = pkg.passthru.gnomeExtension;
        });

      nixosModules.default = { config, lib, pkgs, ... }:
        let
          cfg = config.services.aurora-focus;
          defaultPkg = self.packages.${pkgs.stdenv.hostPlatform.system}.default;
        in
        {
          options.services.aurora-focus = {
            enable = lib.mkEnableOption "aurora-focus efficiency-core placement daemon";

            package = lib.mkOption {
              type = lib.types.package;
              default = defaultPkg;
              defaultText = lib.literalExpression "inputs.aurora-focus.packages.\${pkgs.stdenv.hostPlatform.system}.default";
              description = "The aurora-focus package to install.";
            };

            enableGnomeExtension = lib.mkOption {
              type = lib.types.bool;
              default = false;
              description = "Install the GNOME Shell visibility extension system-wide.";
            };
          };

          config = lib.mkIf cfg.enable {
            environment.systemPackages = [ cfg.package ]
              ++ lib.optional cfg.enableGnomeExtension cfg.package.passthru.gnomeExtension;

            systemd.packages = [ cfg.package ];

            systemd.user.services.aurora-focus = {
              wantedBy = [ "graphical-session.target" ];
            };
          };
        };

      homeManagerModules.default = { config, lib, pkgs, ... }:
        let
          cfg = config.services.aurora-focus;
          defaultPkg = self.packages.${pkgs.stdenv.hostPlatform.system}.default;
        in
        {
          options.services.aurora-focus = {
            enable = lib.mkEnableOption "aurora-focus efficiency-core placement daemon";

            package = lib.mkOption {
              type = lib.types.package;
              default = defaultPkg;
              defaultText = lib.literalExpression "inputs.aurora-focus.packages.\${pkgs.stdenv.hostPlatform.system}.default";
              description = "The aurora-focus package to install.";
            };

            enableGnomeExtension = lib.mkOption {
              type = lib.types.bool;
              default = false;
              description = "Install the GNOME Shell visibility extension into the user's data directory.";
            };
          };

          config = lib.mkIf cfg.enable {
            home.packages = [ cfg.package ];

            systemd.user.services.aurora-focus = {
              Unit = {
                Description = "Keep apps that are not on screen on the efficiency cores";
                PartOf = [ "graphical-session.target" ];
                After = [ "graphical-session.target" ];
                StartLimitIntervalSec = 60;
                StartLimitBurst = 5;
              };
              Service = {
                ExecStart = "${lib.getExe cfg.package} run";
                ExecStopPost = "${lib.getExe cfg.package} reset";
                Restart = "always";
                RestartSec = 2;
                TimeoutStopSec = 5;
                Slice = "session.slice";
                NoNewPrivileges = true;
              };
              Install = {
                WantedBy = [ "graphical-session.target" ];
              };
            };

            xdg.configFile = {
              "systemd/user/app-.scope.d/aurora-focus.conf".source = ./systemd/aurora-focus-scope.conf;
              "systemd/user/app-.service.d/aurora-focus.conf".source = ./systemd/aurora-focus-service.conf;
              "systemd/user/dbus-.scope.d/aurora-focus.conf".source = ./systemd/aurora-focus-scope.conf;
              "systemd/user/dbus-.service.d/aurora-focus.conf".source = ./systemd/aurora-focus-service.conf;
            };

            xdg.dataFile = lib.mkIf cfg.enableGnomeExtension {
              "gnome-shell/extensions/aurora-focus@axxzywastaken.github.io" = {
                source = ./gnome-extension;
                recursive = true;
              };
            };
          };
        };
    };
}
