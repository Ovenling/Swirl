mod startup;

use std::env;
use std::ffi::OsString;
use std::io::Read;
use std::path::PathBuf;
use std::process::ExitCode;
use std::thread;
use std::time::{Duration, Instant};

use swirl_control::{Request, Response, is_valid_menu_id, send_request};

const DEFAULT_MENU_ID: &str = "main";
const DEFAULT_DEMO_MILLISECONDS: u64 = 750;
const MAX_DEMO_MILLISECONDS: u64 = 60_000;
const DEFAULT_BENCHMARK_RUNS: u64 = 200;
const MAX_BENCHMARK_RUNS: u64 = 10_000;
const BENCHMARK_PHASE_TIMEOUT: Duration = Duration::from_secs(2);
const BENCHMARK_POLL_INTERVAL: Duration = Duration::from_millis(2);
const DMENU_CANCELLED: &str = "-1";
const USAGE: &str = "Usage:\n  swirl --dmenu [--json | --toml] [file]\n    Defaults to one choice per line. Reads stdin when no file is given.\n  swirl show [menu-id]\n    Without a menu ID, open the default menu or match an active file drag.\n    With a menu ID, target a regular or file menu. A named file menu\n    requires its rule to match the entire drag selection.\n  swirl drag\n  swirl files [--] <absolute-path-or-file-uri>...\n  swirl release <id|current>\n  swirl cancel <id|current>\n  swirl status\n  swirl quit\n  swirl demo [milliseconds] [menu]\n  swirl benchmark [runs] [menu]";

#[derive(Debug, Eq, PartialEq)]
enum Operation {
    Single(Request),
    Dmenu {
        format: DmenuFormat,
        file: Option<String>,
    },
    Demo {
        milliseconds: u64,
        menu_id: String,
    },
    Benchmark {
        runs: u64,
        menu_id: String,
    },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum DmenuFormat {
    Text,
    Json,
    Toml,
}

#[derive(Clone, Copy)]
enum ExpectedResponse {
    Shown,
    Status,
    Ok,
}

fn main() -> ExitCode {
    let arguments: Vec<OsString> = env::args_os().skip(1).collect();
    let result = match arguments.split_first() {
        Some((command, operands)) if command == "files" => run_files(operands),
        _ => arguments
            .into_iter()
            .map(|argument| {
                argument
                    .into_string()
                    .map_err(|_| "command arguments must be UTF-8".to_owned())
            })
            .collect::<Result<Vec<_>, _>>()
            .and_then(|arguments| run(&arguments)),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("swirl: {error}");
            ExitCode::FAILURE
        }
    }
}

fn run_files(operands: &[OsString]) -> Result<(), String> {
    let operands = match operands {
        [flag, rest @ ..] if flag == "--" => rest,
        _ => operands,
    };
    if operands.is_empty() {
        return Err(USAGE.to_owned());
    }
    let paths = operands
        .iter()
        .map(|operand| {
            let path = PathBuf::from(operand);
            if path.is_absolute() {
                Ok(path)
            } else {
                swirl_control::file_uris::decode_local_file_uri(operand.as_encoded_bytes())
                    .ok_or_else(|| {
                        "each file must be an absolute path or local file URI".to_owned()
                    })
            }
        })
        .collect::<Result<Vec<_>, _>>()?;
    let response = exchange_opening(&Request::Files { paths })?;
    print_response(&response);
    Ok(())
}

fn run(arguments: &[String]) -> Result<(), String> {
    match parse_arguments(arguments)? {
        Operation::Dmenu { format, file } => run_dmenu(format, file.as_deref()),
        Operation::Single(request) => {
            let expected = match request {
                Request::ShowDefault
                | Request::Show { .. }
                | Request::Drag
                | Request::Files { .. } => ExpectedResponse::Shown,
                Request::Status => ExpectedResponse::Status,
                Request::Release { .. }
                | Request::ReleaseCurrent
                | Request::Cancel { .. }
                | Request::Quit => ExpectedResponse::Ok,
            };
            let response = if matches!(expected, ExpectedResponse::Shown) {
                exchange_opening(&request)?
            } else {
                exchange(&request, expected)?
            };
            print_response(&response);
            Ok(())
        }
        Operation::Demo {
            milliseconds,
            menu_id,
        } => run_demo(milliseconds, menu_id),
        Operation::Benchmark { runs, menu_id } => run_benchmark(runs, &menu_id),
    }
}

