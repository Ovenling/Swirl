//! Exercise the same configuration lookup used at login, without starting Wayland.
#[cfg(unix)]
use std::{fs, process::Command};

#[cfg(not(unix))]
fn main() {}

#[cfg(unix)]
fn main() {
    if std::env::args_os().nth(1).as_deref() == Some(std::ffi::OsStr::new("--check")) {
        swirl_daemon::entry::run();
        return;
    }
    check_uses_system_menus_and_writable_user_overlays_without_seeding();
}

#[cfg(unix)]
fn check_uses_system_menus_and_writable_user_overlays_without_seeding() {
    let root = std::env::temp_dir().join(format!("swirl-system-{}", uuid::Uuid::new_v4()));
    let user = root.join("user/ing.ovenl.swirl");
    let system = root.join("system/ing.ovenl.swirl");
    fs::create_dir_all(system.join("menus")).unwrap();
    fs::write(system.join("config.nix.toml"), "defaultMenu = 'main'\n").unwrap();
    fs::write(
        system.join("menus/main.nix.toml"),
        include_str!("../../../data/menus/main.toml"),
    )
    .unwrap();
    // Ordinary TOML is only meaningful in the user's writable directory.
    fs::write(system.join("menus/ignored.toml"), "invalid").unwrap();
    let isolated = |command: &mut Command| {
        command
            .env("HOME", &root)
            .env("XDG_CONFIG_HOME", root.join("user"))
            .env("XDG_CONFIG_DIRS", root.join("system"))
            .output()
            .unwrap()
    };
    let check = || isolated(Command::new(std::env::current_exe().unwrap()).arg("--check"));
    assert!(check().status.success());
    let seed = isolated(
        Command::new("sh")
            .arg(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/../../packaging/seed-starter-menu.sh"
            ))
            .arg(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/../../data/menus/open-home.toml.in"
            )),
    );
    assert!(seed.status.success());
    assert!(!user.exists());

    fs::create_dir_all(user.join("menus")).unwrap();
    fs::write(user.join("menus/main.toml"), "label = 'Personal'\n").unwrap();
    assert!(check().status.success());
    fs::write(user.join("config.toml"), "defaultMenu = 'missing'\n").unwrap();
    assert!(!check().status.success());
    fs::remove_file(user.join("config.toml")).unwrap();

    // A Home Manager library selects its own base, even if the system base is broken.
    fs::write(user.join("config.nix.toml"), "defaultMenu = 'main'\n").unwrap();
    fs::copy(
        system.join("menus/main.nix.toml"),
        user.join("menus/main.nix.toml"),
    )
    .unwrap();
    fs::write(system.join("menus/main.nix.toml"), "invalid").unwrap();
    assert!(check().status.success());
    fs::remove_dir_all(root).unwrap();
}
