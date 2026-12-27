# The home-manager installer: put the faces in the user's profile, and the declared directories in
# a file of their own that only home-manager writes.
{
  config,
  lib,
  ...
}:
let
  cfg = config.programs.terabox;
in
{
  imports = [ ./terabox-module.nix ];

  config = lib.mkMerge [
    (lib.mkIf cfg.cli.enable {
      home.packages = [ cfg.cli.package ];
    })
    (lib.mkIf cfg.gui.enable {
      # The launcher entry and the icon ride inside the package output, so no desktop-entry option
      # is needed: `~/.nix-profile/share` is already on XDG_DATA_DIRS, which is where a launcher
      # looks for `applications/*.desktop`.
      home.packages = [ cfg.gui.package ];
    })
    (lib.mkIf (cfg.settingsFile != "") {
      # `defaults.toml`, never `config.toml`: the CLI rewrites `~/.config/terabox/config.toml` whole
      # on login (the registry, the active profile, device ids), so a home-manager symlink there
      # would either be clobbered on the next login or clobber the accounts it holds. Core reads
      # this name as a layer below that file and never writes it.
      xdg.configFile."terabox/defaults.toml".text = cfg.settingsFile;
    })
  ];
}
