// Shared by the Wayland, X11 and Win32 hosts. Keep the renderer and preview in lockstep.
const MAX_WEDGE_LABEL_ITEMS: usize = 8;
const WEDGE_LABEL_FONT_SIZE: f32 = 11.0;
const CALLOUT_LABEL_FONT_SIZE: f32 = 13.0;
// Includes enough room for a readable ellipsized selection while keeping the
// capsule clear of the dense ring's innermost icon edge.
const CALLOUT_LABEL_MAX_WIDTH: f32 = 96.0;
const BREADCRUMB_LABEL_FONT_SIZE: f32 = 8.0;
const BREADCRUMB_LABEL_MAX_WIDTH: f32 = 26.0;

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(crate) enum FileLabels {
    #[default]
    None,
    Chooser,
    Action(Arc<str>),
}

struct PreparedMenuLabels {
    menu: Arc<MenuSnapshot>,
    path: Vec<String>,
    scale: i32,
    #[cfg_attr(any(not(test),windows), allow(dead_code))]
    layout: LabelLayout,
    #[cfg_attr(any(not(test),windows), allow(dead_code))]
    item_labels: PreparedLabels,
    center_labels: PreparedLabels,
    file_labels: FileLabels,
    ring_label: PreparedLabels,
    #[cfg_attr(any(not(test),windows), allow(dead_code))]
    breadcrumb_label: PreparedLabels,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum LabelLayout {
    Wedges,
    Callout,
}

#[derive(Clone, Copy)]
struct MenuRing<'menu> {
    label: &'menu str,
    items: &'menu [MenuItem],
}

fn menu_ring<'menu>(menu: &'menu MenuSnapshot, path: &[String]) -> Option<MenuRing<'menu>> {
    let items = menu.menu.ring(path)?;
    let label = menu
        .menu
        .branch_at_path(path)
        .map_or(menu.label.as_str(), MenuItem::label);
    Some(MenuRing { label, items })
}

const fn wedge_label_max_width(item_count: usize) -> f32 {
    match item_count {
        1..=4 => 54.0,
        5..=6 => 46.0,
        _ => 38.0,
    }
}

fn prepare_menu_labels(
    renderer: &mut LabelRenderer,
    menu: &Arc<MenuSnapshot>,
    path: &[String],
    scale: i32,
) -> Result<PreparedMenuLabels, LabelRendererError> {
    prepare_menu_labels_with_selection(renderer, menu, path, scale, &FileLabels::None)
}

fn file_action_caption(item: &MenuItem, selection: &str) -> String {
    let label = item.label().trim_end_matches(['…', '.']).trim_end();
    crate::file_menus::file_label(
        if label.is_empty() { item.label() } else { label },
        &format!(" {selection}"),
    )
}

fn prepare_menu_labels_with_selection(
    renderer: &mut LabelRenderer,
    menu: &Arc<MenuSnapshot>,
    path: &[String],
    scale: i32,
    file_labels: &FileLabels,
) -> Result<PreparedMenuLabels, LabelRendererError> {
    let ring = menu_ring(menu, path).ok_or(LabelRendererError::InvalidLabels)?;
    let item_count = ring.items.len();
    let layout = if item_count <= MAX_WEDGE_LABEL_ITEMS {
        LabelLayout::Wedges
    } else {
        LabelLayout::Callout
    };
    let max_width = match layout {
        LabelLayout::Wedges => wedge_label_max_width(item_count),
        LabelLayout::Callout => CALLOUT_LABEL_MAX_WIDTH,
    };
    let font_size = match layout {
        LabelLayout::Wedges => WEDGE_LABEL_FONT_SIZE,
        LabelLayout::Callout => CALLOUT_LABEL_FONT_SIZE,
    };
    let item_text = ring
        .items
        .iter()
        .map(swirl_core::menu::MenuItem::label)
        .collect::<Vec<_>>();
    let external = matches!(
        menu.theme.labels,
        crate::theme::Labels::Below | crate::theme::Labels::Side
    );
    let item_labels = renderer.prepare_labels(
        &item_text,
        scale,
        if external {
            menu.theme.label_width
        } else {
            max_width
        },
        if external {
            menu.theme.label_size
        } else {
            font_size
        },
    )?;
    let center = menu.menu.center_at(path);
    let caption = center.map(|item| match file_labels {
        FileLabels::Action(selection) => file_action_caption(item, selection),
        _ => item.label().to_owned(),
    });
    let ring_label = renderer.prepare_center_labels(
        &[caption.as_deref().unwrap_or(ring.label)],
        scale,
        menu.theme.label_width,
        menu.theme.label_size,
    )?;
    let breadcrumb_label = renderer.prepare_labels(
        &[ring.label],
        scale,
        BREADCRUMB_LABEL_MAX_WIDTH,
        BREADCRUMB_LABEL_FONT_SIZE,
    )?;
    debug_assert_eq!(item_labels.len(), item_count);
    debug_assert_eq!(item_labels.scale(), scale);
    debug_assert_eq!(ring_label.len(), 1);
    debug_assert_eq!(breadcrumb_label.len(), 1);
    let selected_labels;
    let center_text = if let FileLabels::Action(selection) = file_labels {
        selected_labels = ring
            .items
            .iter()
            .map(|item| {
                if item.is_leaf() {
                    file_action_caption(item, selection)
                } else {
                    item.label().to_owned()
                }
            })
            .collect::<Vec<_>>();
        selected_labels
            .iter()
            .map(String::as_str)
            .collect::<Vec<_>>()
    } else {
        item_text
    };
    Ok(PreparedMenuLabels {
        menu: Arc::clone(menu),
        path: path.to_vec(),
        scale,
        layout,
        item_labels,
        center_labels: renderer.prepare_center_labels(
            &center_text,
            scale,
            menu.theme.label_width,
            menu.theme.label_size,
        )?,
        file_labels: file_labels.clone(),
        ring_label,
        breadcrumb_label,
    })
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct RadialScene {
    origin: Point,
    item_count: usize,
    dead_zone_px: f64,
    selected: Option<usize>,
    branch_mask: u32,
    depth: usize,
    parent: Option<Point>,
    rotation: f64,
}

fn branch_mask(items: &[MenuItem]) -> u32 {
    items.iter().enumerate().fold(0_u32, |mask, (index, item)| {
        if item.is_branch() {
            mask | (1_u32 << index)
        } else {
            mask
        }
    })
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
struct DamageRect {
    x: i32,
    y: i32,
    width: i32,
    height: i32,
}
