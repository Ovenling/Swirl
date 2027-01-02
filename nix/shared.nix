# One typed menu format, validator and user service for both module systems.
{
  cfg,
  lib,
  pkgs,
  crane,
  appRevision,
  defaultMenus,
  sessionTarget,
}:
let
  themeNumbers = {
    itemRadius = {
      lua = "item_radius";
      min = 16;
      max = 64;
    };
    centerRadius = {
      lua = "center_radius";
      min = 8;
      max = 56;
    };
    iconSize = {
      lua = "icon_size";
      min = 8;
      max = 64;
    };
    labelSize = {
      lua = "label_size";
      min = 8;
      max = 24;
    };
    labelWidth = {
      lua = "label_width";
      min = 32;
      max = 240;
    };
    labelGap = {
      lua = "label_gap";
      min = 0;
      max = 32;
    };
    borderWidth = {
      lua = "border_width";
      min = 0;
      max = 6;
    };
    selectedBorderWidth = {
      lua = "selected_border_width";
      min = 0;
      max = 8;
    };
  };
  themeColors = {
    background = "background";
    item = "item";
    border = "border";
    selectedItem = "selected_item";
    selectedBorder = "selected_border";
    text = "text";
    selectedText = "selected_text";
    icon = "icon";
    selectedIcon = "selected_icon";
    center = "center";
    centerBorder = "center_border";
    connector = "connector";
    shadow = "shadow";
  };
  themeGradients = {
    background = "background";
    item = "item";
    selectedItem = "selected_item";
    center = "center";
  };
  gradientType = lib.types.submodule (
    { config, ... }: {
      options = {
        type = lib.mkOption {
          type = lib.types.enum [
            "linear"
            "radial"
            "solid"
          ];
          default = "linear";
          description = "Linear or radial fill. Solid uses the palette color, including when a global gradient would otherwise be inherited.";
        };
        angle = lib.mkOption {
          type = lib.types.addCheck lib.types.number (value: value >= 0 && value <= 360);
          default = 0;
          description = "Clockwise angle from the inline axis. In item space, 0 goes outward and 90 goes clockwise around the menu. Ignored for radial fills.";
        };
        space = lib.mkOption {
          type = lib.types.enum [
            "screen"
            "item"
          ];
          default = "screen";
          description = "Screen uses right/down axes; item rotates the inline/outward and block/clockwise axes with each item or back button.";
        };
        origin = lib.mkOption {
          type = lib.types.nullOr (
            lib.types.submodule {
              options = lib.genAttrs [ "inline" "block" ] (
                name:
                lib.mkOption {
                  type = lib.types.addCheck lib.types.number (value: value >= 0 && value <= 1);
                  default = 0.5;
                  description = "Gradient origin along the ${name} axis: 0 is the near edge, 0.5 the center, and 1 the far edge.";
                }
              );
            }
          );
          default = null;
          description = "Starting point in normalized gradient coordinates. Null starts linear gradients at the edge and radial gradients at the center.";
        };
      }
      // lib.genAttrs [ "from" "to" ] (
        name:
        lib.mkOption {
          type = lib.types.nullOr (
            lib.types.addCheck lib.types.str (
              value: builtins.match "#[0-9a-fA-F]{6}([0-9a-fA-F]{2})?" value != null
            )
          );
          default = if config.type == "solid" then null else throw "Swirl gradients require a ${name} color.";
          description = "${name} stop as #RRGGBB or #RRGGBBAA, including opacity.";
        }
      );
    }
  );
  themeType =
    inheritGlobal:
    lib.types.submodule {
      options = {
        preset = lib.mkOption {
          type = lib.types.nullOr (
            lib.types.enum [
              "classic"
              "round"
              "hex"
              "donut"
              "pie"
              "clean"
            ]
          );
          default = if inheritGlobal then null else "classic";
          description = "Menu appearance. Classic retains connected circles; Pie fills equal angular cells and fits custom angles as closely as possible.";
        };
        labels = lib.mkOption {
          type = lib.types.nullOr (
            lib.types.enum [
              "center"
              "below"
              "side"
              "none"
            ]
          );
          default = null;
          description = "Item label placement: center for Classic, below for other presets by default. Side labels face outward with text-sized icons; none hides all names.";
        };
        colors = lib.mkOption {
          type = lib.types.submodule {
            options = lib.mapAttrs (
              name: _:
              lib.mkOption {
                type = lib.types.nullOr (
                  lib.types.addCheck lib.types.str (
                    value: builtins.match "#[0-9a-fA-F]{6}([0-9a-fA-F]{2})?" value != null
                  )
                );
                default = null;
                description = "Override the ${name} color with #RRGGBB or #RRGGBBAA. Null uses the preset; background defaults to transparent.";
              }
            ) themeColors;
          };
          default = { };
          description = "Optional palette overrides. Icon colors tint monochrome artwork; multicolor logos and emoji retain their colors.";
        };
        gradients = lib.mkOption {
          type = lib.types.submodule {
            options = lib.mapAttrs (
              name: _:
              lib.mkOption {
                type = lib.types.nullOr gradientType;
                default = null;
                apply =
                  value:
                  if value == null then
                    null
                  else if value.type == "solid" then
                    { type = "solid"; }
                  else if value.from == null || value.to == null then
                    throw "Swirl gradients require from and to colors."
                  else if value.type == "radial" then
                    builtins.removeAttrs value [ "angle" ]
                  else
                    value;
                description = "Optional ${name} gradient; replaces its solid fill. Null retains the palette color.";
              }
            ) themeGradients;
          };
          default = { };
          description = "Transparent linear or radial gradients for the background, items, selection, and center.";
        };
        connections = lib.mkOption {
          type = lib.types.nullOr lib.types.bool;
          default = null;
          description = "Draw connecting lines between menu nodes. Enabled by default only in Classic.";
        };
        shadows = lib.mkOption {
          type = lib.types.nullOr lib.types.bool;
          default = null;
          description = "Draw item shadows. Enabled by default only in Classic.";
        };
      }
      // lib.mapAttrs (
        name: spec:
        lib.mkOption {
          type = lib.types.nullOr (
            lib.types.addCheck lib.types.number (value: value >= spec.min && value <= spec.max)
          );
          default = null;
          description = "Override ${name} in logical pixels (${toString spec.min}–${toString spec.max}). Null uses the preset. This does not change input thresholds or item angles.";
        }
      ) themeNumbers;
    };
  inputStepType = lib.types.submodule {
    options = {
      type = lib.mkOption {
        type = lib.types.enum [
          "hotkey"
          "keyDown"
          "keyUp"
          "delay"
          "paste"
        ];
      };
      keys = lib.mkOption {
        type = lib.types.nullOr lib.types.str;
        default = null;
        description = "Chord; paste defaults to Ctrl+v.";
      };
      key = lib.mkOption {
        type = lib.types.nullOr lib.types.str;
        default = null;
        description = "One XKB key or modifier name.";
      };
      ms = lib.mkOption {
        type = lib.types.nullOr lib.types.ints.unsigned;
        default = null;
        description = "Delay in milliseconds.";
      };
      text = lib.mkOption {
        type = lib.types.nullOr lib.types.str;
        default = null;
        description = "Exact UTF-8 clipboard text.";
      };
    };
  };
  actionType = lib.types.submodule {
    options = {
      type = lib.mkOption {
        type = lib.types.enum [
          "exec"
          "desktopEntry"
          "open"
          "hotkey"
          "macro"
          "paste"
        ];
        description = "Tagged action kind; determines which single payload field is required.";
      };
      keys = lib.mkOption {
        type = lib.types.nullOr lib.types.str;
        default = null;
        description = "Chord; paste defaults to Ctrl+v.";
      };
      text = lib.mkOption {
        type = lib.types.nullOr lib.types.str;
        default = null;
        description = "Exact UTF-8 text to paste.";
      };
      steps = lib.mkOption {
        type = lib.types.nullOr (lib.types.nonEmptyListOf inputStepType);
        default = null;
        description = "Ordered keyboard macro steps; held keys must be released.";
      };
      argv = lib.mkOption {
        type = lib.types.nullOr (lib.types.nonEmptyListOf lib.types.str);
        default = null;
        description = "Payload for exec: executable followed by its exact arguments; no shell is involved.";
      };
      id = lib.mkOption {
        type = lib.types.nullOr lib.types.str;
        default = null;
        description = "Payload for desktopEntry: the Freedesktop desktop-file ID, including its .desktop suffix.";
      };
      target = lib.mkOption {
        type = lib.types.nullOr lib.types.str;
        default = null;
        description = "Payload for open: an absolute local path or URI passed to the desktop default handler.";
      };
    };
  };
  centerOption = lib.mkOption {
    type = lib.types.nullOr (lib.types.submodule {
      options = {
        id = lib.mkOption { type = lib.types.str; };
        label = lib.mkOption { type = lib.types.str; };
        icon = lib.mkOption {
          type = lib.types.nullOr lib.types.str;
          default = null;
        };
        action = lib.mkOption { type = actionType; };
      };
    });
    default = null;
    description = "Optional center action confirmed by click or release.";
  };
  itemType = lib.types.submodule {
    options = {
      id = lib.mkOption {
        type = lib.types.str;
        description = "Stable item identifier.";
      };
      label = lib.mkOption {
        type = lib.types.str;
        description = "Human-readable item label.";
      };
      shortcut = lib.mkOption {
        type = lib.types.nullOr lib.types.str;
        default = null;
        description = "Menu-local activation key: one printable non-digit character or F1-F35. ASCII letters are case-insensitive. Must be unique among siblings; navigation keys are reserved.";
      };
      angle = lib.mkOption {
        type = lib.types.nullOr (lib.types.addCheck lib.types.number (value: value >= 0 && value < 360));
        default = null;
        description = "Fixed angle in degrees clockwise from the right (0), down (90), left (180), up (270). Unset items fill available gaps automatically.";
      };
      icon = lib.mkOption {
        type = lib.types.nullOr lib.types.str;
        default = null;
        description = "Optional icon-theme name, lucide: icon name, absolute SVG/PNG path, emoji: sequence, embedded image data URI, or HTTP(S) SVG/PNG URL.";
      };
      action = lib.mkOption {
        type = lib.types.nullOr actionType;
        default = null;
        description = "Leaf action performed after this item is selected and the overlay is hidden; mutually exclusive with children.";
      };
      center = centerOption;
      children = lib.mkOption {
        type = lib.types.nullOr (lib.types.nonEmptyListOf itemType);
        default = null;
        description = "Clockwise child items for a branch; mutually exclusive with action.";
      };
    };
  };
  conditionType = lib.types.submodule {
    options = {
      application = lib.mkOption {
        type = lib.types.nullOr lib.types.str;
        default = null;
        description = "Case-sensitive whole-string application class glob (* and ?).";
      };
      windowTitle = lib.mkOption {
        type = lib.types.nullOr lib.types.str;
        default = null;
        description = "Case-sensitive whole-string active window title glob (* and ?).";
      };
      screenRegion = lib.mkOption {
        default = null;
        description = "Pointer region in fractions of its monitor's logical size; all bounds must fit within 0..1.";
        type = lib.types.nullOr (
          lib.types.submodule {
            options = {
              x = lib.mkOption { type = lib.types.number; };
              y = lib.mkOption { type = lib.types.number; };
              width = lib.mkOption { type = lib.types.number; };
              height = lib.mkOption { type = lib.types.number; };
              output = lib.mkOption {
                type = lib.types.nullOr lib.types.str;
                default = null;
                description = "Optional exact monitor connector name.";
              };
            };
          }
        );
      };
    };
  };
  menuType = lib.types.submodule {
    options = {
      when = lib.mkOption {
        type = lib.types.nullOr conditionType;
        default = null;
        description = "All supplied conditions must match. Default-menu activation chooses the first matching conditional menu in list order.";
      };
      behavior = lib.mkOption {
        default = { };
        description = "Opt-in menu positioning and input modes.";
        type = lib.types.submodule {
          options = {
            centered = lib.mkEnableOption "opening at the output center";
            anchored = lib.mkEnableOption "keeping submenus at the opening position (return to the center between rings)";
            releaseToActivate = lib.mkEnableOption "activation of the selected leaf when the opening shortcut is released";
            clickRequired = lib.mkEnableOption "explicit click or Enter confirmation for leaf actions";
            hover = lib.mkEnableOption "hover navigation and leaf activation without holding a button";
          };
        };
      };
      theme = lib.mkOption {
        type = lib.types.nullOr (themeType true);
        default = null;
        description = "Per-menu appearance overrides. Omitted options inherit the global theme.";
      };
      id = lib.mkOption {
        # IDs become file names in both the user's home and /etc/xdg.
        type = lib.types.addCheck (lib.types.strMatching "[a-zA-Z0-9][a-zA-Z0-9._-]{0,63}") (
          id: !lib.hasSuffix ".nix" id
        );
        description = "Stable menu identifier of up to 64 ASCII letters, digits, periods, underscores and hyphens. Start with a letter or digit. The .nix suffix is reserved for managed files.";
      };
      label = lib.mkOption {
        type = lib.types.str;
        description = "Human-readable menu label.";
      };
      center = centerOption;
      items = lib.mkOption {
        type = lib.types.nonEmptyListOf itemType;
        description = "Clockwise items, with index zero centered to the right.";
      };
    };
  };
  presentFields = value: names: builtins.filter (name: value.${name} != null) names;
  validInputStep =
    step:
    let
      fields = presentFields step [
        "key"
        "keys"
        "ms"
        "text"
      ];
    in
    if step.type == "hotkey" then
      fields == [ "keys" ]
    else if step.type == "keyDown" || step.type == "keyUp" then
      fields == [ "key" ]
    else if step.type == "delay" then
      fields == [ "ms" ] && step.ms <= 30000
    else
      fields == [ "text" ]
      ||
        fields == [
          "keys"
          "text"
        ];
  validActionShape =
    action:
    let
      fields = presentFields action [
        "argv"
        "id"
        "keys"
        "steps"
        "target"
        "text"
      ];
    in
    if action.type == "exec" then
      fields == [ "argv" ]
    else if action.type == "desktopEntry" then
      fields == [ "id" ]
    else if action.type == "open" then
      fields == [ "target" ]
    else if action.type == "hotkey" then
      fields == [ "keys" ]
    else if action.type == "macro" then
      fields == [ "steps" ] && builtins.length action.steps <= 128 && lib.all validInputStep action.steps
    else
      fields == [ "text" ]
      ||
        fields == [
          "keys"
          "text"
        ];
  validItemShape =
    item:
    let
      hasAction = item.action != null;
      hasChildren = item.children != null;
    in
    hasAction != hasChildren
    && (item.center == null || hasChildren)
    && (item.children == null || lib.all validItemShape item.children);
  validItemActions =
    item:
    (item.center == null || validActionShape item.center.action)
    && (item.action == null || validActionShape item.action)
    && (item.children == null || lib.all validItemActions item.children);
  validConditions =
    c:
    c == null
    || (
      (c.application != null || c.windowTitle != null || c.screenRegion != null)
      && lib.all (p: p == null || (builtins.stringLength p > 0 && builtins.stringLength p <= 512)) [
        c.application
        c.windowTitle
      ]
      && (
        c.screenRegion == null
        || (
          let
            r = c.screenRegion;
          in
          r.x >= 0
          && r.y >= 0
          && r.width > 0
          && r.height > 0
          && r.x + r.width <= 1
          && r.y + r.height <= 1
          && (
            r.output == null || (builtins.stringLength r.output > 0 && builtins.stringLength r.output <= 512)
          )
        )
      )
    );
  cleanToml =
    value:
    if builtins.isAttrs value then
      lib.mapAttrs (_: cleanToml) (lib.filterAttrs (_: v: v != null) value)
    else if builtins.isList value then
      map cleanToml value
    else
      value;
  tomlFormat = pkgs.formats.toml { };
  shortcutSettings = cfg.settings.globalShortcuts;
  generatedShortcuts = tomlFormat.generate "swirl-shortcuts.nix.toml" {
    bindings =
      map (shortcut: {
        inherit shortcut;
        inherit (shortcutSettings) hold;
      }) shortcutSettings.show
      ++ map (shortcut: {
        inherit shortcut;
        drag = true;
      }) shortcutSettings.drag;
  };
  generatedSettings = tomlFormat.generate "swirl-config.nix.toml" (
    cleanToml (
      (builtins.removeAttrs cfg.settings [
        "menus"
        "globalShortcuts"
      ])
      // {
        schemaVersion = 1;
        menuOrder = map (menu: menu.id) cfg.settings.menus;
      }
    )
  );
  swirlCli = lib.escapeShellArg "${cfg.package}/bin/swirl";
  waitForSwirld = pkgs.writeShellScript "wait-for-swirld" ''
    for _ in {1..100}; do
      if ${pkgs.coreutils}/bin/kill -0 "$MAINPID" 2>/dev/null \
        && ${swirlCli} status >/dev/null 2>&1; then
        exit 0
      fi
      ${pkgs.coreutils}/bin/sleep 0.05
    done
    exit 1
  '';
  stopSwirld = pkgs.writeShellScript "stop-swirld" ''
    if [ -z "''${MAINPID:-}" ] || ! ${pkgs.coreutils}/bin/kill -0 "$MAINPID" 2>/dev/null; then
      exit 0
    fi
    if ! ${swirlCli} quit; then
      exit 0
    fi
    while ${pkgs.coreutils}/bin/kill -0 "$MAINPID" 2>/dev/null; do
      ${pkgs.coreutils}/bin/sleep 0.05
    done
  '';
