//! Lucide editor controls, rendered by egui's normal text pipeline.
use egui::{
    Button, Color32, FontData, FontDefinitions, FontFamily, FontId, Response, RichText, Sense, Ui,
    Widget, WidgetInfo, WidgetType,
};

const FAMILY: &str = "lucide";

pub(super) fn glyph_font(size: f32) -> FontId {
    FontId::new(size, FontFamily::Name(FAMILY.into()))
}

pub(super) fn register(fonts: &mut FontDefinitions) {
    fonts.font_data.insert(
        FAMILY.into(),
        FontData::from_static(swirl_daemon::lucide::FONT).into(),
    );
    fonts
        .families
        .insert(FontFamily::Name(FAMILY.into()), vec![FAMILY.into()]);
}

/// Codepoints from the bundled lucide-static 1.52.0 font, not system fonts.
#[derive(Clone, Copy)]
pub(super) enum Icon {
    Alert,
    Warning,
    Plus,
    Folder,
    FolderPlus,
    FilePlus,
    Menu,
    Back,
    Previous,
    Up,
    Down,
    Expand,
    Collapse,
    ZoomIn,
    ZoomOut,
    Fit,
    Image,
    Close,
    Grip,
    Copy,
    Delete,
    Palette,
    Settings,
    Reset,
    Check,
    Record,
    Stop,
    Keyboard,
    Filter,
    Eye,
    Clock,
    Automatic,
    Images,
    More,
    Star,
    Pointer,
    Search,
}

impl Icon {
    pub(super) fn glyph(self) -> char {
        match self {
            Self::Alert => '\u{e077}',
            Self::Warning => '\u{e193}',
            Self::Plus => '\u{e13d}',       // plus
            Self::Folder => '\u{e0d7}',     // folder
            Self::FolderPlus => '\u{e0d9}', // folder-plus
            Self::FilePlus => '\u{e0c9}',   // file-plus
            Self::Menu => '\u{e4b1}',       // circle-dot-dashed
            Self::Back => '\u{e048}',       // arrow-left
            Self::Previous => '\u{e06e}',   // chevron-left
            Self::Up => '\u{e04a}',         // arrow-up
            Self::Down => '\u{e042}',       // arrow-down
            Self::Expand => '\u{e06f}',     // chevron-right
            Self::Collapse => '\u{e06d}',   // chevron-down
            Self::ZoomIn => '\u{e1b6}',     // zoom-in
            Self::ZoomOut => '\u{e1b7}',    // zoom-out
            Self::Fit => '\u{e257}',        // scan
            Self::Image => '\u{e0f6}',      // image
            Self::Close => '\u{e1b2}',      // x
            Self::Grip => '\u{e0eb}',       // grip-vertical
            Self::Copy => '\u{e09e}',       // copy
            Self::Delete => '\u{e18e}',     // trash-2
            Self::Palette => '\u{e1dd}',    // palette
            Self::Settings => '\u{e245}',   // settings-2
            Self::Reset => '\u{e148}',      // rotate-ccw
            Self::Check => '\u{e06c}',      // check
            Self::Record => '\u{e076}',     // circle
            Self::Stop => '\u{e167}',       // square
            Self::Keyboard => '\u{e284}',   // keyboard
            Self::Filter => '\u{e460}',     // list-filter
            Self::Eye => '\u{e0ba}',        // eye
            Self::Clock => '\u{e087}',      // clock
            Self::Automatic => '\u{e357}',  // wand-sparkles
            Self::Images => '\u{e5c4}',     // images
            Self::More => '\u{e0b7}',       // ellipsis-vertical
            Self::Star => '\u{e176}',       // star
            Self::Pointer => '\u{e1c3}',    // mouse-pointer-2
            Self::Search => '\u{e151}',     // search
        }
    }

    pub(super) fn paint(self, painter: &egui::Painter, rect: egui::Rect, color: Color32) {
        painter.text(
            rect.center(),
            egui::Align2::CENTER_CENTER,
            self.glyph(),
            glyph_font(ovenling_ui::TOOL_ICON_SIZE),
            color,
        );
    }

    pub(super) fn text(self) -> RichText {
        RichText::new(self.glyph().to_string()).font(glyph_font(16.0))
    }

    pub(super) fn button(self, label: impl Into<String>) -> IconButton {
        let label = label.into();
        IconButton {
            button: Button::new((self.text(), label.clone())),
            label,
            tooltip: false,
            selected: None,
        }
    }

    pub(super) fn control(self, label: impl Into<String>) -> IconButton {
        IconButton {
            button: Button::new(self.text()),
            label: label.into(),
            tooltip: true,
            selected: None,
        }
    }
}

/// A standard egui button whose accessible name excludes the private-use glyph.
#[must_use]
pub(super) struct IconButton {
    button: Button<'static>,
    label: String,
    tooltip: bool,
    selected: Option<bool>,
}

impl IconButton {
    pub(super) fn stroke(mut self, stroke: egui::Stroke) -> Self {
        self.button = self.button.stroke(stroke);
        self
    }

    pub(super) fn fill(mut self, color: Color32) -> Self {
        self.button = self.button.fill(color);
        self
    }

    pub(super) fn small(mut self) -> Self {
        self.button = self.button.small();
        self
    }

    pub(super) fn frame(mut self, frame: bool) -> Self {
        self.button = self.button.frame(frame);
        self
    }

    pub(super) fn selected(mut self, selected: bool) -> Self {
        self.button = self.button.selected(selected);
        self.selected = Some(selected);
        self
    }

    pub(super) fn sense(mut self, sense: Sense) -> Self {
        self.button = self.button.sense(sense);
        self
    }
}

impl Widget for IconButton {
    fn ui(self, ui: &mut Ui) -> Response {
        let response = ui.add(self.button);
        response.widget_info(|| match self.selected {
            Some(selected) => {
                WidgetInfo::selected(WidgetType::Button, ui.is_enabled(), selected, &self.label)
            }
            None => WidgetInfo::labeled(WidgetType::Button, ui.is_enabled(), &self.label),
        });
        if self.tooltip {
            response.on_hover_text(self.label)
        } else {
            response
        }
    }
}
