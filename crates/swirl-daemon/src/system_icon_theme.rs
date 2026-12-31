//! Read-only desktop icon-theme detection, performed off the rendering path.
use crate::icon_catalog::{is_safe_theme_name, read_bounded_regular_file};
use async_io::Timer;
use futures_lite::future;
use std::{
    ffi::OsStr,
    path::{Path, PathBuf},
    time::Duration,
};

/// Capture the current desktop preference for this immutable icon generation.
pub(crate) fn resolve() -> String {
    let home = std::env::var_os("HOME").map(PathBuf::from);
    let mut roots = Vec::new();
    if let Some(root) = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .or_else(|| {
            home.filter(|path| path.is_absolute())
                .map(|home| home.join(".config"))
        })
    {
        roots.push(root);
    }
    let directories = std::env::var_os("XDG_CONFIG_DIRS").unwrap_or_else(|| "/etc/xdg".into());
    for root in std::env::split_paths(&directories)
        .take(64)
        .filter(|path| path.is_absolute())
    {
        if !roots.contains(&root) {
            roots.push(root);
        }
    }
    detect_with(
        &roots,
        &std::env::var("XDG_CURRENT_DESKTOP").unwrap_or_default(),
        desktop_provider,
    )
    .unwrap_or_else(|| "hicolor".into())
}

fn detect_with(
    roots: &[PathBuf],
    desktop: &str,
    provider: impl FnOnce() -> Option<String>,
) -> Option<String> {
    let desktops: Vec<_> = desktop.split(':').collect();
    if desktops.iter().any(|name| name.eq_ignore_ascii_case("KDE"))
        && let Some(theme) = preference(roots, &[("kdeglobals", "Icons", "Theme")])
    {
        return Some(theme);
    }
    let gtk = || {
        preference(
            roots,
            &[
                ("gtk-4.0/settings.ini", "Settings", "gtk-icon-theme-name"),
                ("gtk-3.0/settings.ini", "Settings", "gtk-icon-theme-name"),
            ],
        )
    };
    let provider = || provider().filter(|name| is_safe_theme_name(name));
    if desktops
        .iter()
        .any(|name| name.eq_ignore_ascii_case("GNOME"))
    {
        return provider().or_else(gtk);
    }
    gtk()
        .or_else(|| {
            preference(
                roots,
                &[
                    ("qt6ct/qt6ct.conf", "Appearance", "icon_theme"),
                    ("qt5ct/qt5ct.conf", "Appearance", "icon_theme"),
                ],
            )
        })
        .or_else(provider)
}

fn preference(roots: &[PathBuf], files: &[(&str, &str, &str)]) -> Option<String> {
    for root in roots {
        for &(file, section, key) in files {
            if let Some(theme) = ini_theme(&root.join(file), section, key) {
                return Some(theme);
            }
        }
    }
    None
}

fn ini_theme(path: &Path, section: &str, key: &str) -> Option<String> {
    let bytes = read_bounded_regular_file(path).ok()?;
    let source = std::str::from_utf8(&bytes).ok()?;
    let mut current_section = "";
    let mut value = None;
    for line in source.lines().map(str::trim) {
        if line.starts_with(['#', ';']) {
            continue;
        }
        if let Some(name) = line
            .strip_prefix('[')
            .and_then(|line| line.strip_suffix(']'))
        {
            current_section = name;
        } else if current_section == section
            && let Some((name, theme)) = line.split_once('=')
            && name.trim() == key
        {
            let theme = theme.trim();
            value = is_safe_theme_name(theme).then(|| theme.to_owned());
        }
    }
    value
}