fn run_dmenu(format: DmenuFormat, file: Option<&str>) -> Result<(), String> {
    let input: Box<dyn Read> = match file {
        Some(path) => Box::new(std::fs::File::open(path).map_err(|error| error.to_string())?),
        None => Box::new(std::io::stdin()),
    };
    let mut bytes = Vec::new();
    input
        .take((swirl_control::MAX_DMENU_BYTES + 1) as u64)
        .read_to_end(&mut bytes)
        .map_err(|error| error.to_string())?;
    if bytes.len() > swirl_control::MAX_DMENU_BYTES {
        return Err("menu exceeds 64 KiB".into());
    }
    let menu = DmenuInput::parse(format, &bytes)?;
    match startup::send_opening_request(|| swirl_control::send_dmenu(&menu.json))? {
        Response::Ok { text } if text == DMENU_CANCELLED || is_valid_menu_id(&text) => {
            let selection = match (menu.choices.as_deref(), text.as_str()) {
                (Some(choices), id) if id != DMENU_CANCELLED => id
                    .parse::<usize>()
                    .ok()
                    .and_then(|index| choices.get(index).copied())
                    .ok_or("unexpected dmenu selection")?,
                (_, id) => id,
            };
            println!("{selection}");
            Ok(())
        }
        Response::Error { code, message } => Err(format!("{code}: {message}")),
        _ => Err("unexpected dmenu response".into()),
    }
}

struct DmenuInput<'a> {
    json: Vec<u8>,
    choices: Option<Vec<&'a str>>,
}

impl<'a> DmenuInput<'a> {
    fn parse(format: DmenuFormat, bytes: &'a [u8]) -> Result<Self, String> {
        let input =
            std::str::from_utf8(bytes).map_err(|error| format!("invalid UTF-8: {error}"))?;
        let (json, choices) = match format {
            DmenuFormat::Json => {
                let value: serde_json::Value = serde_json::from_str(input)
                    .map_err(|error| format!("invalid JSON: {error}"))?;
                (serde_json::to_vec(&value), None)
            }
            DmenuFormat::Toml => {
                let table: toml::Table =
                    toml::from_str(input).map_err(|error| format!("invalid TOML: {error}"))?;
                // JSON serialization would replace nonfinite numbers with null.
                if table.values().any(toml_has_nonfinite_number) {
                    return Err("invalid TOML menu: all numbers must be finite".into());
                }
                (serde_json::to_vec(&table), None)
            }
            DmenuFormat::Text => {
                let choices: Vec<_> = input
                    .lines()
                    .map(str::trim)
                    .filter(|line| !line.is_empty())
                    .collect();
                if choices.is_empty() {
                    return Err("menu contains no choices".into());
                }
                if choices.contains(&DMENU_CANCELLED) {
                    return Err(format!("{DMENU_CANCELLED} is reserved for cancellation"));
                }
                // The daemon returns an ID. Use positions so labels need not be valid or unique IDs.
                let items: Vec<_> = choices
                    .iter()
                    .enumerate()
                    .map(|(index, label)| serde_json::json!({ "id": index.to_string(), "label": label }))
                    .collect();
                let value = serde_json::json!({ "items": items });
                (serde_json::to_vec(&value), Some(choices))
            }
        };
        let json = json.map_err(|error| error.to_string())?;
        Ok(Self { json, choices })
    }
}

fn toml_has_nonfinite_number(value: &toml::Value) -> bool {
    match value {
        toml::Value::Float(number) => !number.is_finite(),
        toml::Value::Array(array) => array.iter().any(toml_has_nonfinite_number),
        toml::Value::Table(table) => table.values().any(toml_has_nonfinite_number),
        _ => false,
    }
}

fn run_demo(milliseconds: u64, menu_id: String) -> Result<(), String> {
    let show = Request::Show { menu_id };
    let response = exchange_opening(&show)?;
    let Response::Shown { id } = response else {
        return Err("daemon returned an unexpected response to show".to_owned());
    };
    print_response(&Response::Shown { id });

    thread::sleep(Duration::from_millis(milliseconds));

    let response = release_with_cleanup(id, |request| exchange(request, ExpectedResponse::Ok))?;
    print_response(&response);
    Ok(())
}

