# The `checks` entry: `programs.terabox` evaluated on its own, for what the declarative file says
# and for where each installer puts it.
#
# The stub option sets stand in for `environment`, `home` and `xdg`, so the wiring is checked
# without evaluating a whole NixOS system or importing home-manager as a flake input. The option
# *types* are stubs; the paths the modules write to are the real thing under test, because those
# paths are the contract with core:
#
#   environment.etc."terabox/config.toml"    →  Paths::system_config_file   (/etc/terabox/config.toml)
#   xdg.configFile."terabox/defaults.toml"   →  Paths::defaults_file        ($XDG_CONFIG_HOME/terabox/defaults.toml)
#
# `Paths::defaults_file` is deliberately *not* `config.toml`: the CLI rewrites that file whole on
# login, and a module-owned file living under that name would be clobbered or would clobber the
# account registry.
{ pkgs }:
let
  lib = pkgs.lib;

  declared = {
    _module.args.teraboxPackages = {
      terabox = pkgs.hello;
      terabox-ui = pkgs.hello;
    };
    programs.terabox.cli.enable = true;
    programs.terabox.gui.enable = true;
    programs.terabox.defaultDownloadDir = "/srv/terabox";
    programs.terabox.accounts."anh.nguyen".downloadDir = "/mnt/nas/media";
    programs.terabox.accounts.work.downloadDir = "/srv/terabox/work";
  };

  expected = ''
    [defaults]
    target_dir = "/srv/terabox"

    [accounts."anh.nguyen"]
    target_dir = "/mnt/nas/media"

    [accounts."work"]
    target_dir = "/srv/terabox/work"
  '';

  nixosStub = {
    options.environment.systemPackages = lib.mkOption {
      type = lib.types.listOf lib.types.package;
      default = [ ];
    };
    options.environment.etc = lib.mkOption {
      type = lib.types.attrsOf (
        lib.types.submodule {
          options.text = lib.mkOption {
            type = lib.types.str;
            default = "";
          };
          options.mode = lib.mkOption {
            type = lib.types.str;
            default = "0644";
          };
          options.source = lib.mkOption {
            type = lib.types.nullOr lib.types.path;
            default = null;
          };
        }
      );
      default = { };
    };
  };

  homeStub = {
    options.home.packages = lib.mkOption {
      type = lib.types.listOf lib.types.package;
      default = [ ];
    };
    options.xdg.configFile = lib.mkOption {
      type = lib.types.attrsOf (
        lib.types.submodule {
          options.text = lib.mkOption {
            type = lib.types.str;
            default = "";
          };
          options.source = lib.mkOption {
            type = lib.types.nullOr lib.types.path;
            default = null;
          };
        }
      );
      default = { };
    };
  };

  nixos =
    (lib.evalModules {
      modules = [
        nixosStub
        ../nix/terabox-nixos.nix
        declared
      ];
    }).config;

  home =
    (lib.evalModules {
      modules = [
        homeStub
        ../nix/terabox-home-manager.nix
        declared
      ];
    }).config;

  # Switched off, which is the default of every option here: nothing installed, nothing written. A
  # module that left a file behind at its own defaults would be changing a system nobody asked it
  # to. The packages are still passed in, because the module function names them whether or not
  # anything reaches for them.
  quiet =
    (lib.evalModules {
      modules = [
        nixosStub
        ../nix/terabox-nixos.nix
        {
          _module.args.teraboxPackages = {
            terabox = pkgs.hello;
            terabox-ui = pkgs.hello;
          };
        }
      ];
    }).config;

  # `types.lines` and an indented fixture disagree about the trailing newline, and a config parser
  # does not care — so both sides are compared with it removed, which keeps every other byte of the
  # file under test.
  stripped = text: lib.removeSuffix "\n" text;

  ok =
    assert stripped nixos.programs.terabox.settingsFile == stripped expected;
    assert stripped nixos.environment.etc."terabox/config.toml".text == stripped expected;
    # Readable by everyone, writable by nobody — the layer is machine-owned by construction.
    assert nixos.environment.etc."terabox/config.toml".mode == "0444";
    assert
      nixos.environment.systemPackages == [
        nixos.programs.terabox.cli.package
        nixos.programs.terabox.gui.package
      ];
    assert stripped home.xdg.configFile."terabox/defaults.toml".text == stripped expected;
    assert
      home.home.packages == [
        home.programs.terabox.cli.package
        home.programs.terabox.gui.package
      ];
    assert quiet.environment.etc == { };
    assert quiet.environment.systemPackages == [ ];
    true;
in
assert ok;
pkgs.runCommand "terabox-module-check" { } ''
  # The assertions above run while this file is evaluated, so arriving here is the pass. The two
  # files are written anyway: when a check does fail, a reviewer wants the diff, and the
  # derivation's outputs are the only place one survives.
  mkdir -p $out
  cp ${pkgs.writeText "expected" expected} $out/expected
  cp ${pkgs.writeText "rendered" nixos.programs.terabox.settingsFile} $out/rendered
''
