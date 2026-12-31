local swirl = require("swirl.v1")

local private_browser = os == nil and swirl.exec({ "firefox", "--private-window" })
  or swirl.exec({ "false" })

return swirl.config({
  default_menu = "main",
  interaction = {
    dead_zone_px = 26,
    selection_radius_px = 58,
    submenu_radius_px = 86,
    hysteresis_degrees = 5,
    sticky_tap_ms = 0, -- Set to e.g. 250 for tap-to-open; hold-to-steer remains the default.
  },
  menus = {
    {
      id = "main",
      label = "Main",
      -- Optional angles: 0 right, 90 down, 180 left, 270 up.
      -- Unset items fill the gaps automatically.
      items = {
        {
          id = "web",
          label = "Web",
          icon = "web-browser",
          angle = 270,
          children = {
            { id = "browser", label = "Browser", angle = 315, icon = "firefox", action = swirl.desktop_entry("firefox.desktop") },
            { id = "private-browser", label = "Private", icon = "window-new", action = private_browser },
          },
        },
        { id = "files", label = "Files", icon = "system-file-manager", action = swirl.exec({ "nautilus" }) },
        {
          id = "project",
          label = "Project",
          icon = "folder-remote",
          on_activate = function(ctx)
            if ctx.source == "portal" then
              return swirl.open("https://github.com/")
            end
            return nil
          end,
        },
        { id = "terminal", label = "Terminal", icon = "utilities-terminal", action = swirl.exec({ "ghostty" }) },
      },
    },
    {
      id = "contextual",
      label = "Contextual",
      -- A factory is evaluated on the scripting worker for every opening.
      items = function(ctx)
        local output_label = ctx.output_scale > 1 and "HiDPI output" or "Standard output"
        local items = {
          { id = "output-info", label = output_label, icon = "video-display", action = swirl.exec({ "true" }) },
        }
        if ctx.media.available then
          table.insert(items, {
            id = "media-play-pause",
            label = ctx.media.playback_status == "Playing" and "Pause" or "Play",
            icon = "media-playback-start",
            on_activate = function()
              return swirl.media.play_pause(ctx.media.player)
            end,
          })
        end
        if ctx.audio.available then
          table.insert(items, {
            id = "audio-mute",
            label = ctx.audio.muted and "Unmute" or "Mute",
            icon = "audio-volume-muted",
            on_activate = function()
              return swirl.audio.toggle_mute()
            end,
          })
        end
        return items
      end,
    },
  },
})
