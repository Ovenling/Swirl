{
  crane,
  appRevision ? "Local build",
}:
{
  config,
  lib,
  pkgs,
  ...
}:
let
  cfg = config.services.swirl;
  # The shared TOML cannot contain a particular user's home directory.
  starter = builtins.fromTOML (builtins.readFile ../data/menus/open-home.toml.in);
  openHome = pkgs.writeShellScript "swirl-open-home" ''
    exec ${pkgs.glib.bin}/bin/gio open -- "$HOME"
  '';
  shared = import ./shared.nix {
    inherit
      cfg
      appRevision
      lib
      pkgs
      crane
      ;
    sessionTarget = "graphical-session.target";
    defaultMenus = [
      (
        starter
        // {
          items = map (
            item:
            item
            // {
              action = {
                type = "exec";
                argv = [ "${openHome}" ];
              };
            }
          ) starter.items;
        }
      )
    ];
  };
  inherit (shared.unit) Unit Service Install;
in
{
  options.services.swirl = shared.options;

  config = lib.mkIf cfg.enable {
    inherit (shared) assertions;
    environment.systemPackages = shared.packages;
    environment.etc = lib.mapAttrs' (
      path: file: lib.nameValuePair "xdg/${path}" file
    ) shared.managedFiles;

    systemd.user.services."ing.ovenl.swirl" = {
      description = Unit.Description;
      partOf = Unit.PartOf;
      wants = Unit.Wants;
      after = Unit.After;
      wantedBy = Install.WantedBy;
      # The daemon watches writable overlays. A switch can replace the /etc
      # symlink targets without producing events in those directories.
      restartTriggers = lib.mapAttrsToList (_: file: file.source) shared.managedFiles;
      # Keep the graphical session's PATH for actions such as `kitty`.
      enableDefaultPath = false;
      # As in the standalone unit, start after the target that wants us.
      before = [ "shutdown.target" ];
      conflicts = [ "shutdown.target" ];
      unitConfig = {
        DefaultDependencies = false;
        inherit (Unit) ConditionEnvironment StartLimitIntervalSec StartLimitBurst;
      };
      serviceConfig = Service;
    };
  };
}
