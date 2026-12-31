{ pkgs, crane }:
let
  inherit (pkgs) lib;
  evaluate =
    extra:
    (lib.evalModules {
      specialArgs = { inherit pkgs; };
      modules = [
        (import ../../nix/home-manager.nix { inherit crane; })
        {
          options = {
            home.packages = lib.mkOption {
              type = lib.types.listOf lib.types.package;
              default = [ ];
            };
            dconf.settings = lib.mkOption {
              type = lib.types.attrsOf lib.types.anything;
              default = { };
            };
            xdg.configFile = lib.mkOption {
              type = lib.types.attrsOf lib.types.anything;
              default = { };
            };
            systemd.user.services = lib.mkOption {
              type = lib.types.attrsOf lib.types.anything;
              default = { };
            };
            assertions = lib.mkOption {
              type = lib.types.listOf lib.types.anything;
              default = [ ];
            };
            wayland.windowManager.hyprland = {
              enable = lib.mkOption {
                type = lib.types.bool;
                default = false;
              };
              systemd.enable = lib.mkOption {
                type = lib.types.bool;
                default = true;
              };
              configType = lib.mkOption {
                type = lib.types.str;
                default = "hyprlang";
              };
              extraConfig = lib.mkOption {
                type = lib.types.lines;
                default = "";
              };
            };
          };
        }
        { services.swirl.enable = true; }
        extra
      ];
    }).config;
  disabled = evaluate { services.swirl.enable = lib.mkForce false; };
  generic = evaluate { };
  # The matching menu can be a user-created TOML file in the merged library.
  userDefault = evaluate { services.swirl.settings.defaultMenu = "personal"; };
  withMenus = evaluate { services.swirl.settings = { }; };
  hyprland = evaluate { wayland.windowManager.hyprland.enable = true; };
  gnome = evaluate { services.swirl.gnome.enable = true; };
  custom = evaluate { services.swirl.package = pkgs.hello; };
  packageWithAutostart = generic.services.swirl.package.override { enableSessionAutostart = true; };
  packageOverride = evaluate { services.swirl.package = packageWithAutostart; };
  invalidBinding = evaluate { services.swirl.hyprlandBinding.enable = true; };
  valid = config: lib.all (entry: entry.assertion) config.assertions;
  unit = config: config.systemd.user.services."ing.ovenl.swirl";
in
assert disabled.home.packages == [ ];
assert disabled.xdg.configFile == { };
assert disabled.systemd.user.services == { };
assert valid userDefault;
assert valid generic && valid hyprland && valid gnome && valid custom && valid packageOverride;
assert !(valid invalidBinding);
assert builtins.attrNames generic.systemd.user.services == [ "ing.ovenl.swirl" ];
assert (unit generic).Unit.PartOf == [ "graphical-session.target" ];
assert (unit generic).Install.WantedBy == [ "graphical-session.target" ];
assert
  (unit generic).Unit.ConditionEnvironment == [
    "|WAYLAND_DISPLAY"
    "|DISPLAY"
    "XDG_RUNTIME_DIR"
  ];
assert generic.wayland.windowManager.hyprland.extraConfig == "";
assert (unit hyprland).Install.WantedBy == [ "hyprland-session.target" ];
assert hyprland.wayland.windowManager.hyprland.extraConfig != "";
assert generic.dconf.settings == { };
assert
  builtins.attrNames withMenus.xdg.configFile == [
    "ing.ovenl.swirl/config.nix.toml"
    "ing.ovenl.swirl/menus/main.nix.toml"
    "ing.ovenl.swirl/shortcuts.nix.toml"
  ];
assert withMenus.services.swirl.settings.globalShortcuts.show == [ "Ctrl+Alt+Space" ];
assert withMenus.services.swirl.settings.globalShortcuts.drag == [ ];
assert builtins.length generic.home.packages == 1;
assert !generic.services.swirl.package.withGnome;
assert !generic.services.swirl.package.enableSessionAutostart;
assert gnome.services.swirl.package.withGnome;
assert !gnome.services.swirl.package.enableSessionAutostart;
assert builtins.length gnome.home.packages == 2;
assert gnome.dconf.settings."org/gnome/shell".enabled-extensions == [ "ing.ovenl.swirl" ];
assert (builtins.elemAt gnome.home.packages 1).extensionUuid == "ing.ovenl.swirl";
assert (unit custom).Service.ExecStart == "${pkgs.hello}/bin/swirld";
assert !packageOverride.services.swirl.package.enableSessionAutostart;
assert (unit packageOverride).Service.ExecStart == (unit generic).Service.ExecStart;
{
  genericTarget = (unit generic).Install.WantedBy;
  hyprlandTarget = (unit hyprland).Install.WantedBy;
  defaultPackage = generic.services.swirl.package.pname;
  gnomePackage = gnome.services.swirl.package.pname;
  enabledExtensions = gnome.dconf.settings."org/gnome/shell".enabled-extensions;
}
