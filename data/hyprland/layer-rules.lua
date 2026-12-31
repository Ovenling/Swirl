-- Swirl animates its own menu; keep compositor layer animations out of the way.
hl.layer_rule {
    name = "swirl-menu-no-animation",
    match = { namespace = "^swirl$" },
    no_anim = true,
}

hl.layer_rule {
    name = "swirl-blocker-no-animation",
    match = { namespace = "^swirl-blocker$" },
    no_anim = true,
}
