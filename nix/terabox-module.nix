# The `programs.terabox` interface, shared by the NixOS and home-manager modules so the two
# installers can never disagree about what a setting means or what file it produces. This module
# declares the options and renders the declarative layer; each installer says only where that text
# goes and which packages to put on PATH.
#
# `teraboxPackages` arrives through `_module.args`, set by the flake's module closures, so a host on
# a different nixpkgs still runs this repo's locked build. Override `cli.package` / `gui.package` to
# use the host's own.
{
  config,
  lib,
  teraboxPackages,
  ...
}:
let
  cfg = config.programs.terabox;

  # Profiles with something to say, in name order.
  declaredAccounts = lib.filterAttrs (_: account: account.downloadDir != null) cfg.accounts;

  quote = value: builtins.toJSON (toString value);

  # A profile name carrying a quote cannot be a key at any level of quoting. Refusing it here — the
  # one place that knows it is about to be written — beats an `assertions` option, which a plain
  # module evaluation does not define and this repo's check is one.
  quoteKey =
    name:
    assert !lib.hasInfix ''"'' name;
    quote name;

  # The declarative file, written out by hand rather than through a generator: `Config::load` reads
  # exactly these two shapes from it and refuses anything else — an identity, an `active` profile, a
  # device id — and a renderer free to emit more than the schema allows is a renderer that will.
  #
  # Keys are quoted because names are free-form: `terabox auth login --as work.eu` is a valid
  # profile, and an unquoted `[accounts.work.eu]` is a table two levels deeper than intended.
  lines =
    (lib.optionals (cfg.defaultDownloadDir != null) [
      "[defaults]"
      "target_dir = ${quote cfg.defaultDownloadDir}"
      ""
    ])
    ++ lib.concatLists (
      lib.mapAttrsToList (name: account: [
        "[accounts.${quoteKey name}]"
        "target_dir = ${quote account.downloadDir}"
        ""
      ]) declaredAccounts
    );

  settingsText = lib.optionalString (lines != [ ]) (lib.concatStringsSep "\n" lines);
in
{
  options.programs.terabox = {
    cli.enable = lib.mkEnableOption "the `terabox` CLI — the scriptable face, on PATH";

    cli.package = lib.mkOption {
      type = lib.types.package;
      default = teraboxPackages.terabox;
      defaultText = lib.literalExpression "teraboxPackages.terabox";
      description = "The package that provides `terabox`.";
    };

    gui.enable = lib.mkEnableOption "the `terabox-ui` desktop window, with its launcher entry and icon";

    gui.package = lib.mkOption {
      type = lib.types.package;
      default = teraboxPackages.terabox-ui;
      defaultText = lib.literalExpression "teraboxPackages.terabox-ui";
      description = ''
        The package that provides `terabox-ui`. Its output carries
        `share/applications/terabox-ui.desktop` and the hicolor icon, so installing the package is
        the whole launcher integration: the desktop file reaches the menu through the same
        `environment.systemPackages` / `home.packages` merge that puts the wrapped binary on PATH.
      '';
    };

    defaultDownloadDir = lib.mkOption {
      type = lib.types.nullOr lib.types.str;
      default = null;
      example = "/srv/terabox";
      description = ''
        Where downloads go when nothing else says: `[defaults].target_dir` of the declarative layer.
        `--to` beats it, anything in `~/.config/terabox/config.toml` beats it, and a directory
        declared for one account beats it for that account.
      '';
    };

    accounts = lib.mkOption {
      type = lib.types.attrsOf (
        lib.types.submodule {
          options.downloadDir = lib.mkOption {
            type = lib.types.nullOr lib.types.str;
            default = null;
            example = "/mnt/nas/media";
            description = ''
              Downloads as this profile go here, unless the profile's own entry in
              `~/.config/terabox/config.toml` says otherwise, or `--to` says so for one command.

              This decorates a profile that exists; it never creates one. The account registry is
              the user's file and the session store behind it, so a name declared here but never
              logged into stays inert instead of becoming an account `terabox auth status` trips
              over.
            '';
          };
        }
      );
      default = { };
      example = lib.literalExpression ''
        {
          "anh.nguyen".downloadDir = "/mnt/nas/media";
          work.downloadDir = "/srv/terabox/work";
        }
      '';
      description = "Per-profile download directories, keyed by profile name.";
    };

    # The rendered text, as an internal option rather than a `let` in each installer: the two place
    # the same content in different files, and neither should own a second copy of the renderer.
    settingsFile = lib.mkOption {
      type = lib.types.lines;
      # Declaring directories while installing neither face is a config nothing reads. Said once
      # here, at eval, rather than as a `config.warnings` entry in both installers — which a plain
      # module evaluation would not carry either.
      default =
        lib.warnIf (settingsText != "" && !cfg.cli.enable && !cfg.gui.enable)
          "programs.terabox declares download directories but installs neither face: set programs.terabox.cli.enable or programs.terabox.gui.enable."
          settingsText;
      internal = true;
      description = "The declarative config layer, rendered.";
    };
  };
}
