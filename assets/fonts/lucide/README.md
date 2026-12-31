# Lucide icon font

`lucide.ttf` is the unmodified official font from [`lucide-static` 1.52.0](https://www.npmjs.com/package/lucide-static/v/1.52.0).

- Source archive: https://registry.npmjs.org/lucide-static/-/lucide-static-1.52.0.tgz
- Font SHA-256: `124ecc64b91a158fc519eefdaaead89a2d9e2c39b6f9c8429c5584c93a0be451`
- License: ISC with the Feather-derived MIT subset; the complete upstream notice is in `LICENSE`.

The editor embeds this font in a dedicated egui `lucide` family. The daemon also embeds it for `lucide:<name>` menu artwork; neither needs a system-installed Lucide font. Normal text keeps its existing font.

`codepoints.json` contains all 2,130 names and aliases from this release's `font/lucide.css`, covering 1,870 distinct glyphs. The shared catalog is in `crates/swirl-daemon/src/lucide.rs`; editor controls select fixed glyphs in `crates/swirl-editor/src/ui/lucide.rs`. Update the font, catalog, and control mappings together.

Icons use egui's text sizing, atlas caching, and interaction colors. Button accessibility names and tooltips use descriptive text rather than private-use glyphs.
