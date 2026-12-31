fn navigation_for_menu(
    pointer: Point,
    output_size: Point,
    behavior: crate::config::MenuBehavior,
    rotation: f64,
    held: bool,
) -> Navigation {
    let origin = if behavior.centered {
        Point::new(output_size.x / 2.0, output_size.y / 2.0)
    } else {
        pointer
    };
    let mut navigation = Navigation::new(origin);
    navigation.set_gesture_enabled(held && !behavior.click_required);
    navigation.set_rotation(rotation);
    navigation.set_bounds(output_size.x, output_size.y);
    navigation.set_modes(behavior.anchored, behavior.hover);
    navigation
}