in
{
  options = {
    enable = lib.mkEnableOption "the Swirl daemon";
    gamepad.enable = lib.mkEnableOption "gamepad navigation and the Start-button menu binding";
    package = lib.mkOption {
      type = lib.types.package;
      default = pkgs.callPackage ./package.nix {
        inherit appRevision;
        craneLib = crane.mkLib pkgs;
        withGnome = cfg.gnome.enable;
        enableSessionAutostart = false;
      };
      apply =
        package:
        # The module attaches its generated unit to the selected desktop target.
        if (package.enableSessionAutostart or false) && package ? override then
          package.override { enableSessionAutostart = false; }
        else
          package;
      defaultText = lib.literalExpression ''
        pkgs.callPackage ./nix/package.nix {
          craneLib = crane.mkLib pkgs;
          withGnome = config.services.swirl.gnome.enable;
          enableSessionAutostart = false;
        }
      '';
      description = "The Swirl package to install and run.";
    };

    gnome = {
      enable = lib.mkEnableOption "the optional GNOME Shell 50 adapter and companion extension";
      package = lib.mkOption {
        type = lib.types.package;
        default = pkgs.callPackage ./gnome-extension.nix { };
        description = "The Swirl GNOME Shell extension to install. The daemon package must include the gnome feature.";
      };
    };

    configFile = lib.mkOption {
      type = lib.types.nullOr lib.types.path;
      default = null;
      description = "Temporarily disabled. Configure declarative TOML menus with settings instead.";
    };

    settings = lib.mkOption {
      type = lib.types.nullOr (
        lib.types.submodule {
          options = {
            globalShortcuts = lib.mkOption {
              type = lib.types.submodule {
                options = {
                  show = lib.mkOption {
                    type = lib.types.listOf lib.types.str;
                    default = [ "Ctrl+Alt+Space" ];
                    description = "Open the default menu on X11 or Wayland compositors with xx-hotkey-v1.";
                  };
                  hold = lib.mkOption {
                    type = lib.types.bool;
                    default = false;
                    description = "Hold the default menu trigger and release to choose an item.";
                  };
                  drag = lib.mkOption {
                    type = lib.types.listOf lib.types.str;
                    default = [ ];
                    description = "Open the file drag menu.";
                  };
                };
              };
              default = { };
              description = "Application-managed keyboard shortcuts, independent of desktop bindings.";
            };
            defaultMenu = lib.mkOption {
              type = lib.types.str;
              default = "main";
              description = "Menu opened by the global shortcut.";
            };
            theme = lib.mkOption {
              type = themeType false;
              default = { };
              description = "Menu visual theme settings.";
            };
            interaction = lib.mkOption {
              type = lib.types.submodule {
                options = {
                  deadZonePx = lib.mkOption {
                    type = lib.types.number;
                    default = 26;
                    description = "Legacy geometry radius, also used for center visuals; must be below 38. Pointer grabbing starts at 50% of the actual item radius.";
                  };
                  selectionRadiusPx = lib.mkOption {
                    type = lib.types.number;
                    default = 58;
                    description = "Reserved intended item-center radius in logical pixels; must lie between the dead-zone and submenu radii.";
                  };
                  submenuRadiusPx = lib.mkOption {
                    type = lib.types.number;
                    default = 86;
                    description = "Legacy geometry radius. Marking and click activation now require 100% of the actual item radius.";
                  };
                  hysteresisDegrees = lib.mkOption {
                    type = lib.types.number;
                    default = 5;
                    description = "Angular margin retained around the selected sector.";
                  };
                  stickyTapMs = lib.mkOption {
                    type = lib.types.ints.between 0 2000;
                    default = 0;
                    description = "Portal shortcut taps at or below this duration latch the menu open; zero keeps hold-to-steer only.";
                  };
                };
              };
              default = { };
              description = "Pointer interaction tuning.";
            };
            menus = lib.mkOption {
              type = lib.types.nonEmptyListOf menuType;
              default = defaultMenus;
              description = "Configured radial menu trees.";
            };
          };
        }
      );
      default = { };
      description = "Strict schema-v1 radial menu configuration.";
    };
  };

  assertions = [
    {
      assertion = cfg.configFile == null && cfg.settings != null;
      message = "Swirl Lua support is disabled; use services.swirl.settings for TOML menus.";
    }
    {
      assertion = cfg.settings == null || lib.all (menu: validConditions menu.when) cfg.settings.menus;
      message = "Swirl menu conditions require at least one field, nonempty patterns of at most 512 bytes, and positive screen regions within 0..1.";
    }
    {
      assertion = cfg.settings == null || lib.allUnique (map (menu: menu.id) cfg.settings.menus);
      message = "Swirl managed menu IDs must be unique.";
    }
    {
      assertion =
        cfg.settings == null || lib.all (menu: lib.all validItemShape menu.items) cfg.settings.menus;
      message = "Every services.swirl menu item must define exactly one of action or non-empty children, recursively.";
    }
    {
      assertion =
        cfg.settings == null
        || lib.all (
          menu:
          (menu.center == null || validActionShape menu.center.action)
          && lib.all validItemActions menu.items
        ) cfg.settings.menus;
      message = "Every services.swirl action must have exactly the fields required by its type, including valid keyboard macro step shapes.";
    }
  ];
  packages = [ cfg.package ] ++ lib.optional cfg.gnome.enable cfg.gnome.package;
  managedFiles = lib.optionalAttrs (cfg.settings != null) (
    {
      "ing.ovenl.swirl/config.nix.toml".source = generatedSettings;
      "ing.ovenl.swirl/shortcuts.nix.toml".source = generatedShortcuts;
    }
    // builtins.listToAttrs (
      map (menu: {
        name = "ing.ovenl.swirl/menus/${menu.id}.nix.toml";
        value.source = tomlFormat.generate "swirl-menu-${menu.id}.nix.toml" (cleanToml menu);
      }) cfg.settings.menus
    )
  );

  unit = {
    Unit = {
      Description = "Swirl daemon";
      PartOf = [ sessionTarget ];
      ConditionEnvironment = [
        "|WAYLAND_DISPLAY"
        "|DISPLAY"
        "XDG_RUNTIME_DIR"
      ];
      Wants = [ "xdg-desktop-portal.service" ];
      After = [
        sessionTarget
        "xdg-desktop-portal.service"
      ];
      StartLimitIntervalSec = 30;
      StartLimitBurst = 5;
    };

    Service = {
      Type = "exec";
      Environment = lib.optional cfg.gamepad.enable "SWIRL_GAMEPAD=1";
      ExecStart = "${cfg.package}/bin/swirld";
      ExecStartPost = "${waitForSwirld}";
      ExecStop = "${stopSwirld}";
      Restart = "on-failure";
      RestartSec = 2;
      TimeoutStartSec = 10;
      TimeoutStopSec = 10;
      KillMode = "process";
      Slice = "app.slice";
      SyslogIdentifier = "swirld";
    };

    Install.WantedBy = [ sessionTarget ];
  };
}
