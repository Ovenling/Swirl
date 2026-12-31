//! Daemon startup.
use std::ffi::{OsStr, OsString};
use std::path::PathBuf;

const ACTION_PROBE_ARGUMENT: &str = "--action-probe";

/// Run the daemon or handle its command-line checks.
pub fn run() {
    let arguments = std::env::args_os().skip(1).collect::<Vec<_>>();
    if is_action_probe(arguments.clone()) {
        return;
    }
    if let Some(check) = check_request(&arguments) {
        let path = match check {
            CheckRequest::Path(path) => path,
            CheckRequest::Default => match crate::config::config_path() {
                Ok(path) => path,
                Err(error) => {
                    eprintln!("swirld: {error}");
                    std::process::exit(1);
                }
            },
        };
        match crate::script::check(&path) {
            Ok(()) => {
                println!("configuration is valid");
                return;
            }
            Err(error) => {
                eprintln!("swirld: configuration is invalid ({})", error.log_reason());
                std::process::exit(1);
            }
        }
    }

    if let Err(error) = crate::runtime::run() {
        eprintln!("swirld: {error}");
        std::process::exit(1);
    }
}

pub(crate) fn tray() -> ovenling_tray::Tray {
    use ovenling_tray::{Action, Tray, launch};
    Tray::start(
        "Swirl",
        "ing.ovenl.swirl",
        "Show menu",
        include_bytes!("../../../assets/icons/hicolor/32x32/apps/ing.ovenl.swirl.png"),
        |action| match action {
            Action::Primary => launch("swirl", &["show"], action),
            Action::Settings | Action::About => launch("swirl-editor", &[], action),
            Action::Quit => launch("swirl", &["quit"], action),
        },
    )
}

enum CheckRequest {
    Default,
    Path(PathBuf),
}

fn check_request(arguments: &[OsString]) -> Option<CheckRequest> {
    match arguments {
        [flag] if flag == "--check" => Some(CheckRequest::Default),
        [flag, path] if flag == "--check" => Some(CheckRequest::Path(PathBuf::from(path))),
        _ => None,
    }
}

fn is_action_probe(arguments: impl IntoIterator<Item = OsString>) -> bool {
    let mut arguments = arguments.into_iter();
    arguments.next().as_deref() == Some(OsStr::new(ACTION_PROBE_ARGUMENT))
        && arguments.next().is_none()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn action_probe_requires_its_exact_private_argument() {
        assert!(is_action_probe([OsString::from(ACTION_PROBE_ARGUMENT)]));
        assert!(!is_action_probe([]));
        assert!(!is_action_probe([OsString::from("--help")]));
        assert!(!is_action_probe([
            OsString::from(ACTION_PROBE_ARGUMENT),
            OsString::from("unexpected"),
        ]));
    }

    #[test]
    fn check_accepts_default_or_one_explicit_path_only() {
        assert!(matches!(
            check_request(&[OsString::from("--check")]),
            Some(CheckRequest::Default)
        ));
        assert!(matches!(
            check_request(&[OsString::from("--check"), OsString::from("/tmp/config.lua")]),
            Some(CheckRequest::Path(path)) if path == std::path::Path::new("/tmp/config.lua")
        ));
        assert!(check_request(&[]).is_none());
        assert!(
            check_request(&[
                OsString::from("--check"),
                OsString::from("a"),
                OsString::from("b")
            ])
            .is_none()
        );
    }
}
