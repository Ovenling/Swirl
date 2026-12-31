{
  pkgs,
  nixpkgs,
  self,
}:
let
  inherit (pkgs) lib;
  system = pkgs.stdenv.hostPlatform.system;
  packages = self.packages.${system};
  apps = self.apps.${system};
  evaluate =
    settings:
    (nixpkgs.lib.nixosSystem {
      inherit system;
      modules = [
        self.nixosModules.default
        {
          system.stateVersion = "26.05";
          services.swirl = settings;
        }
      ];
    }).config;
  disabled = evaluate { };
  enabled = evaluate { enable = true; };
  customWithLabel =
    label:
    evaluate {
      enable = true;
      package = pkgs.hello;
      gamepad.enable = true;
      settings = {
        defaultMenu = "work";
        globalShortcuts = {
          show = [ "Ctrl+Alt+Space" ];
          hold = true;
          drag = [ "F8" ];
        };
        menus = [
          {
            id = "work";
            inherit label;
            items = [
              {
                id = "terminal";
                label = "Terminal";
                action = {
                  type = "exec";
                  argv = [ "kitty" ];
                };
              }
            ];
          }
        ];
      };
    };
  custom = customWithLabel "Work";
  relabeled = customWithLabel "Other";
  overridden = evaluate {
    enable = true;
    package = packages.default;
  };
  unit = config: config.systemd.user.services."ing.ovenl.swirl";
  files =
    config:
    builtins.filter (lib.hasPrefix "xdg/ing.ovenl.swirl/") (builtins.attrNames config.environment.etc);
  package = enabled.services.swirl.package;
in
assert packages.default == packages.swirl;
assert apps.default == apps.swirl;
assert apps.default.program == "${packages.swirl}/bin/swirld";
assert self.nixosModules ? swirl && self.homeManagerModules ? swirl;
assert !(disabled.systemd.user.services ? "ing.ovenl.swirl");
assert !(builtins.elem package disabled.environment.systemPackages);
assert files disabled == [ ];
assert builtins.elem package enabled.environment.systemPackages;
assert !package.enableSessionAutostart;
assert
  (builtins.head (builtins.head enabled.services.swirl.settings.menus).items).label == "Open Home";
assert !(enabled.systemd.services ? "ing.ovenl.swirl");
assert (unit enabled).partOf == [ "graphical-session.target" ];
assert (unit enabled).wantedBy == [ "graphical-session.target" ];
assert
  (unit enabled).unitConfig.ConditionEnvironment == [
    "|WAYLAND_DISPLAY"
    "|DISPLAY"
    "XDG_RUNTIME_DIR"
  ];
assert (unit enabled).serviceConfig.ExecStart == "${package}/bin/swirld";
assert (unit enabled).serviceConfig.KillMode == "process";
assert !(unit enabled).unitConfig.DefaultDependencies;
assert !((unit enabled).environment ? PATH);
assert
  files enabled == [
    "xdg/ing.ovenl.swirl/config.nix.toml"
    "xdg/ing.ovenl.swirl/menus/main.nix.toml"
    "xdg/ing.ovenl.swirl/shortcuts.nix.toml"
  ];
assert !(overridden.services.swirl.package.enableSessionAutostart);
assert (unit overridden).serviceConfig.ExecStart == (unit enabled).serviceConfig.ExecStart;
assert
  (unit enabled).restartTriggers
  == map (name: enabled.environment.etc.${name}.source) (files enabled);
assert
  (unit custom).unitConfig.X-Restart-Triggers != (unit relabeled).unitConfig.X-Restart-Triggers;
assert builtins.elem pkgs.hello custom.environment.systemPackages;
assert (unit custom).serviceConfig.ExecStart == "${pkgs.hello}/bin/swirld";
assert builtins.elem "SWIRL_GAMEPAD=1" (unit custom).serviceConfig.Environment;
assert
  files custom == [
    "xdg/ing.ovenl.swirl/config.nix.toml"
    "xdg/ing.ovenl.swirl/menus/work.nix.toml"
    "xdg/ing.ovenl.swirl/shortcuts.nix.toml"
  ];
{
  target = (unit enabled).wantedBy;
  inherit (package) pname;
  managed = files custom;
  shortcuts = custom.environment.etc."xdg/ing.ovenl.swirl/shortcuts.nix.toml".source;
}
