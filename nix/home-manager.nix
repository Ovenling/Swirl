{
  crane,
  appRevision ? "Local build",
}:
{
  config,
  lib,
  pkgs,
  options,
  ...
}:

let
  cfg = config.services.swirl;
  hyprland = config.wayland.windowManager.hyprland;
  hasMango = options ? wayland.windowManager.mango.extraConfig;
  hasWayfire = options ? wayland.windowManager.wayfire.settings;
  sessionTarget = if hyprland.enable then "hyprland-session.target" else "graphical-session.target";
  shared = import ./shared.nix {
    inherit
      cfg
      appRevision
      lib
      pkgs
      crane
      sessionTarget
      ;
    defaultMenus = [
      {
        id = "main";
        label = "Main";
        items =
          map
            (direction: {
              inherit (direction) id label icon;
              action = {
                type = "exec";
                argv = [
                  "${cfg.package}/bin/swirld"
                  "--action-probe"
                ];
              };
            })
            [
              {
                id = "east";
                label = "East";
                icon = "go-next";
              }
              {
                id = "south";
                label = "South";
                icon = "go-down";
              }
              {
                id = "west";
                label = "West";
                icon = "go-previous";
              }
              {
                id = "north";
                label = "North";
                icon = "go-up";
              }
            ];
      }
    ];
  };
  binding =
    if hyprland.configType == "lua" then
      builtins.readFile ../data/hyprland/swirl.lua
    else
      builtins.readFile ../data/hyprland/swirl.conf;
in
{
  options.services.swirl = shared.options // {
    hyprland.enable = lib.mkEnableOption "Hyprland Lua layer rules for Swirl";
    mango.enable = lib.mkEnableOption "Mango layer rules and session startup for Swirl";
    wayfire.enable = lib.mkEnableOption "Wayfire's foreign-toplevel plugin for Swirl application and window-title conditions";

    hyprlandBinding.enable = lib.mkOption {
      type = lib.types.bool;
      default = hyprland.enable;
      description = "Whether to bind Super+Space through Hyprland's global shortcut dispatcher.";
    };
  };

  config = lib.mkIf cfg.enable {
    assertions =
      shared.assertions
      ++ [
        {
          assertion = !cfg.hyprlandBinding.enable || hyprland.enable;
          message = "services.swirl.hyprlandBinding.enable requires Home Manager's Hyprland module.";
        }
        {
          assertion = !hyprland.enable || hyprland.systemd.enable;
          message = "services.swirl requires Hyprland's systemd integration for session environment import.";
        }
      ]
      ++ lib.optionals cfg.hyprland.enable [
        {
          assertion = hyprland.enable;
          message = "services.swirl.hyprland.enable requires Home Manager's Hyprland module to be enabled.";
        }
        {
          assertion = (hyprland.configType or null) == "lua";
          message = "services.swirl.hyprland.enable requires a Lua-capable Home Manager Hyprland module and wayland.windowManager.hyprland.configType = \"lua\".";
        }
      ]
      ++ lib.optionals cfg.mango.enable [
        {
          assertion = hasMango && config.wayland.windowManager.mango.enable;
          message = "services.swirl.mango.enable requires Mango's Home Manager module to be imported and enabled.";
        }
      ]
      ++ lib.optionals cfg.wayfire.enable [
        {
          assertion = hasWayfire && config.wayland.windowManager.wayfire.enable;
          message = "services.swirl.wayfire.enable requires Home Manager's Wayfire module to be imported and enabled.";
        }
      ];

    home.packages = shared.packages;
    xdg.configFile = shared.managedFiles;
    systemd.user.services."ing.ovenl.swirl" = shared.unit;

    dconf.settings = lib.mkIf cfg.gnome.enable {
      "org/gnome/shell".enabled-extensions = [ "ing.ovenl.swirl" ];
    };

    wayland.windowManager = {
      hyprland.extraConfig = lib.mkMerge [
        (lib.mkIf cfg.hyprlandBinding.enable (lib.mkAfter binding))
        (lib.mkIf cfg.hyprland.enable (lib.mkAfter (builtins.readFile ../data/hyprland/layer-rules.lua)))
      ];
    }
    // lib.optionalAttrs hasMango {
      mango = lib.mkIf cfg.mango.enable {
        extraConfig = lib.mkAfter (builtins.readFile ../data/mangowc/swirl.conf);
        # Mango emits its systemd session-import hook only with a nonempty script.
        autostart_sh = lib.mkIf config.wayland.windowManager.mango.systemd.enable (lib.mkBefore ":");
      };
    }
    // lib.optionalAttrs hasWayfire {
      wayfire.settings.core.plugins = lib.mkIf cfg.wayfire.enable (lib.mkBefore "foreign-toplevel");
    };
  };
}