fn release_with_cleanup<F>(id: u64, mut exchange_request: F) -> Result<Response, String>
where
    F: FnMut(&Request) -> Result<Response, String>,
{
    match exchange_request(&Request::Release { id }) {
        Ok(response) => Ok(response),
        Err(release_error) => {
            let _ = exchange_request(&Request::Cancel { id: Some(id) });
            Err(release_error)
        }
    }
}

fn run_benchmark(runs: u64, menu_id: &str) -> Result<(), String> {
    benchmark_cycle(menu_id, exchange).map_err(|error| format!("primer failed: {error}"))?;
    for completed in 0..runs {
        benchmark_cycle(menu_id, exchange)
            .map_err(|error| format!("run {} of {runs} failed: {error}", completed + 1))?;
    }
    println!("benchmark complete primer=1 measured_runs={runs} mode=cancel_only");
    Ok(())
}

fn benchmark_cycle<F>(menu_id: &str, mut exchange_request: F) -> Result<(), String>
where
    F: FnMut(&Request, ExpectedResponse) -> Result<Response, String>,
{
    let response = exchange_request(
        &Request::Show {
            menu_id: menu_id.to_owned(),
        },
        ExpectedResponse::Shown,
    )?;
    let Response::Shown { id } = response else {
        return Err("daemon returned an unexpected response to show".to_owned());
    };

    if let Err(error) =
        wait_for_benchmark_state(id, BenchmarkState::Tracking, &mut exchange_request)
    {
        let _ = exchange_request(&Request::Cancel { id: Some(id) }, ExpectedResponse::Ok);
        return Err(error);
    }

    if let Err(error) = exchange_request(&Request::Cancel { id: Some(id) }, ExpectedResponse::Ok) {
        let _ = exchange_request(&Request::Cancel { id: Some(id) }, ExpectedResponse::Ok);
        return Err(error);
    }
    wait_for_benchmark_state(id, BenchmarkState::Idle, &mut exchange_request)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum BenchmarkState {
    Tracking,
    Idle,
}

fn wait_for_benchmark_state<F>(
    invocation_id: u64,
    target: BenchmarkState,
    exchange_request: &mut F,
) -> Result<(), String>
where
    F: FnMut(&Request, ExpectedResponse) -> Result<Response, String>,
{
    let deadline = Instant::now() + BENCHMARK_PHASE_TIMEOUT;
    loop {
        let response = exchange_request(&Request::Status, ExpectedResponse::Status)?;
        let Response::Status { text } = response else {
            return Err("daemon returned an unexpected response to status".to_owned());
        };
        if benchmark_state_matches(&text, invocation_id, target) {
            return Ok(());
        }
        if target == BenchmarkState::Tracking
            && status_value(&text, "phase")
                .is_some_and(|phase| phase == "idle" || phase == "hiding")
        {
            return Err(format!(
                "invocation {invocation_id} ended before presentation feedback"
            ));
        }
        if Instant::now() >= deadline {
            return Err(format!(
                "timed out waiting for invocation {invocation_id} to become {}",
                match target {
                    BenchmarkState::Tracking => "visible",
                    BenchmarkState::Idle => "hidden",
                }
            ));
        }
        thread::sleep(BENCHMARK_POLL_INTERVAL);
    }
}

fn benchmark_state_matches(text: &str, invocation_id: u64, target: BenchmarkState) -> bool {
    let phase = status_value(text, "phase");
    let invocation = status_value(text, "invocation");
    match target {
        BenchmarkState::Tracking => {
            phase == Some("tracking")
                && invocation.and_then(|value| value.parse().ok()) == Some(invocation_id)
        }
        BenchmarkState::Idle => phase == Some("idle") && invocation == Some("none"),
    }
}

fn status_value<'a>(text: &'a str, name: &str) -> Option<&'a str> {
    text.split_ascii_whitespace()
        .find_map(|field| field.strip_prefix(name)?.strip_prefix('='))
}

fn exchange(request: &Request, expected: ExpectedResponse) -> Result<Response, String> {
    let response = send_request(request).map_err(|error| error.to_string())?;
    expect_response(response, expected)
}