fn desktop_provider() -> Option<String> {
    // Portal access is read-only and bounded; its GTK backend can expose the
    // GNOME preference even outside GNOME. Other backends may omit that key.
    let portal = future::block_on(future::race(portal_theme(), async {
        Timer::after(Duration::from_millis(400)).await;
        None
    }));
    portal.or_else(|| {
        let bytes = crate::context_providers::bounded_output(
            OsStr::new("gsettings"),
            &["get", "org.gnome.desktop.interface", "icon-theme"],
            Duration::from_millis(250),
        )?;
        let text = std::str::from_utf8(&bytes).ok()?.trim();
        let name = text.strip_prefix('\'')?.strip_suffix('\'')?;
        is_safe_theme_name(name).then(|| name.to_owned())
    })
}

async fn portal_theme() -> Option<String> {
    let connection = zbus::Connection::session().await.ok()?;
    let proxy = zbus::Proxy::new(
        &connection,
        "org.freedesktop.portal.Desktop",
        "/org/freedesktop/portal/desktop",
        "org.freedesktop.portal.Settings",
    )
    .await
    .ok()?;
    // ReadOne has one variant layer; the older Read method nests variants.
    let arguments = ("org.gnome.desktop.interface", "icon-theme");
    let value = match proxy
        .call::<_, _, zbus::zvariant::OwnedValue>("ReadOne", &arguments)
        .await
    {
        Ok(value) => value,
        Err(_) => proxy
            .call::<_, _, zbus::zvariant::OwnedValue>("Read", &arguments)
            .await
            .ok()?,
    };
    let name = value.downcast_ref::<&str>().ok()?;
    is_safe_theme_name(name).then(|| name.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    struct Directory(PathBuf);
    impl Directory {
        fn new() -> Self {
            let path =
                std::env::temp_dir().join(format!("swirl-system-theme-{}", uuid::Uuid::new_v4()));
            std::fs::create_dir_all(&path).unwrap();
            Self(path)
        }
        fn write(&self, name: &str, text: &str) {
            let path = self.0.join(name);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        }
    }
    impl Drop for Directory {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    #[test]
    fn desktop_preferences_choose_the_active_toolkit_and_user_override() {
        let user = Directory::new();
        let system = Directory::new();
        user.write(
            "gtk-3.0/settings.ini",
            "[Settings]\ngtk-icon-theme-name=Papirus-Dark\n",
        );
        user.write("kdeglobals", "[Icons]\nTheme=breeze-dark\n");
        system.write(
            "gtk-4.0/settings.ini",
            "[Settings]\ngtk-icon-theme-name=SystemTheme\n",
        );
        let roots = [user.0.clone(), system.0.clone()];
        assert_eq!(
            detect_with(&roots, "Hyprland", || Some("Adwaita".into())).as_deref(),
            Some("Papirus-Dark")
        );
        assert_eq!(
            detect_with(&roots, "KDE", || Some("Adwaita".into())).as_deref(),
            Some("breeze-dark")
        );
        assert_eq!(
            detect_with(&roots, "GNOME", || Some("Adwaita".into())).as_deref(),
            Some("Adwaita")
        );
    }
    #[test]
    fn missing_or_unsafe_preferences_use_the_provider_or_fallback() {
        let dir = Directory::new();
        dir.write("gtk-4.0/settings.ini", "[Other]\ngtk-icon-theme-name=WrongSection\n[Settings]\ngtk-icon-theme-name=../unsafe\n");
        assert_eq!(
            detect_with(std::slice::from_ref(&dir.0), "sway", || Some(
                "breeze-dark".into()
            ))
            .as_deref(),
            Some("breeze-dark")
        );
        assert_eq!(
            detect_with(std::slice::from_ref(&dir.0), "sway", || Some(
                "/private/theme".into()
            )),
            None
        );
        assert_eq!(
            detect_with(std::slice::from_ref(&dir.0), "sway", || None),
            None
        );
        dir.write("qt6ct/qt6ct.conf", "[Appearance]\nicon_theme=Papirus\n");
        assert_eq!(
            detect_with(std::slice::from_ref(&dir.0), "Hyprland", || None).as_deref(),
            Some("Papirus")
        );
    }
}
