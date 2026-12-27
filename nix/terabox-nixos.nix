# The NixOS installer: put the faces on the system, and the declared directories in the
# machine-owned file core reads last.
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
      environment.systemPackages = [ cfg.cli.package ];
    })
    (lib.mkIf cfg.gui.enable {
      # The launcher entry and the icon ride inside this package's output, so there is no
      # `xdg.desktopEntries` step here: NixOS merges `share/applications` out of
      # `environment.systemPackages` the same way it merges binaries out of `bin`.
      environment.systemPackages = [ cfg.gui.package ];
    })
    (lib.mkIf (cfg.settingsFile != "") {
      # Readable by everyone and writable by nobody: `Config::load` takes this as the lowest layer,
      # and `Config::save` only ever writes the user's own file.
      environment.etc."terabox/config.toml".text = cfg.settingsFile;
      environment.etc."terabox/config.toml".mode = "0444";
    })
  ];
}