fn exchange_opening(request: &Request) -> Result<Response, String> {
    let response = startup::send_opening_request(|| send_request(request))?;
    expect_response(response, ExpectedResponse::Shown)
}

fn expect_response(response: Response, expected: ExpectedResponse) -> Result<Response, String> {
    if let Response::Error { code, message } = &response {
        return Err(format!("daemon rejected request ({code}): {message}"));
    }

    let expected_kind = matches!(
        (expected, &response),
        (ExpectedResponse::Shown, Response::Shown { .. })
            | (ExpectedResponse::Status, Response::Status { .. })
            | (ExpectedResponse::Ok, Response::Ok { .. })
    );
    if !expected_kind {
        return Err(format!(
            "daemon returned an unexpected response: {response:?}"
        ));
    }
    Ok(response)
}

fn print_response(response: &Response) {
    match response {
        Response::Shown { id } => println!("shown {id}"),
        Response::Status { text } | Response::Ok { text } => println!("{text}"),
        Response::Error { code, message } => eprintln!("{code}: {message}"),
    }
}

fn parse_arguments(arguments: &[String]) -> Result<Operation, String> {
    let string_arguments: Vec<&str> = arguments.iter().map(String::as_str).collect();
    match string_arguments.as_slice() {
        ["--dmenu", options @ ..] => {
            let (format, paths) = match options {
                ["--json", paths @ ..] => (DmenuFormat::Json, paths),
                ["--toml", paths @ ..] => (DmenuFormat::Toml, paths),
                paths => (DmenuFormat::Text, paths),
            };
            let file = match paths {
                [] => None,
                [file] if !file.starts_with("--") => Some((*file).to_owned()),
                _ => return Err(USAGE.to_owned()),
            };
            Ok(Operation::Dmenu { format, file })
        }
        ["show"] => Ok(Operation::Single(Request::ShowDefault)),
        ["show", menu_id] => Ok(Operation::Single(Request::Show {
            menu_id: parse_menu_id(menu_id)?,
        })),
        ["drag"] => Ok(Operation::Single(Request::Drag)),
        ["release", target] => Ok(Operation::Single(parse_target("release", target)?)),
        ["cancel", target] => Ok(Operation::Single(parse_target("cancel", target)?)),
        ["status"] => Ok(Operation::Single(Request::Status)),
        ["quit"] => Ok(Operation::Single(Request::Quit)),
        ["demo"] => Ok(Operation::Demo {
            milliseconds: DEFAULT_DEMO_MILLISECONDS,
            menu_id: DEFAULT_MENU_ID.to_owned(),
        }),
        ["demo", milliseconds] => Ok(Operation::Demo {
            milliseconds: parse_demo_milliseconds(milliseconds)?,
            menu_id: DEFAULT_MENU_ID.to_owned(),
        }),
        ["demo", milliseconds, menu_id] => Ok(Operation::Demo {
            milliseconds: parse_demo_milliseconds(milliseconds)?,
            menu_id: parse_menu_id(menu_id)?,
        }),
        ["benchmark"] => Ok(Operation::Benchmark {
            runs: DEFAULT_BENCHMARK_RUNS,
            menu_id: DEFAULT_MENU_ID.to_owned(),
        }),
        ["benchmark", runs] => Ok(Operation::Benchmark {
            runs: parse_benchmark_runs(runs)?,
            menu_id: DEFAULT_MENU_ID.to_owned(),
        }),
        ["benchmark", runs, menu_id] => Ok(Operation::Benchmark {
            runs: parse_benchmark_runs(runs)?,
            menu_id: parse_menu_id(menu_id)?,
        }),
        _ => Err(USAGE.to_owned()),
    }
}

fn parse_target(command: &str, target: &str) -> Result<Request, String> {
    Request::parse(&format!("{command} {target}"))
        .map_err(|error| format!("invalid {command} target `{target}`: {error}"))
}

fn parse_menu_id(menu_id: &str) -> Result<String, String> {
    if is_valid_menu_id(menu_id) {
        Ok(menu_id.to_owned())
    } else {
        Err(format!("invalid menu ID `{menu_id}`"))
    }
}

