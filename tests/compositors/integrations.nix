# Real Home Manager/compositor checks without changing project input pins.
{
  system ? builtins.currentSystem,
}:
let
  lock = (builtins.fromJSON (builtins.readFile ../../devenv.lock)).nodes;
  pkgs = import (builtins.fetchTree lock.nixpkgs.locked) { inherit system; };
  nativePkgs = import (builtins.fetchTree lock.native-compositors.locked) { inherit system; };
  inherit (pkgs) lib;
  homeManager = builtins.fetchTree {
    type = "github";
    owner = "nix-community";
    repo = "home-manager";
    rev = "640725978b99076e18e069f6e7d2959124584f8f";
    narHash = "sha256-u4DIIZgznEGzByxXrxWCXK19VcMtTBmi/M9gZ7Jk9bM=";
  };
  mangoSource = builtins.fetchTree {
    type = "github";
    owner = "mangowm";
    repo = "mango";
    rev = "641c36fcbbe508c46f27b435d5a68d4e9b32f59f";
    narHash = "sha256-od6lK1KOquakP/GD17fGEm1ck5EMZa/s+jhmvGrRFzk=";
  };
  mangoModule = import (mangoSource + "/nix/hm-modules.nix") {
    packages.${system}.mango = nativePkgs.mango;
  };
  hmLib = import (homeManager + "/modules/lib/stdlib-extended.nix") lib;
  hmModules = import (homeManager + "/modules/modules.nix") {
    inherit pkgs;
    lib = hmLib;
    check = true;
    minimal = false;
  };
  evaluate =
    {
      settings ? { },
      compositors ? { },
      withMango ? false,
      withoutWayfire ? false,
    }:
    (hmLib.evalModules {
      class = "homeManager";
      specialArgs.modulesPath = toString (homeManager + "/modules");
      modules = hmModules ++ [
        {
          # Package construction is covered by the existing module-evaluation check.
          imports = [
            (import ../../nix/home-manager.nix { crane = { }; })
          ]
          ++ lib.optional withMango mangoModule;
          disabledModules = lib.optional withoutWayfire "services/window-managers/wayfire.nix";
          home = {
            username = "swirl-check";
            homeDirectory = "/home/swirl-check";
            stateVersion = "26.05";
            enableNixpkgsReleaseCheck = false;
          };
          services.swirl = {
            enable = true;
            package = pkgs.hello;
            hyprlandBinding.enable = false;
          }
          // settings;
          wayland.windowManager = compositors;
        }
      ];
    }).config;
  hyprland = {
    enable = true;
    package = null;
    portalPackage = null;
    configType = "lua";
    extraConfig = "swirl_user_config = true";
  };
  mango = {
    enable = true;
    extraConfig = "# user Mango config\nanimations=1\nlayer_animations=1\n";
  };
  wayfire = {
    enable = true;
    package = nativePkgs.wayfire;
    wf-shell.enable = false;
    plugins = [ ];
    settings = {
      core.plugins = "place command";
      command.binding_terminal = "<super> KEY_ENTER";
      command.command_terminal = "foot";
    };
  };
  enabledSettings = {
    hyprland.enable = true;
    mango.enable = true;
    wayfire.enable = true;
  };
  enabledArgs = {
    settings = enabledSettings;
    compositors = { inherit hyprland mango wayfire; };
    withMango = true;
  };
  enabled = evaluate enabledArgs;
  withBinding = evaluate (
    enabledArgs
    // {
      settings = enabledSettings // {
        hyprlandBinding.enable = true;
      };
    }
  );
  defaults = evaluate { };
  themed = evaluate {
    settings.settings = {
      theme = {
        preset = "round";
        gradients.item = {
          type = "radial";
          from = "#112233";
          to = "#445566";
        };
      };
      menus = [
        {
          id = "main";
          label = "Main";
          theme.gradients.item.type = "solid";
          items = [
            {
              id = "terminal";
              label = "Terminal";
              action = {
                type = "exec";
                argv = [ "foot" ];
              };
            }
          ];
        }
      ];
    };
  };
  optOut = evaluate (enabledArgs // { settings = { }; });
  appDisabled = evaluate (
    enabledArgs
    // {
      settings = enabledSettings // {
        enable = false;
      };
    }
  );
  customStartup = evaluate (
    enabledArgs
    // {
      compositors = {
        inherit hyprland wayfire;
        mango = mango // {
          autostart_sh = "swirl_user_startup=true";
          systemd.variables = lib.mkForce [
            "WAYLAND_DISPLAY"
            "CUSTOM_SESSION_VAR"
          ];
        };
      };
    }
  );
  noMangoSystemd = evaluate {
    settings.mango.enable = true;
    compositors.mango = mango // {
      systemd.enable = false;
    };
    withMango = true;
  };
  failed = config: map (a: a.message) (builtins.filter (a: !a.assertion) config.assertions);
  hasFailure = needle: config: lib.any (lib.hasInfix needle) (failed config);
  compositorConfig = config: config.wayland.windowManager;
  unchanged =
    config:
    (compositorConfig config).hyprland.extraConfig == hyprland.extraConfig
    && (compositorConfig config).mango.extraConfig == mango.extraConfig
    && (compositorConfig config).mango.autostart_sh == ""
    && (compositorConfig config).wayfire.settings == (compositorConfig optOut).wayfire.settings;
  checks = {
    integrationsDefaultOff =
      !defaults.services.swirl.hyprland.enable
      && !defaults.services.swirl.mango.enable
      && !defaults.services.swirl.wayfire.enable;
    absentOptionalMangoHarmless = failed defaults == [ ];
    menuAppearanceOptionsInherit =
      let
        settings = themed.services.swirl.settings;
        menu = builtins.head settings.menus;
      in
      settings.theme.preset == "round"
      && settings.theme.gradients.item.type == "radial"
      && !(settings.theme.gradients.item ? angle)
      && menu.theme.preset == null
      && menu.theme.gradients.item == { type = "solid"; };
    absentWayfireHarmless =
      failed (evaluate {
        withoutWayfire = true;
      }) == [ ];
    disabledIntegrationsPreserveConfig = unchanged optOut;
    disabledSwirlPreservesConfig = unchanged appDisabled;
    disabledSwirlNeedsNoCompositors =
      failed (evaluate {
        settings = enabledSettings // {
          enable = false;
        };
        withoutWayfire = true;
      }) == [ ];
    enabledAssertionsPass = failed enabled == [ ];
    preservesUserLua =
      lib.hasInfix "swirl_user_config = true"
        enabled.xdg.configFile."hypr/hyprland.lua".text;
    preservesUserMango = lib.hasInfix mango.extraConfig (compositorConfig enabled).mango.extraConfig;
    preservesUserWayfire =
      (compositorConfig enabled).wayfire.settings.command == wayfire.settings.command;
    wayfirePluginPrepended = lib.hasPrefix "foreign-toplevel " (compositorConfig enabled)
    .wayfire.settings.core.plugins;
    wayfireVariablesUnchanged =
      (compositorConfig enabled).wayfire.systemd.variables == (compositorConfig optOut)
      .wayfire.systemd.variables;
    mangoSessionHookEmitted =
      enabled.xdg.configFile ? "mango/autostart.sh"
      && lib.hasInfix "--systemd" enabled.xdg.configFile."mango/autostart.sh".source.drvAttrs.text
      &&
        lib.hasInfix "start mango-session.target"
          enabled.xdg.configFile."mango/autostart.sh".source.drvAttrs.text;
    mangoUserStartupPreserved =
      lib.hasInfix "swirl_user_startup=true"
        customStartup.xdg.configFile."mango/autostart.sh".source.drvAttrs.text;
    mangoCustomVariablesPreserved =
      (compositorConfig customStartup).mango.systemd.variables == [
        "WAYLAND_DISPLAY"
        "CUSTOM_SESSION_VAR"
      ];
    mangoDefaultVariablesUnchanged =
      (compositorConfig enabled).mango.systemd.variables == (compositorConfig optOut)
      .mango.systemd.variables;
    noHookWhenMangoSystemdDisabled =
      (compositorConfig noMangoSystemd).mango.autostart_sh == ""
      && !(noMangoSystemd.xdg.configFile ? "mango/autostart.sh");
    shortcutOptOutPreserved = !enabled.services.swirl.hyprlandBinding.enable;
    shortcutCanRemainEnabled =
      withBinding.services.swirl.hyprlandBinding.enable && failed withBinding == [ ];
    disabledHyprlandExplained = hasFailure "services.swirl.hyprland.enable" (evaluate {
      settings.hyprland.enable = true;
    });
    hyprlangExplained = hasFailure "configType" (evaluate {
      settings.hyprland.enable = true;
      compositors.hyprland = hyprland // {
        configType = "hyprlang";
      };
    });
    missingMangoExplained = hasFailure "services.swirl.mango.enable" (evaluate {
      settings.mango.enable = true;
    });
    disabledMangoExplained = hasFailure "services.swirl.mango.enable" (evaluate {
      settings.mango.enable = true;
      withMango = true;
    });
    missingWayfireExplained = hasFailure "services.swirl.wayfire.enable" (evaluate {
      settings.wayfire.enable = true;
      withoutWayfire = true;
    });
    disabledWayfireExplained = hasFailure "services.swirl.wayfire.enable" (evaluate {
      settings.wayfire.enable = true;
    });
  };
  failures = builtins.attrNames (lib.filterAttrs (_: passed: !passed) checks);
in
assert lib.assertMsg (
  failures == [ ]
) "Swirl integration checks failed: ${lib.concatStringsSep ", " failures}";
{
  inherit checks;
  lua = enabled.xdg.configFile."hypr/hyprland.lua".text;
  luaWithBinding = withBinding.xdg.configFile."hypr/hyprland.lua".text;
  mangoConfig = (compositorConfig enabled).mango.extraConfig;
  mangoStartup = customStartup.xdg.configFile."mango/autostart.sh".source.drvAttrs.text;
  wayfireConfig = enabled.xdg.configFile."wayfire.ini".text;
}
