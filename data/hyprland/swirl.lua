-- The daemon must be running before Hyprland can deliver this portal shortcut.
-- hl.dsp.global marks the binding for matching press and release delivery.
hl.bind(
    "SUPER + SPACE",
    hl.dsp.global("ing.ovenl.swirl:main"),
    { dont_inhibit = true }
)