fn parse_demo_milliseconds(value: &str) -> Result<u64, String> {
    let milliseconds = value
        .parse::<u64>()
        .map_err(|_| format!("invalid demo duration `{value}`"))?;
    if milliseconds > MAX_DEMO_MILLISECONDS {
        return Err(format!(
            "demo duration must not exceed {MAX_DEMO_MILLISECONDS} milliseconds"
        ));
    }
    Ok(milliseconds)
}

fn parse_benchmark_runs(value: &str) -> Result<u64, String> {
    let runs = value
        .parse::<u64>()
        .map_err(|_| format!("invalid benchmark run count `{value}`"))?;
    if !(1..=MAX_BENCHMARK_RUNS).contains(&runs) {
        return Err(format!(
            "benchmark run count must be in 1..={MAX_BENCHMARK_RUNS}"
        ));
    }
    Ok(runs)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(values: &[&str]) -> Vec<String> {
        values.iter().map(|value| (*value).to_owned()).collect()
    }

    #[test]
    fn dmenu_accepts_each_format_from_stdin_or_a_path() {
        for (flag, format) in [
            (None, DmenuFormat::Text),
            (Some("--json"), DmenuFormat::Json),
            (Some("--toml"), DmenuFormat::Toml),
        ] {
            let mut arguments = vec!["--dmenu"];
            arguments.extend(flag);
            assert_eq!(
                parse_arguments(&args(&arguments)),
                Ok(Operation::Dmenu { format, file: None })
            );
            arguments.push("my menu.json");
            assert_eq!(
                parse_arguments(&args(&arguments)),
                Ok(Operation::Dmenu {
                    format,
                    file: Some("my menu.json".into())
                })
            );
        }
        for invalid in [
            ["--dmenu", "--file", "menu.json"],
            ["--dmenu", "--json", "--toml"],
            ["--dmenu", "--toml", "--toml"],
        ] {
            assert!(parse_arguments(&args(&invalid)).is_err());
        }
    }

    #[test]
    fn show_supports_automatic_routing_and_named_menus() {
        assert_eq!(
            parse_arguments(&args(&["show"])),
            Ok(Operation::Single(Request::ShowDefault))
        );
        assert_eq!(
            parse_arguments(&args(&["show", "main"])),
            Ok(Operation::Single(Request::Show {
                menu_id: "main".to_owned()
            }))
        );
        assert_eq!(
            parse_arguments(&args(&["show", "tools.dev"])),
            Ok(Operation::Single(Request::Show {
                menu_id: "tools.dev".to_owned()
            }))
        );
    }

    #[test]
    fn release_and_cancel_preserve_exact_or_current_target() {
        assert_eq!(
            parse_arguments(&args(&["release", "42"])),
            Ok(Operation::Single(Request::Release { id: 42 }))
        );
        assert_eq!(
            parse_arguments(&args(&["release", "current"])),
            Ok(Operation::Single(Request::ReleaseCurrent))
        );
        assert_eq!(
            parse_arguments(&args(&["cancel", "7"])),
            Ok(Operation::Single(Request::Cancel { id: Some(7) }))
        );
        assert_eq!(
            parse_arguments(&args(&["cancel", "current"])),
            Ok(Operation::Single(Request::Cancel { id: None }))
        );
    }

    #[test]
    fn demo_defaults_and_optional_arguments_are_unambiguous() {
        assert_eq!(
            parse_arguments(&args(&["demo"])),
            Ok(Operation::Demo {
                milliseconds: 750,
                menu_id: "main".to_owned()
            })
        );
        assert_eq!(
            parse_arguments(&args(&["demo", "25"])),
            Ok(Operation::Demo {
                milliseconds: 25,
                menu_id: "main".to_owned()
            })
        );
        assert_eq!(
            parse_arguments(&args(&["demo", "25", "tools"])),
            Ok(Operation::Demo {
                milliseconds: 25,
                menu_id: "tools".to_owned()
            })
        );
        assert_eq!(
            parse_arguments(&args(&["benchmark"])),
            Ok(Operation::Benchmark {
                runs: 200,
                menu_id: "main".to_owned()
            })
        );
        assert_eq!(
            parse_arguments(&args(&["benchmark", "7", "tools"])),
            Ok(Operation::Benchmark {
                runs: 7,
                menu_id: "tools".to_owned()
            })
        );
    }

    #[test]
    fn invalid_targets_menus_durations_and_arity_are_rejected() {
        for arguments in [
            args(&[]),
            args(&["show", "bad/menu"]),
            args(&["release", "0"]),
            args(&["cancel", "01"]),
            args(&["demo", "slow"]),
            args(&["demo", "60001"]),
            args(&["benchmark", "0"]),
            args(&["benchmark", "10001"]),
            args(&["status", "extra"]),
        ] {
            assert!(
                parse_arguments(&arguments).is_err(),
                "accepted {arguments:?}"
            );
        }
    }

    #[test]
    fn failed_demo_release_attempts_exact_cancel_and_preserves_error() {
        let mut requests = Vec::new();
        let result = release_with_cleanup(42, |request| {
            requests.push(request.clone());
            if matches!(request, Request::Release { .. }) {
                Err("original release failure".to_owned())
            } else {
                Err("cleanup failure".to_owned())
            }
        });

        assert_eq!(result, Err("original release failure".to_owned()));
        assert_eq!(
            requests,
            [
                Request::Release { id: 42 },
                Request::Cancel { id: Some(42) }
            ]
        );
    }

    #[test]
    fn successful_demo_release_does_not_cancel() {
        let mut requests = Vec::new();
        let result = release_with_cleanup(42, |request| {
            requests.push(request.clone());
            Ok(Response::Ok {
                text: "released 42".to_owned(),
            })
        });

        assert_eq!(
            result,
            Ok(Response::Ok {
                text: "released 42".to_owned()
            })
        );
        assert_eq!(requests, [Request::Release { id: 42 }]);
    }

    #[test]
    fn benchmark_uses_exact_cancel_after_tracking_and_waits_for_idle() {
        let mut requests = Vec::new();
        let result = benchmark_cycle("main", |request, _expected| {
            requests.push(request.clone());
            Ok(match request {
                Request::Show { .. } => Response::Shown { id: 42 },
                Request::Status if requests.len() == 2 => Response::Status {
                    text: "phase=opening invocation=42 visible=false".to_owned(),
                },
                Request::Status if requests.len() == 3 => Response::Status {
                    text: "phase=tracking invocation=42 visible=true".to_owned(),
                },
                Request::Cancel { id: Some(42) } => Response::Ok {
                    text: "cancelled 42".to_owned(),
                },
                Request::Status => Response::Status {
                    text: "phase=idle invocation=none visible=false".to_owned(),
                },
                _ => panic!("unexpected request: {request:?}"),
            })
        });

        assert_eq!(result, Ok(()));
        assert_eq!(
            requests,
            [
                Request::Show {
                    menu_id: "main".to_owned()
                },
                Request::Status,
                Request::Status,
                Request::Cancel { id: Some(42) },
                Request::Status,
            ]
        );
        assert!(
            !requests.iter().any(|request| matches!(
                request,
                Request::Release { .. } | Request::ReleaseCurrent
            ))
        );
    }

    #[test]
    fn benchmark_cleans_up_if_invocation_ends_before_tracking() {
        let mut requests = Vec::new();
        let result = benchmark_cycle("main", |request, _expected| {
            requests.push(request.clone());
            Ok(match request {
                Request::Show { .. } => Response::Shown { id: 9 },
                Request::Status => Response::Status {
                    text: "phase=idle invocation=none visible=false".to_owned(),
                },
                Request::Cancel { id: Some(9) } => Response::Ok {
                    text: "cancelled 9".to_owned(),
                },
                _ => panic!("unexpected request: {request:?}"),
            })
        });

        assert_eq!(
            result,
            Err("invocation 9 ended before presentation feedback".to_owned())
        );
        assert_eq!(
            requests,
            [
                Request::Show {
                    menu_id: "main".to_owned()
                },
                Request::Status,
                Request::Cancel { id: Some(9) },
            ]
        );
    }

    #[test]
    fn benchmark_status_matching_is_order_independent_and_exact() {
        assert!(benchmark_state_matches(
            "visible=true invocation=42 phase=tracking",
            42,
            BenchmarkState::Tracking
        ));
        assert!(!benchmark_state_matches(
            "phase=tracking invocation=420 visible=true",
            42,
            BenchmarkState::Tracking
        ));
        assert!(benchmark_state_matches(
            "invocation=none phase=idle visible=false",
            42,
            BenchmarkState::Idle
        ));
    }
}
