//! Bounded Lua configuration and post-hide callback worker.

use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender, TrySendError};
use std::thread::{self, JoinHandle};

use mlua::chunk::ChunkMode;
use mlua::{Function, HookTriggers, Lua, LuaOptions, RegistryKey, StdLib, Table, Value, VmState};
use smithay_client_toolkit::reexports::calloop::channel::{self, Channel, Sender};
use swirl_core::menu::{Action, HandlerId};
use thiserror::Error;

use crate::config::{
    self, RawAction, RawConfig, RawInteraction, RawItem, RawMenu, ValidatedConfig,
};
use crate::context_providers::{
    AudioCommand, BluetoothCommand, ContextSnapshot, MediaCommand, ProviderCommand,
};
use crate::icon_catalog::IconCatalog;
use crate::provider_cache::{CachedContextSnapshot, ProviderCache};

const COMMAND_CAPACITY: usize = 64;
const LUA_MEMORY_LIMIT: usize = 16 * 1024 * 1024;
const LUA_INSTRUCTION_LIMIT: u64 = 1_000_000;
const HOOK_INTERVAL: u32 = 1_000;
const SWIRL_MODULE: &str = "swirl.v1";

/// One successful Lua configuration generation.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub(crate) struct GenerationId(u64);

impl GenerationId {
    #[cfg(test)]
    pub(crate) const fn new(value: u64) -> Self {
        Self(value)
    }
    pub(crate) const fn get(self) -> u64 {
        self.0
    }
}

/// Immutable context exposed to a post-hide callback.
#[derive(Clone, Debug)]
pub(crate) struct CallbackContext {
    pub(crate) invocation_id: u64,
    pub(crate) menu_id: String,
    pub(crate) item_id: String,
    pub(crate) source: &'static str,
    pub(crate) output_name: String,
    pub(crate) output_scale: f64,
}

/// Immutable context captured before an open-time menu factory is queued.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct MenuFactoryContext {
    pub(crate) invocation_id: u64,
    pub(crate) menu_id: String,
    pub(crate) source: &'static str,
    pub(crate) output_name: String,
    pub(crate) output_scale: f64,
}

/// Successfully prepared config plus its worker-owned Lua generation.
pub(crate) struct PreparedGeneration {
    pub(crate) id: GenerationId,
    pub(crate) config: Arc<ValidatedConfig>,
    pub(crate) icons: Arc<IconCatalog>,
    pub(crate) dynamic_menus: Arc<HashSet<String>>,
}

/// Results delivered to the Wayland event loop.
pub(crate) enum ScriptEvent {
    Reloaded(PreparedGeneration),
    ReloadRejected(ScriptError),
    CallbackCompleted {
        invocation_id: u64,
        leaf_id: String,
        action: Option<Action>,
    },
    CallbackFailed {
        invocation_id: u64,
        leaf_id: String,
        reason: &'static str,
    },
    ProviderCommandCompleted {
        invocation_id: u64,
        leaf_id: String,
        command: &'static str,
    },
    ProviderCommandFailed {
        invocation_id: u64,
        leaf_id: String,
        command: &'static str,
        reason: &'static str,
    },
    MenuPrepared {
        invocation_id: u64,
        generation: GenerationId,
        menu_id: String,
        menu: Arc<config::MenuSnapshot>,
        icons: Arc<IconCatalog>,
        cache_hit: bool,
    },
    MenuPreparationFailed {
        invocation_id: u64,
        generation: GenerationId,
        menu_id: String,
        reason: &'static str,
    },
}

/// Content-free scripting failure.
#[derive(Debug, Error)]
pub enum ScriptError {
    #[error("failed to read Lua configuration at {}: {source}", path.display())]
    Read {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
    #[error("Lua configuration exceeds the bounded source limit")]
    TooLarge,
    #[error("Lua configuration is not valid UTF-8")]
    InvalidUtf8,
    #[error("Lua configuration failed: {reason}")]
    Invalid { reason: &'static str },
    #[error("configuration semantic validation failed: {0}")]
    Semantic(#[from] config::ConfigError),
    #[error("the scripting worker queue is full")]
    QueueFull,
    #[error("the scripting worker stopped")]
    WorkerStopped,
    #[error("failed to start the scripting worker: {0}")]
    Spawn(io::Error),
    #[error("the scripting worker panicked")]
    WorkerPanicked,
}

impl ScriptError {
    #[must_use]
    pub const fn log_reason(&self) -> &'static str {
        match self {
            Self::Read { .. } => "read_error",
            Self::TooLarge => "too_large",
            Self::InvalidUtf8 => "invalid_utf8",
            Self::Invalid { reason } => reason,
            Self::Semantic(_) => "semantic_error",
            Self::QueueFull => "queue_full",
            Self::WorkerStopped => "worker_stopped",
            Self::Spawn(_) => "worker_spawn",
            Self::WorkerPanicked => "worker_panicked",
        }
    }
}

enum Command {
    LoadInitial {
        path: PathBuf,
        reply: mpsc::Sender<Result<PreparedGeneration, ScriptError>>,
    },
    Reload {
        path: PathBuf,
    },
    Invoke {
        generation: GenerationId,
        handler: HandlerId,
        context: CallbackContext,
    },
    PrepareMenu {
        generation: GenerationId,
        menu_id: String,
        context: MenuFactoryContext,
    },
    Release(GenerationId),
    Shutdown,
}

/// Owns all Lua states on one bounded worker thread.
pub(crate) struct ScriptWorker {
    commands: SyncSender<Command>,
    thread: Option<JoinHandle<()>>,
}

impl ScriptWorker {
    pub(crate) fn spawn() -> Result<(Self, Channel<ScriptEvent>), ScriptError> {
        let (commands, receiver) = mpsc::sync_channel(COMMAND_CAPACITY);
        let (events, event_channel) = channel::channel();
        let worker = thread::Builder::new()
            .name("swirl-lua".to_owned())
            .spawn(move || worker_main(receiver, events))
            .map_err(ScriptError::Spawn)?;
        Ok((
            Self {
                commands,
                thread: Some(worker),
            },
            event_channel,
        ))
    }

    pub(crate) fn load_initial(&self, path: PathBuf) -> Result<PreparedGeneration, ScriptError> {
        let (reply, response) = mpsc::channel();
        self.send(Command::LoadInitial { path, reply })?;
        response.recv().map_err(|_| ScriptError::WorkerStopped)?
    }

    pub(crate) fn reload(&self, path: PathBuf) -> Result<(), ScriptError> {
        self.send(Command::Reload { path })
    }

    pub(crate) fn invoke(
        &self,
        generation: GenerationId,
        handler: HandlerId,
        context: CallbackContext,
    ) -> Result<(), ScriptError> {
        self.send(Command::Invoke {
            generation,
            handler,
            context,
        })
    }

    pub(crate) fn prepare_menu(
        &self,
        generation: GenerationId,
        menu_id: String,
        context: MenuFactoryContext,
    ) -> Result<(), ScriptError> {
        self.send(Command::PrepareMenu {
            generation,
            menu_id,
            context,
        })
    }

    pub(crate) fn release(&self, generation: GenerationId) -> Result<(), ScriptError> {
        self.send(Command::Release(generation))
    }

    fn send(&self, command: Command) -> Result<(), ScriptError> {
        self.commands
            .try_send(command)
            .map_err(|error| match error {
                TrySendError::Full(_) => ScriptError::QueueFull,
                TrySendError::Disconnected(_) => ScriptError::WorkerStopped,
            })
    }

    pub(crate) fn shutdown(&mut self) -> Result<(), ScriptError> {
        let Some(worker) = self.thread.take() else {
            return Ok(());
        };
        let _ = self.commands.send(Command::Shutdown);
        worker.join().map_err(|_| ScriptError::WorkerPanicked)
    }
}

impl Drop for ScriptWorker {
    fn drop(&mut self) {
        let _ = self.shutdown();
    }
}

struct LuaGeneration {
    lua: Lua,
    handlers: HashMap<HandlerId, RegistryKey>,
    factories: HashMap<String, RegistryKey>,
    factory_handlers: HashMap<String, Vec<HandlerId>>,
    factory_cache: HashMap<String, FactoryCacheEntry>,
    raw_template: RawConfig,
    next_handler: u64,
    budget: Arc<AtomicU64>,
}

struct FactoryCacheEntry {
    context: MenuFactoryContext,
    provider_revision: u64,
    menu: Arc<config::MenuSnapshot>,
    icons: Arc<IconCatalog>,
}

#[allow(clippy::needless_pass_by_value)]
fn worker_main(commands: Receiver<Command>, events: Sender<ScriptEvent>) {
    let mut providers = None;
    let mut generations = HashMap::new();
    let mut next_generation = 1_u64;
    while let Ok(command) = commands.recv() {
        match command {
            Command::LoadInitial { path, reply } => {
                match load_worker_generation(&path, GenerationId(next_generation), &mut providers) {
                    Ok((prepared, generation)) => {
                        generations.insert(prepared.id, generation);
                        next_generation = next_generation.saturating_add(1);
                        let _ = reply.send(Ok(prepared));
                    }
                    Err(error) => {
                        let _ = reply.send(Err(error));
                    }
                }
            }
            Command::Reload { path } => {
                match load_worker_generation(&path, GenerationId(next_generation), &mut providers) {
                    Ok((prepared, generation)) => {
                        generations.insert(prepared.id, generation);
                        next_generation = next_generation.saturating_add(1);
                        if events.send(ScriptEvent::Reloaded(prepared)).is_err() {
                            return;
                        }
                    }
                    Err(error) => {
                        if events.send(ScriptEvent::ReloadRejected(error)).is_err() {
                            return;
                        }
                    }
                }
            }
            Command::Invoke {
                generation,
                handler,
                context,
            } => {
                let providers_snapshot = providers.as_ref().map_or_else(
                    || CachedContextSnapshot {
                        revision: 0,
                        snapshot: Arc::new(ContextSnapshot::default()),
                    },
                    ProviderCache::snapshot,
                );
                let event = invoke_callback(
                    generations.get_mut(&generation),
                    handler,
                    context,
                    &providers_snapshot.snapshot,
                );
                if matches!(
                    &event,
                    ScriptEvent::ProviderCommandCompleted { .. }
                        | ScriptEvent::ProviderCommandFailed { .. }
                ) {
                    if let Some(providers) = &providers {
                        providers.refresh_now();
                    }
                    for generation in generations.values_mut() {
                        generation.factory_cache.clear();
                    }
                }
                if events.send(event).is_err() {
                    return;
                }
            }
            Command::PrepareMenu {
                generation,
                menu_id,
                context,
            } => {
                let providers_snapshot = providers.as_ref().map_or_else(
                    || CachedContextSnapshot {
                        revision: 0,
                        snapshot: Arc::new(ContextSnapshot::default()),
                    },
                    ProviderCache::snapshot,
                );
                let event = prepare_dynamic_menu(
                    generations.get_mut(&generation),
                    generation,
                    &menu_id,
                    &context,
                    &providers_snapshot.snapshot,
                    providers_snapshot.revision,
                );
                if events.send(event).is_err() {
                    return;
                }
            }
            Command::Release(id) => {
                generations.remove(&id);
                if !generations.values().any(LuaGeneration::needs_providers) {
                    providers = None;
                }
            }
            Command::Shutdown => return,
        }
    }
}

impl LuaGeneration {
    fn needs_providers(&self) -> bool {
        !self.handlers.is_empty() || !self.factories.is_empty()
    }
}

fn load_worker_generation(
    path: &Path,
    id: GenerationId,
    providers: &mut Option<ProviderCache>,
) -> Result<(PreparedGeneration, LuaGeneration), ScriptError> {
    let loaded = load_generation(path, id)?;
    // Plain actions never consume desktop context. Warm providers only for
    // callbacks/factories, and keep them until their last retained generation
    // is released so hot reload cannot break an in-flight menu or callback.
    if loaded.1.needs_providers() && providers.is_none() {
        *providers = Some(ProviderCache::spawn().map_err(ScriptError::Spawn)?);
    }
    Ok(loaded)
}

pub use crate::config::EditorConfig;

/// Inspects Lua in the same bounded sandbox used by the daemon. Invalid drafts
/// remain editable; call [`EditorConfig::validate`] before saving or previewing.
///
/// # Errors
/// Rejects oversized, malformed, or computationally unbounded Lua programs.
pub fn inspect_for_editor(source: &str) -> Result<EditorConfig, ScriptError> {
    if source.len() > config::MAX_CONFIG_BYTES {
        return Err(ScriptError::TooLarge);
    }
    let (lua, _, _module) = new_lua()?;
    let root = lua
        .load(source)
        .set_name("config.lua")
        .set_mode(ChunkMode::Text)
        .eval::<Table>()
        .map_err(|_| ScriptError::Invalid {
            reason: "evaluation_failed",
        })?;
    if root.get::<String>("__swirl_kind").ok().as_deref() != Some("config") {
        return Err(ScriptError::Invalid {
            reason: "missing_swirl_config",
        });
    }
    let mut factories = HashMap::new();
    let raw = decode_config(&lua, &root, &mut HashMap::new(), &mut factories, &mut 1)?;
    Ok(EditorConfig {
        raw,
        dynamic_menus: factories.into_keys().collect(),
    })
}

fn load_generation(
    path: &Path,
    id: GenerationId,
) -> Result<(PreparedGeneration, LuaGeneration), ScriptError> {
    #[cfg(test)]
    if path.extension().is_some_and(|e| e == "lua") {
        return load_lua_generation(path, id);
    }
    let raw = if path
        .file_name()
        .is_some_and(|n| n == "config.toml" || n == "config.nix.toml")
    {
        crate::menu_store::load(path.parent().ok_or(ScriptError::Invalid {
            reason: "invalid_config_path",
        })?)
        .map_err(|_| ScriptError::Invalid {
            reason: "invalid_menu_library",
        })?
        .raw
    } else if path.extension().is_some_and(|e| e == "toml") {
        toml::from_str(&read_source(path)?).map_err(|_| ScriptError::Invalid {
            reason: "invalid_toml",
        })?
    } else {
        return Err(ScriptError::Invalid {
            reason: "lua_support_disabled",
        });
    };
    let config = Arc::new(config::validate_raw_config(raw.clone())?);
    let icons = Arc::new(IconCatalog::prepare(&config));
    let (lua, budget, _module) = new_lua()?;
    Ok((
        PreparedGeneration {
            id,
            config,
            icons,
            dynamic_menus: Arc::new(HashSet::new()),
        },
        LuaGeneration {
            lua,
            budget,
            raw_template: raw,
            handlers: HashMap::new(),
            factories: HashMap::new(),
            factory_handlers: HashMap::new(),
            factory_cache: HashMap::new(),
            next_handler: 1,
        },
    ))
}
#[cfg(test)]
fn load_lua_generation(
    path: &Path,
    id: GenerationId,
) -> Result<(PreparedGeneration, LuaGeneration), ScriptError> {
    let source = read_source(path)?;
    let (lua, budget, module) = new_lua()?;
    budget.store(0, Ordering::Relaxed);
    let value = lua
        .load(&source)
        .set_name("config.lua")
        .set_mode(ChunkMode::Text)
        .eval::<Value>()
        .map_err(|_| ScriptError::Invalid {
            reason: "evaluation_failed",
        })?;
    let Value::Table(root) = value else {
        return Err(ScriptError::Invalid {
            reason: "config_must_return_table",
        });
    };
    if root.get::<String>("__swirl_kind").ok().as_deref() != Some("config") {
        return Err(ScriptError::Invalid {
            reason: "missing_swirl_config",
        });
    }
    let mut handlers = HashMap::new();
    let mut factories = HashMap::new();
    let mut next_handler = 1_u64;
    let raw = decode_config(
        &lua,
        &root,
        &mut handlers,
        &mut factories,
        &mut next_handler,
    )?;
    let dynamic_menus = Arc::new(factories.keys().cloned().collect::<HashSet<_>>());
    let config = Arc::new(config::validate_raw_config_with_dynamic_menus(
        raw.clone(),
        &dynamic_menus,
    )?);
    let icons = Arc::new(IconCatalog::prepare(&config));
    drop(module);
    Ok((
        PreparedGeneration {
            id,
            config,
            icons,
            dynamic_menus,
        },
        LuaGeneration {
            lua,
            handlers,
            factories,
            factory_handlers: HashMap::new(),
            factory_cache: HashMap::new(),
            raw_template: raw,
            next_handler,
            budget,
        },
    ))
}

fn read_source(path: &Path) -> Result<String, ScriptError> {
    let file = File::open(path).map_err(|source| ScriptError::Read {
        path: path.to_owned(),
        source,
    })?;
    let mut bytes = Vec::new();
    file.take((config::MAX_CONFIG_BYTES as u64) + 1)
        .read_to_end(&mut bytes)
        .map_err(|source| ScriptError::Read {
            path: path.to_owned(),
            source,
        })?;
    if bytes.len() > config::MAX_CONFIG_BYTES {
        return Err(ScriptError::TooLarge);
    }
    String::from_utf8(bytes).map_err(|_| ScriptError::InvalidUtf8)
}

fn new_lua() -> Result<(Lua, Arc<AtomicU64>, Table), ScriptError> {
    let libs = StdLib::TABLE | StdLib::STRING | StdLib::MATH | StdLib::UTF8;
    let lua = Lua::new_with(libs, LuaOptions::default()).map_err(|_| ScriptError::Invalid {
        reason: "vm_initialization_failed",
    })?;
    lua.set_memory_limit(LUA_MEMORY_LIMIT)
        .map_err(|_| ScriptError::Invalid {
            reason: "memory_limit_unavailable",
        })?;
    let budget = Arc::new(AtomicU64::new(0));
    let hook_budget = Arc::clone(&budget);
    lua.set_hook(
        HookTriggers::new().every_nth_instruction(HOOK_INTERVAL),
        move |_, _| {
            let used = hook_budget.fetch_add(u64::from(HOOK_INTERVAL), Ordering::Relaxed)
                + u64::from(HOOK_INTERVAL);
            if used > LUA_INSTRUCTION_LIMIT {
                Err(mlua::Error::runtime("instruction limit exceeded"))
            } else {
                Ok(VmState::Continue)
            }
        },
    )
    .map_err(|_| ScriptError::Invalid {
        reason: "hook_install_failed",
    })?;
    let module = build_module(&lua)?;
    let require_module = module.clone();
    let require = lua
        .create_function(move |_, name: String| {
            if name == SWIRL_MODULE {
                Ok(require_module.clone())
            } else {
                Err(mlua::Error::runtime("module is not available"))
            }
        })
        .map_err(|_| ScriptError::Invalid {
            reason: "module_install_failed",
        })?;
    let globals = lua.globals();
    globals
        .set("require", require)
        .map_err(|_| ScriptError::Invalid {
            reason: "module_install_failed",
        })?;
    for name in [
        "dofile",
        "loadfile",
        "load",
        "collectgarbage",
        "io",
        "os",
        "package",
        "debug",
    ] {
        globals
            .set(name, Value::Nil)
            .map_err(|_| ScriptError::Invalid {
                reason: "sandbox_install_failed",
            })?;
    }
    Ok((lua, budget, module))
}

fn build_module(lua: &Lua) -> Result<Table, ScriptError> {
    let module = lua.create_table().map_err(lua_setup_error)?;
    module
        .set(
            "config",
            lua.create_function(|_, table: Table| {
                table.set("__swirl_kind", "config")?;
                Ok(table)
            })
            .map_err(lua_setup_error)?,
        )
        .map_err(lua_setup_error)?;
    module
        .set(
            "exec",
            lua.create_function(|lua, argv: Table| {
                let table = lua.create_table()?;
                table.set("__swirl_kind", "exec")?;
                table.set("argv", argv)?;
                Ok(table)
            })
            .map_err(lua_setup_error)?,
        )
        .map_err(lua_setup_error)?;
    module
        .set(
            "desktop_entry",
            lua.create_function(|lua, id: String| {
                let table = lua.create_table()?;
                table.set("__swirl_kind", "desktop_entry")?;
                table.set("id", id)?;
                Ok(table)
            })
            .map_err(lua_setup_error)?,
        )
        .map_err(lua_setup_error)?;
    module
        .set(
            "open",
            lua.create_function(|lua, target: String| {
                let table = lua.create_table()?;
                table.set("__swirl_kind", "open")?;
                table.set("target", target)?;
                Ok(table)
            })
            .map_err(lua_setup_error)?,
        )
        .map_err(lua_setup_error)?;
    install_input_module(lua, &module)?;
    install_provider_command_module(lua, &module)?;
    Ok(module)
}

fn install_input_module(lua: &Lua, module: &Table) -> Result<(), ScriptError> {
    for (name, field) in [("hotkey", "keys"), ("key_down", "key"), ("key_up", "key")] {
        module
            .set(
                name,
                lua.create_function(move |lua, value: String| {
                    let t = lua.create_table()?;
                    t.set("__swirl_kind", name)?;
                    t.set(field, value)?;
                    Ok(t)
                })
                .map_err(lua_setup_error)?,
            )
            .map_err(lua_setup_error)?;
    }
    module
        .set(
            "delay",
            lua.create_function(|lua, ms: u32| {
                let t = lua.create_table()?;
                t.set("__swirl_kind", "delay")?;
                t.set("ms", ms)?;
                Ok(t)
            })
            .map_err(lua_setup_error)?,
        )
        .map_err(lua_setup_error)?;
    module
        .set(
            "macro",
            lua.create_function(|lua, steps: Table| {
                let t = lua.create_table()?;
                t.set("__swirl_kind", "macro")?;
                t.set("steps", steps)?;
                Ok(t)
            })
            .map_err(lua_setup_error)?,
        )
        .map_err(lua_setup_error)?;
    module
        .set(
            "paste",
            lua.create_function(|lua, (text, keys): (String, Option<String>)| {
                let t = lua.create_table()?;
                t.set("__swirl_kind", "paste")?;
                t.set("text", text)?;
                t.set("keys", keys.unwrap_or_else(|| "Ctrl+v".into()))?;
                Ok(t)
            })
            .map_err(lua_setup_error)?,
        )
        .map_err(lua_setup_error)?;
    Ok(())
}

fn decode_input_step(table: &Table) -> Result<config::RawInputStep, ScriptError> {
    use config::RawInputStep;
    let kind: String = table.get("__swirl_kind").map_err(schema_error)?;
    Ok(match kind.as_str() {
        "hotkey" => {
            reject_unknown(table, &["__swirl_kind", "keys"])?;
            RawInputStep::Hotkey {
                keys: table.get("keys").map_err(schema_error)?,
            }
        }
        "key_down" | "key_up" => {
            reject_unknown(table, &["__swirl_kind", "key"])?;
            let key = table.get("key").map_err(schema_error)?;
            if kind == "key_down" {
                RawInputStep::KeyDown { key }
            } else {
                RawInputStep::KeyUp { key }
            }
        }
        "delay" => {
            reject_unknown(table, &["__swirl_kind", "ms"])?;
            RawInputStep::Delay {
                ms: table.get("ms").map_err(schema_error)?,
            }
        }
        "paste" => {
            reject_unknown(table, &["__swirl_kind", "text", "keys"])?;
            RawInputStep::Paste {
                text: table.get("text").map_err(schema_error)?,
                keys: table.get("keys").map_err(schema_error)?,
            }
        }
        _ => {
            return Err(ScriptError::Invalid {
                reason: "invalid_macro_step",
            });
        }
    })
}

fn install_provider_command_module(lua: &Lua, module: &Table) -> Result<(), ScriptError> {
    install_media_commands(lua, module)?;
    install_bluetooth_commands(lua, module)?;
    install_audio_commands(lua, module)
}

fn install_media_commands(lua: &Lua, module: &Table) -> Result<(), ScriptError> {
    let media = lua.create_table().map_err(lua_setup_error)?;
    for (name, operation) in [
        ("play_pause", "play_pause"),
        ("next", "next"),
        ("previous", "previous"),
    ] {
        media
            .set(
                name,
                lua.create_function(move |lua, player: Option<String>| {
                    let table = provider_command_table(lua, "media", operation)?;
                    if let Some(player) = player {
                        table.set("player", player)?;
                    }
                    Ok(table)
                })
                .map_err(lua_setup_error)?,
            )
            .map_err(lua_setup_error)?;
    }
    module.set("media", media).map_err(lua_setup_error)
}

fn install_bluetooth_commands(lua: &Lua, module: &Table) -> Result<(), ScriptError> {
    let bluetooth = lua.create_table().map_err(lua_setup_error)?;
    for (name, operation) in [
        ("connect", "connect"),
        ("disconnect", "disconnect"),
        ("toggle", "toggle"),
    ] {
        bluetooth
            .set(
                name,
                lua.create_function(move |lua, device: String| {
                    let table = provider_command_table(lua, "bluetooth", operation)?;
                    table.set("device", device)?;
                    Ok(table)
                })
                .map_err(lua_setup_error)?,
            )
            .map_err(lua_setup_error)?;
    }
    module.set("bluetooth", bluetooth).map_err(lua_setup_error)
}

fn install_audio_commands(lua: &Lua, module: &Table) -> Result<(), ScriptError> {
    let audio = lua.create_table().map_err(lua_setup_error)?;
    audio
        .set(
            "set_volume",
            lua.create_function(|lua, volume: f64| {
                let table = provider_command_table(lua, "audio", "set_volume")?;
                table.set("volume", volume)?;
                Ok(table)
            })
            .map_err(lua_setup_error)?,
        )
        .map_err(lua_setup_error)?;
    audio
        .set(
            "toggle_mute",
            lua.create_function(|lua, ()| provider_command_table(lua, "audio", "toggle_mute"))
                .map_err(lua_setup_error)?,
        )
        .map_err(lua_setup_error)?;
    module.set("audio", audio).map_err(lua_setup_error)
}

fn provider_command_table(
    lua: &Lua,
    provider: &'static str,
    operation: &'static str,
) -> mlua::Result<Table> {
    let table = lua.create_table()?;
    table.set("__swirl_kind", "provider_command")?;
    table.set("provider", provider)?;
    table.set("operation", operation)?;
    Ok(table)
}

fn lua_setup_error(_: mlua::Error) -> ScriptError {
    ScriptError::Invalid {
        reason: "module_install_failed",
    }
}

mod theme;

fn decode_config(
    lua: &Lua,
    table: &Table,
    handlers: &mut HashMap<HandlerId, RegistryKey>,
    factories: &mut HashMap<String, RegistryKey>,
    next_handler: &mut u64,
) -> Result<RawConfig, ScriptError> {
    reject_unknown(
        table,
        &[
            "__swirl_kind",
            "default_menu",
            "theme",
            "interaction",
            "menus",
        ],
    )?;
    let theme = match table.get::<Option<Table>>("theme").map_err(schema_error)? {
        Some(t) => theme::decode(&t)?,
        None => config::RawTheme::default(),
    };
    let interaction = match table
        .get::<Option<Table>>("interaction")
        .map_err(schema_error)?
    {
        Some(t) => decode_interaction(&t)?,
        None => RawInteraction::default(),
    };
    let menus = decode_array::<Table>(table.get::<Table>("menus").map_err(schema_error)?)?
        .into_iter()
        .map(|menu| decode_menu(lua, &menu, handlers, factories, next_handler))
        .collect::<Result<Vec<_>, _>>()?;
    Ok(RawConfig {
        schema_version: config::CURRENT_SCHEMA_VERSION,
        default_menu: table.get("default_menu").map_err(schema_error)?,
        theme,
        interaction,
        menus,
    })
}

fn decode_interaction(table: &Table) -> Result<RawInteraction, ScriptError> {
    reject_unknown(
        table,
        &[
            "dead_zone_px",
            "selection_radius_px",
            "submenu_radius_px",
            "hysteresis_degrees",
            "sticky_tap_ms",
        ],
    )?;
    let defaults = RawInteraction::default();
    Ok(RawInteraction {
        dead_zone_px: table
            .get::<Option<f64>>("dead_zone_px")
            .map_err(schema_error)?
            .unwrap_or(defaults.dead_zone_px),
        selection_radius_px: table
            .get::<Option<f64>>("selection_radius_px")
            .map_err(schema_error)?
            .unwrap_or(defaults.selection_radius_px),
        submenu_radius_px: table
            .get::<Option<f64>>("submenu_radius_px")
            .map_err(schema_error)?
            .unwrap_or(defaults.submenu_radius_px),
        hysteresis_degrees: table
            .get::<Option<f64>>("hysteresis_degrees")
            .map_err(schema_error)?
            .unwrap_or(defaults.hysteresis_degrees),
        sticky_tap_ms: table
            .get::<Option<u32>>("sticky_tap_ms")
            .map_err(schema_error)?
            .unwrap_or(defaults.sticky_tap_ms),
    })
}

fn optional_boolean(table: &Table, key: &str) -> Result<bool, ScriptError> {
    match table.get::<Value>(key).map_err(schema_error)? {
        Value::Nil => Ok(false),
        Value::Boolean(value) => Ok(value),
        _ => Err(ScriptError::Invalid {
            reason: "expected_boolean",
        }),
    }
}

fn decode_menu(
    lua: &Lua,
    table: &Table,
    handlers: &mut HashMap<HandlerId, RegistryKey>,
    factories: &mut HashMap<String, RegistryKey>,
    next_handler: &mut u64,
) -> Result<RawMenu, ScriptError> {
    reject_unknown(
        table,
        &["id", "label", "items", "behavior", "when", "center"],
    )?;
    let id: String = table.get("id").map_err(schema_error)?;
    let items = match table.get::<Value>("items").map_err(schema_error)? {
        Value::Table(items) => decode_array::<Table>(items)?
            .into_iter()
            .map(|item| decode_item(lua, &item, handlers, next_handler))
            .collect::<Result<Vec<_>, _>>()?,
        Value::Function(factory) => {
            let key = lua
                .create_registry_value(factory)
                .map_err(|_| ScriptError::Invalid {
                    reason: "factory_registration",
                })?;
            if factories.insert(id.clone(), key).is_some() {
                return Err(ScriptError::Invalid {
                    reason: "duplicate_factory",
                });
            }
            Vec::new()
        }
        _ => {
            return Err(ScriptError::Invalid {
                reason: "menu_items_shape",
            });
        }
    };
    let behavior = match table
        .get::<Option<Table>>("behavior")
        .map_err(schema_error)?
    {
        None => config::MenuBehavior::default(),
        Some(value) => {
            reject_unknown(
                &value,
                &[
                    "centered",
                    "anchored",
                    "hover",
                    "click_required",
                    "release_to_activate",
                ],
            )?;
            config::MenuBehavior {
                centered: optional_boolean(&value, "centered")?,
                anchored: optional_boolean(&value, "anchored")?,
                hover: optional_boolean(&value, "hover")?,
                click_required: optional_boolean(&value, "click_required")?,
                release_to_activate: optional_boolean(&value, "release_to_activate")?,
            }
        }
    };
    Ok(RawMenu {
        center: table
            .get::<Option<Table>>("center")
            .map_err(schema_error)?
            .map(|c| decode_item_at_depth(lua, &c, handlers, next_handler, 1).map(Box::new))
            .transpose()?,
        file_selection: None,
        when: table
            .get::<Option<Table>>("when")
            .map_err(schema_error)?
            .as_ref()
            .map(decode_conditions)
            .transpose()?,
        behavior,
        theme: config::RawTheme::default(),
        id,
        label: table.get("label").map_err(schema_error)?,
        items,
    })
}

fn decode_conditions(table: &Table) -> Result<crate::conditions::Conditions, ScriptError> {
    reject_unknown(table, &["application", "window_title", "screen_region"])?;
    let screen_region = table
        .get::<Option<Table>>("screen_region")
        .map_err(schema_error)?
        .map(|r| {
            reject_unknown(&r, &["x", "y", "width", "height", "output"])?;
            Ok::<_, ScriptError>(crate::conditions::ScreenRegion {
                x: r.get("x").map_err(schema_error)?,
                y: r.get("y").map_err(schema_error)?,
                width: r.get("width").map_err(schema_error)?,
                height: r.get("height").map_err(schema_error)?,
                output: r.get("output").map_err(schema_error)?,
            })
        })
        .transpose()?;
    Ok(crate::conditions::Conditions {
        application: table.get("application").map_err(schema_error)?,
        window_title: table.get("window_title").map_err(schema_error)?,
        screen_region,
    })
}

fn decode_item(
    lua: &Lua,
    table: &Table,
    handlers: &mut HashMap<HandlerId, RegistryKey>,
    next_handler: &mut u64,
) -> Result<RawItem, ScriptError> {
    decode_item_at_depth(lua, table, handlers, next_handler, 1)
}

fn decode_item_at_depth(
    lua: &Lua,
    table: &Table,
    handlers: &mut HashMap<HandlerId, RegistryKey>,
    next_handler: &mut u64,
    depth: usize,
) -> Result<RawItem, ScriptError> {
    // Keep one extra level for the normal semantic depth diagnostic, but stop
    // cycles and extreme nesting before they can exhaust the Rust stack.
    if depth > swirl_core::menu::HARD_MAX_DEPTH + 1 {
        return Err(ScriptError::Invalid {
            reason: "menu_depth_limit",
        });
    }
    reject_unknown(
        table,
        &[
            "id",
            "label",
            "icon",
            "angle",
            "shortcut",
            "action",
            "on_activate",
            "center",
            "children",
        ],
    )?;
    let action_value = table.get::<Value>("action").map_err(schema_error)?;
    let callback_value = table.get::<Value>("on_activate").map_err(schema_error)?;
    let children_value = table.get::<Value>("children").map_err(schema_error)?;
    let present = usize::from(!matches!(action_value, Value::Nil))
        + usize::from(!matches!(callback_value, Value::Nil))
        + usize::from(!matches!(children_value, Value::Nil));
    if present != 1 {
        return Err(ScriptError::Invalid {
            reason: "item_shape",
        });
    }
    let (action, children) = match (action_value, callback_value, children_value) {
        (Value::Table(action), Value::Nil, Value::Nil) => (Some(decode_action(&action)?), None),
        (Value::Nil, Value::Function(function), Value::Nil) => {
            let id = HandlerId::new(*next_handler).ok_or(ScriptError::Invalid {
                reason: "handler_limit",
            })?;
            *next_handler = next_handler.checked_add(1).ok_or(ScriptError::Invalid {
                reason: "handler_limit",
            })?;
            let key = lua
                .create_registry_value(function)
                .map_err(|_| ScriptError::Invalid {
                    reason: "handler_registration",
                })?;
            handlers.insert(id, key);
            (Some(RawAction::Callback { handler_id: id }), None)
        }
        (Value::Nil, Value::Nil, Value::Table(children)) => {
            let children = decode_array::<Table>(children)?
                .into_iter()
                .map(|child| decode_item_at_depth(lua, &child, handlers, next_handler, depth + 1))
                .collect::<Result<Vec<_>, _>>()?;
            (None, Some(children))
        }
        _ => {
            return Err(ScriptError::Invalid {
                reason: "item_shape",
            });
        }
    };
    Ok(RawItem {
        center: table
            .get::<Option<Table>>("center")
            .map_err(schema_error)?
            .map(|c| decode_item_at_depth(lua, &c, handlers, next_handler, depth + 1).map(Box::new))
            .transpose()?,
        id: table.get("id").map_err(schema_error)?,
        label: table.get("label").map_err(schema_error)?,
        icon: optional_string(table, "icon")?,
        shortcut: optional_string(table, "shortcut")?,
        angle: match table.get::<Value>("angle").map_err(schema_error)? {
            Value::Nil => None,
            Value::Integer(value) => Some(f64::from(i32::try_from(value).map_err(|_| {
                ScriptError::Invalid {
                    reason: "item_angle",
                }
            })?)),
            Value::Number(value) => Some(value),
            _ => {
                return Err(ScriptError::Invalid {
                    reason: "item_angle",
                });
            }
        },
        action,
        children,
    })
}

fn decode_action(table: &Table) -> Result<RawAction, ScriptError> {
    match table
        .get::<String>("__swirl_kind")
        .map_err(schema_error)?
        .as_str()
    {
        "hotkey" => {
            reject_unknown(table, &["__swirl_kind", "keys"])?;
            Ok(RawAction::Hotkey {
                keys: table.get("keys").map_err(schema_error)?,
            })
        }
        "paste" => {
            reject_unknown(table, &["__swirl_kind", "text", "keys"])?;
            Ok(RawAction::Paste {
                text: table.get("text").map_err(schema_error)?,
                keys: table.get("keys").map_err(schema_error)?,
            })
        }
        "macro" => {
            reject_unknown(table, &["__swirl_kind", "steps"])?;
            Ok(RawAction::Macro {
                steps: decode_array::<Table>(table.get("steps").map_err(schema_error)?)?
                    .iter()
                    .map(decode_input_step)
                    .collect::<Result<Vec<_>, _>>()?,
            })
        }
        "exec" => {
            reject_unknown(table, &["__swirl_kind", "argv"])?;
            Ok(RawAction::Exec {
                argv: decode_array::<String>(table.get::<Table>("argv").map_err(schema_error)?)?,
            })
        }
        "desktop_entry" => {
            reject_unknown(table, &["__swirl_kind", "id"])?;
            Ok(RawAction::DesktopEntry {
                id: table.get("id").map_err(schema_error)?,
            })
        }
        "open" => {
            reject_unknown(table, &["__swirl_kind", "target"])?;
            Ok(RawAction::Open {
                target: table.get("target").map_err(schema_error)?,
            })
        }
        _ => Err(ScriptError::Invalid {
            reason: "invalid_action",
        }),
    }
}

enum CallbackResult {
    None,
    Action(Action),
    ProviderCommand(ProviderCommand),
}

fn decode_callback_result(value: Value) -> Result<CallbackResult, ScriptError> {
    match value {
        Value::Nil => Ok(CallbackResult::None),
        Value::Table(table)
            if table.get::<String>("__swirl_kind").ok().as_deref() == Some("provider_command") =>
        {
            decode_provider_command(&table).map(CallbackResult::ProviderCommand)
        }
        Value::Table(table) => Ok(CallbackResult::Action(
            decode_action(&table)?.into_action()?,
        )),
        _ => Err(ScriptError::Invalid {
            reason: "invalid_callback_result",
        }),
    }
}

fn decode_provider_command(table: &Table) -> Result<ProviderCommand, ScriptError> {
    let provider = table.get::<String>("provider").map_err(schema_error)?;
    let operation = table.get::<String>("operation").map_err(schema_error)?;
    match (provider.as_str(), operation.as_str()) {
        ("media", "play_pause" | "next" | "previous") => {
            reject_unknown(table, &["__swirl_kind", "provider", "operation", "player"])?;
            let player = optional_string(table, "player")?;
            Ok(ProviderCommand::Media(match operation.as_str() {
                "play_pause" => MediaCommand::PlayPause { player },
                "next" => MediaCommand::Next { player },
                "previous" => MediaCommand::Previous { player },
                _ => unreachable!("operation was matched above"),
            }))
        }
        ("bluetooth", "connect" | "disconnect" | "toggle") => {
            reject_unknown(table, &["__swirl_kind", "provider", "operation", "device"])?;
            let device = table.get("device").map_err(schema_error)?;
            Ok(ProviderCommand::Bluetooth(match operation.as_str() {
                "connect" => BluetoothCommand::Connect { device },
                "disconnect" => BluetoothCommand::Disconnect { device },
                "toggle" => BluetoothCommand::Toggle { device },
                _ => unreachable!("operation was matched above"),
            }))
        }
        ("audio", "set_volume") => {
            reject_unknown(table, &["__swirl_kind", "provider", "operation", "volume"])?;
            Ok(ProviderCommand::Audio(AudioCommand::SetVolume {
                volume: table.get("volume").map_err(schema_error)?,
            }))
        }
        ("audio", "toggle_mute") => {
            reject_unknown(table, &["__swirl_kind", "provider", "operation"])?;
            Ok(ProviderCommand::Audio(AudioCommand::ToggleMute))
        }
        _ => Err(ScriptError::Invalid {
            reason: "invalid_provider_command",
        }),
    }
}

fn invoke_callback(
    generation: Option<&mut LuaGeneration>,
    handler: HandlerId,
    context: CallbackContext,
    providers: &ContextSnapshot,
) -> ScriptEvent {
    let invocation_id = context.invocation_id;
    let leaf_id = context.item_id.clone();
    let result: Result<CallbackOutcome, ScriptError> = (|| {
        let generation = generation.ok_or(ScriptError::Invalid {
            reason: "stale_generation",
        })?;
        let key = generation
            .handlers
            .get(&handler)
            .ok_or(ScriptError::Invalid {
                reason: "missing_handler",
            })?;
        generation.budget.store(0, Ordering::Relaxed);
        let function: Function =
            generation
                .lua
                .registry_value(key)
                .map_err(|_| ScriptError::Invalid {
                    reason: "missing_handler",
                })?;
        let table = generation
            .lua
            .create_table()
            .map_err(|_| ScriptError::Invalid {
                reason: "context_creation",
            })?;
        install_provider_context(&generation.lua, &table, providers)?;
        table
            .set("invocation_id", context.invocation_id)
            .map_err(schema_error)?;
        table
            .set("menu_id", context.menu_id)
            .map_err(schema_error)?;
        table
            .set("item_id", context.item_id.as_str())
            .map_err(schema_error)?;
        table.set("source", context.source).map_err(schema_error)?;
        table
            .set("output_name", context.output_name)
            .map_err(schema_error)?;
        table
            .set("output_scale", context.output_scale)
            .map_err(schema_error)?;
        let value = function
            .call::<Value>(table)
            .map_err(|_| ScriptError::Invalid {
                reason: "callback_failed",
            })?;
        let result = decode_callback_result(value)?;
        if let CallbackResult::ProviderCommand(command) = result {
            let kind = command.kind();
            let outcome = command.execute(providers);
            // A provider method can alter state even when its reply is lost.
            // Drop every generated-menu result before another invocation can
            // observe a stale snapshot.
            generation.factory_cache.clear();
            return Ok(CallbackOutcome::ProviderCommand { kind, outcome });
        }
        Ok(match result {
            CallbackResult::None => CallbackOutcome::None,
            CallbackResult::Action(action) => CallbackOutcome::Action(action),
            CallbackResult::ProviderCommand(_) => unreachable!("handled above"),
        })
    })();
    match result {
        Ok(CallbackOutcome::None) => ScriptEvent::CallbackCompleted {
            invocation_id,
            leaf_id,
            action: None,
        },
        Ok(CallbackOutcome::Action(action)) => ScriptEvent::CallbackCompleted {
            invocation_id,
            leaf_id,
            action: Some(action),
        },
        Ok(CallbackOutcome::ProviderCommand { kind, outcome }) => match outcome {
            Ok(()) => ScriptEvent::ProviderCommandCompleted {
                invocation_id,
                leaf_id,
                command: kind.as_str(),
            },
            Err(error) => ScriptEvent::ProviderCommandFailed {
                invocation_id,
                leaf_id,
                command: kind.as_str(),
                reason: error.as_str(),
            },
        },
        Err(error) => ScriptEvent::CallbackFailed {
            invocation_id,
            leaf_id,
            reason: error.log_reason(),
        },
    }
}

enum CallbackOutcome {
    None,
    Action(Action),
    ProviderCommand {
        kind: crate::context_providers::ProviderCommandKind,
        outcome: Result<(), crate::context_providers::ProviderCommandError>,
    },
}

fn prepare_dynamic_menu(
    generation: Option<&mut LuaGeneration>,
    generation_id: GenerationId,
    menu_id: &str,
    context: &MenuFactoryContext,
    providers: &ContextSnapshot,
    provider_revision: u64,
) -> ScriptEvent {
    let invocation_id = context.invocation_id;
    let result = (|| {
        let generation = generation.ok_or(ScriptError::Invalid {
            reason: "stale_generation",
        })?;
        if let Some((menu, icons)) =
            cached_dynamic_menu(generation, menu_id, context, provider_revision)
        {
            return Ok((menu, icons, true));
        }
        let key = generation
            .factories
            .get(menu_id)
            .ok_or(ScriptError::Invalid {
                reason: "missing_factory",
            })?;
        generation.budget.store(0, Ordering::Relaxed);
        let factory: Function =
            generation
                .lua
                .registry_value(key)
                .map_err(|_| ScriptError::Invalid {
                    reason: "missing_factory",
                })?;
        let table = activation_context_table(&generation.lua, context)?;
        install_provider_context(&generation.lua, &table, providers)?;
        let value = factory
            .call::<Value>(table)
            .map_err(|_| ScriptError::Invalid {
                reason: "factory_failed",
            })?;
        let Value::Table(items) = value else {
            return Err(ScriptError::Invalid {
                reason: "factory_result_shape",
            });
        };

        let mut new_handlers = HashMap::new();
        let mut next_handler = generation.next_handler;
        let decoded = decode_array::<Table>(items)?
            .into_iter()
            .map(|item| decode_item(&generation.lua, &item, &mut new_handlers, &mut next_handler))
            .collect::<Result<Vec<_>, _>>()?;

        let mut raw = generation.raw_template.clone();
        let target =
            raw.menus
                .iter_mut()
                .find(|menu| menu.id == menu_id)
                .ok_or(ScriptError::Invalid {
                    reason: "missing_factory_menu",
                })?;
        target.items = decoded;
        let still_dynamic = generation
            .factories
            .keys()
            .filter(|id| id.as_str() != menu_id)
            .cloned()
            .collect::<HashSet<_>>();
        let config = Arc::new(config::validate_raw_config_with_dynamic_menus(
            raw,
            &still_dynamic,
        )?);
        let menu = config.menu(menu_id).ok_or(ScriptError::Invalid {
            reason: "missing_factory_menu",
        })?;
        let icons = Arc::new(IconCatalog::prepare(&config));

        if let Some(previous) = generation.factory_handlers.remove(menu_id) {
            for handler in previous {
                generation.handlers.remove(&handler);
            }
        }
        let installed_handlers = new_handlers.keys().copied().collect();
        generation.handlers.extend(new_handlers);
        generation
            .factory_handlers
            .insert(menu_id.to_owned(), installed_handlers);
        generation.next_handler = next_handler;
        generation.factory_cache.insert(
            menu_id.to_owned(),
            FactoryCacheEntry {
                context: context.clone(),
                provider_revision,
                menu: Arc::clone(&menu),
                icons: Arc::clone(&icons),
            },
        );
        Ok((menu, icons, false))
    })();

    menu_preparation_event(result, invocation_id, generation_id, menu_id)
}

fn menu_preparation_event(
    result: Result<(Arc<config::MenuSnapshot>, Arc<IconCatalog>, bool), ScriptError>,
    invocation_id: u64,
    generation: GenerationId,
    menu_id: &str,
) -> ScriptEvent {
    match result {
        Ok((menu, icons, cache_hit)) => ScriptEvent::MenuPrepared {
            invocation_id,
            generation,
            menu_id: menu_id.to_owned(),
            menu,
            icons,
            cache_hit,
        },
        Err(error) => ScriptEvent::MenuPreparationFailed {
            invocation_id,
            generation,
            menu_id: menu_id.to_owned(),
            reason: error.log_reason(),
        },
    }
}

fn cached_dynamic_menu(
    generation: &LuaGeneration,
    menu_id: &str,
    context: &MenuFactoryContext,
    provider_revision: u64,
) -> Option<(Arc<config::MenuSnapshot>, Arc<IconCatalog>)> {
    generation
        .factory_cache
        .get(menu_id)
        .filter(|cached| {
            cached.context == *context && cached.provider_revision == provider_revision
        })
        .map(|cached| (Arc::clone(&cached.menu), Arc::clone(&cached.icons)))
}

fn activation_context_table(lua: &Lua, context: &MenuFactoryContext) -> Result<Table, ScriptError> {
    let table = lua.create_table().map_err(|_| ScriptError::Invalid {
        reason: "context_creation",
    })?;
    table
        .set("invocation_id", context.invocation_id)
        .map_err(schema_error)?;
    table
        .set("menu_id", context.menu_id.as_str())
        .map_err(schema_error)?;
    table.set("source", context.source).map_err(schema_error)?;
    table
        .set("output_name", context.output_name.as_str())
        .map_err(schema_error)?;
    table
        .set("output_scale", context.output_scale)
        .map_err(schema_error)?;
    Ok(table)
}

fn install_provider_context(
    lua: &Lua,
    root: &Table,
    context: &ContextSnapshot,
) -> Result<(), ScriptError> {
    let time = lua.create_table().map_err(schema_error)?;
    time.set(
        "unix_ms",
        i64::try_from(context.time.unix_ms).unwrap_or(i64::MAX),
    )
    .map_err(schema_error)?;
    time.set(
        "unix_seconds",
        i64::try_from(context.time.unix_seconds).unwrap_or(i64::MAX),
    )
    .map_err(schema_error)?;
    root.set("time", time).map_err(schema_error)?;

    install_desktop_context(lua, root, context)?;
    install_media_context(lua, root, context)?;
    install_bluetooth_context(lua, root, context)?;
    install_scalar_provider_context(lua, root, context)
}

fn install_desktop_context(
    lua: &Lua,
    root: &Table,
    context: &ContextSnapshot,
) -> Result<(), ScriptError> {
    let desktop = lua.create_table().map_err(schema_error)?;
    desktop
        .set("available", context.desktop.available)
        .map_err(schema_error)?;
    let window = lua.create_table().map_err(schema_error)?;
    window
        .set("class", context.desktop.window.class.as_str())
        .map_err(schema_error)?;
    window
        .set("title", context.desktop.window.title.as_str())
        .map_err(schema_error)?;
    window
        .set("pid", context.desktop.window.pid)
        .map_err(schema_error)?;
    window
        .set("workspace_id", context.desktop.window.workspace.id)
        .map_err(schema_error)?;
    window
        .set(
            "workspace_name",
            context.desktop.window.workspace.name.as_str(),
        )
        .map_err(schema_error)?;
    desktop.set("active_window", window).map_err(schema_error)?;
    let workspace = lua.create_table().map_err(schema_error)?;
    workspace
        .set("id", context.desktop.workspace.id)
        .map_err(schema_error)?;
    workspace
        .set("name", context.desktop.workspace.name.as_str())
        .map_err(schema_error)?;
    workspace
        .set("monitor", context.desktop.workspace.monitor.as_str())
        .map_err(schema_error)?;
    desktop.set("workspace", workspace).map_err(schema_error)?;
    root.set("desktop", desktop).map_err(schema_error)
}

fn install_media_context(
    lua: &Lua,
    root: &Table,
    context: &ContextSnapshot,
) -> Result<(), ScriptError> {
    let media = lua.create_table().map_err(schema_error)?;
    media
        .set("available", context.media.available)
        .map_err(schema_error)?;
    media
        .set("player", context.media.player.as_str())
        .map_err(schema_error)?;
    media
        .set("playback_status", context.media.playback_status.as_str())
        .map_err(schema_error)?;
    media
        .set("title", context.media.title.as_str())
        .map_err(schema_error)?;
    let artists = lua.create_table().map_err(schema_error)?;
    for (index, artist) in context.media.artists.iter().enumerate() {
        artists
            .set(index.saturating_add(1), artist.as_str())
            .map_err(schema_error)?;
    }
    media.set("artists", artists).map_err(schema_error)?;
    root.set("media", media).map_err(schema_error)
}

fn install_bluetooth_context(
    lua: &Lua,
    root: &Table,
    context: &ContextSnapshot,
) -> Result<(), ScriptError> {
    let bluetooth = lua.create_table().map_err(schema_error)?;
    bluetooth
        .set("available", context.bluetooth.available)
        .map_err(schema_error)?;
    let devices = lua.create_table().map_err(schema_error)?;
    for (index, device) in context.bluetooth.devices.iter().enumerate() {
        let value = lua.create_table().map_err(schema_error)?;
        value.set("id", device.id.as_str()).map_err(schema_error)?;
        value
            .set("name", device.name.as_str())
            .map_err(schema_error)?;
        value
            .set("connected", device.connected)
            .map_err(schema_error)?;
        value.set("paired", device.paired).map_err(schema_error)?;
        devices
            .set(index.saturating_add(1), value)
            .map_err(schema_error)?;
    }
    bluetooth.set("devices", devices).map_err(schema_error)?;
    root.set("bluetooth", bluetooth).map_err(schema_error)
}

fn install_scalar_provider_context(
    lua: &Lua,
    root: &Table,
    context: &ContextSnapshot,
) -> Result<(), ScriptError> {
    let audio = lua.create_table().map_err(schema_error)?;
    audio
        .set("available", context.audio.available)
        .map_err(schema_error)?;
    audio
        .set("volume", context.audio.volume)
        .map_err(schema_error)?;
    audio
        .set("muted", context.audio.muted)
        .map_err(schema_error)?;
    root.set("audio", audio).map_err(schema_error)?;

    let network = lua.create_table().map_err(schema_error)?;
    network
        .set("available", context.network.available)
        .map_err(schema_error)?;
    network
        .set("state", context.network.state)
        .map_err(schema_error)?;
    network
        .set("state_name", network_state_name(context.network.state))
        .map_err(schema_error)?;
    network
        .set("connectivity", context.network.connectivity)
        .map_err(schema_error)?;
    network
        .set(
            "connectivity_name",
            connectivity_name(context.network.connectivity),
        )
        .map_err(schema_error)?;
    network
        .set(
            "primary_connection",
            context.network.primary_connection.as_str(),
        )
        .map_err(schema_error)?;
    root.set("network", network).map_err(schema_error)?;

    let battery = lua.create_table().map_err(schema_error)?;
    battery
        .set("available", context.battery.available)
        .map_err(schema_error)?;
    battery
        .set("percentage", context.battery.percentage)
        .map_err(schema_error)?;
    battery
        .set("state", context.battery.state)
        .map_err(schema_error)?;
    battery
        .set("state_name", battery_state_name(context.battery.state))
        .map_err(schema_error)?;
    battery
        .set("seconds_remaining", context.battery.seconds_remaining)
        .map_err(schema_error)?;
    root.set("battery", battery).map_err(schema_error)?;
    Ok(())
}

const fn network_state_name(state: u32) -> &'static str {
    match state {
        10 => "asleep",
        20 => "disconnected",
        30 => "disconnecting",
        40 => "connecting",
        50 => "connected_local",
        60 => "connected_site",
        70 => "connected_global",
        _ => "unknown",
    }
}

const fn connectivity_name(connectivity: u32) -> &'static str {
    match connectivity {
        1 => "none",
        2 => "portal",
        3 => "limited",
        4 => "full",
        _ => "unknown",
    }
}

const fn battery_state_name(state: u32) -> &'static str {
    match state {
        1 => "charging",
        2 => "discharging",
        3 => "empty",
        4 => "fully_charged",
        5 => "pending_charge",
        6 => "pending_discharge",
        _ => "unknown",
    }
}

fn optional_string(table: &Table, key: &str) -> Result<Option<String>, ScriptError> {
    table.get(key).map_err(schema_error)
}

fn reject_unknown(table: &Table, allowed: &[&str]) -> Result<(), ScriptError> {
    let allowed: HashSet<&str> = allowed.iter().copied().collect();
    for pair in table.clone().pairs::<Value, Value>() {
        let (key, _) = pair.map_err(schema_error)?;
        match key {
            Value::String(key)
                if allowed.contains(key.to_str().map_err(schema_error)?.as_ref()) => {}
            _ => {
                return Err(ScriptError::Invalid {
                    reason: "unknown_field",
                });
            }
        }
    }
    Ok(())
}

#[allow(clippy::needless_pass_by_value)]
fn decode_array<T: mlua::FromLua>(table: Table) -> Result<Vec<T>, ScriptError> {
    let len = table.raw_len();
    let mut integer_keys = 0_usize;
    for pair in table.clone().pairs::<Value, Value>() {
        let (key, _) = pair.map_err(schema_error)?;
        if matches!(key, Value::Integer(value) if value >= 1 && usize::try_from(value).ok().is_some_and(|value| value <= len))
        {
            integer_keys += 1;
        } else {
            return Err(ScriptError::Invalid {
                reason: "array_shape",
            });
        }
    }
    if integer_keys != len {
        return Err(ScriptError::Invalid {
            reason: "array_hole",
        });
    }
    (1..=len)
        .map(|index| table.raw_get(index).map_err(schema_error))
        .collect()
}

fn schema_error(_: mlua::Error) -> ScriptError {
    ScriptError::Invalid {
        reason: "schema_error",
    }
}

/// Validates a Lua config without connecting to Wayland.
///
/// # Errors
///
/// Returns a content-free read, resource-limit, schema, or semantic error.
pub fn check(path: &Path) -> Result<(), ScriptError> {
    let (prepared, _) = load_generation(path, GenerationId(1))?;
    if path
        .file_name()
        .is_some_and(|n| n == "config.toml" || n == "config.nix.toml")
        && let Some(root) = path.parent()
    {
        crate::global_shortcuts::load(root, &prepared.config).map_err(|_| {
            ScriptError::Invalid {
                reason: "invalid_global_shortcuts",
            }
        })?;
    }
    Ok(())
}

#[cfg(test)]
pub(crate) fn load_config_for_test(path: &Path) -> Result<Arc<ValidatedConfig>, ScriptError> {
    load_generation(path, GenerationId(1)).map(|(prepared, _)| prepared.config)
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::sync::atomic::{AtomicU64, Ordering};

    use super::*;

    static NEXT_FILE: AtomicU64 = AtomicU64::new(1);

    struct TempScript(PathBuf);
    impl TempScript {
        fn new(source: &str) -> Self {
            let id = NEXT_FILE.fetch_add(1, Ordering::Relaxed);
            let path =
                std::env::temp_dir().join(format!("swirl-lua-{}-{id}.lua", std::process::id()));
            fs::write(&path, source).expect("write script");
            Self(path)
        }
    }
    impl Drop for TempScript {
        fn drop(&mut self) {
            let _ = fs::remove_file(&self.0);
        }
    }

    fn source(item: &str) -> String {
        format!(
            r#"local swirl = require("swirl.v1")
return swirl.config({{
  default_menu = "main",
  menus = {{{{ id = "main", label = "Main", items = {{{item}}} }}}},
}})"#
        )
    }

    #[test]
    fn center_leaves_accept_commands_and_nested_callbacks() {
        let text = source(r#"{id="folder",label="Folder",center={id="nested",label="Nested",on_activate=function() end},children={{id="a",label="A",action=swirl.exec({"true"})}}}"#)
            .replace("items =", r#"center={id="root",label="Root",action=swirl.exec({"true"})},items ="#);
        let file = TempScript::new(&text);
        let config = load_config_for_test(&file.0).unwrap();
        let snapshot = config.default_menu();
        assert_eq!(snapshot.menu.center_at(&[]).unwrap().id(), "root");
        assert!(
            snapshot
                .menu
                .center_at(&["folder".into()])
                .unwrap()
                .action()
                .unwrap()
                .handler_id()
                .is_some()
        );
    }

    #[test]
    fn pie_accepts_conflicting_angle_preferences_without_losing_their_values() {
        let text = source(r#"{id="a",label="A",angle=270,action=swirl.exec({"true"})}, {id="folder",label="Folder",angle=270,children={{id="x",label="X",angle=0,action=swirl.exec({"true"})},{id="y",label="Y",angle=0,action=swirl.exec({"true"})}}}"#)
            .replace("default_menu =", "theme = {preset='pie'}, default_menu =");
        let file = TempScript::new(&text);
        let config = load_config_for_test(&file.0).unwrap();
        let snapshot = config.default_menu();
        assert_eq!(snapshot.menu.layout, swirl_core::layout::ItemLayout::Equal);
        assert!(
            snapshot
                .menu
                .items
                .iter()
                .all(|item| item.angle().unwrap().degrees().to_bits() == 270.0_f64.to_bits())
        );
        let directional = TempScript::new(&text.replace("preset='pie'", "preset='donut'"));
        assert!(load_config_for_test(&directional.0).is_err());
    }

    #[test]
    fn visual_theme_presets_and_overrides_are_validated_in_lua() {
        use crate::theme::{Labels, Preset};
        let base = source(r#"{id="leaf",label="Leaf",action=swirl.exec({"true"})}"#);
        for preset in ["classic", "round", "hex", "donut", "pie", "clean"] {
            for labels in ["center", "below", "side", "none"] {
                let text = base.replace("default_menu =", &format!(
                    "theme = {{preset={preset:?}, labels={labels:?}, colors={{item=\"#11223388\", selected_icon=\"#abcdef\"}}, label_size=17, item_radius=36, connections=false, shadows=false}}, default_menu ="));
                let file = TempScript::new(&text);
                let config = load_config_for_test(&file.0).unwrap();
                let theme = &config.default_menu().theme;
                assert_eq!(theme.label_size.to_bits(), 17.0_f32.to_bits());
                assert_eq!(
                    theme.colors.item,
                    egui::Color32::from_rgba_unmultiplied(17, 34, 51, 136)
                );
                if labels == "side" {
                    assert_eq!(theme.labels, Labels::Side);
                }
                if preset == "hex" {
                    assert_eq!(theme.preset, Preset::Hex);
                }
            }
        }
        for invalid in [
            "{preset='typo'}",
            "{labels='outside'}",
            "{item_radius=0/0}",
            "{item_radius=65}",
            "{center_radius=0}",
            "{label_size=25}",
            "{label_width=241}",
            "{label_gap=-1}",
            "{border_width=7}",
            "{selected_border_width=9}",
            "{colors={text='private-bad-color'}}",
            "{colors={typo='#123456'}}",
            "{unknown=true}",
        ] {
            let text = base.replace(
                "default_menu =",
                &format!("theme = {invalid}, default_menu ="),
            );
            let file = TempScript::new(&text);
            let error = load_config_for_test(&file.0).unwrap_err();
            assert!(!error.to_string().contains("private-bad-color"));
        }
    }

    #[test]
    fn gradient_lua_schema_validates_stops_angles_and_unknown_fields() {
        let base = source(r#"{id="leaf",label="Leaf",action=swirl.exec({"true"})}"#);
        let config = |gradient: &str| {
            inspect_for_editor(&base.replace(
                "default_menu =",
                &format!("theme = {{gradients = {{item = {gradient}}}}}, default_menu ="),
            ))?
            .validate()
            .map_err(ScriptError::from)
        };
        for valid in [
            "{type='linear',from='#ff000080',to='#00ff0000'}",
            "{type='linear',from='#ff0000',to='#00ff00',angle=360}",
            "{type='radial',from='#abcdef33',to='#ffffff'}",
            "{type='linear',from='#ff000080',to='#00ff0000',space='item',origin={inline=0,block=1},angle=90}",
            "{type='radial',from='#abcdef33',to='#ffffff',space='item',origin={inline=0.25}}",
        ] {
            assert!(config(valid).is_ok(), "{valid}");
        }
        for invalid in [
            "{type='typo',from='#ffffff',to='#ffffff'}",
            "{type='linear',from='private-bad-color',to='#ffffff'}",
            "{type='linear',from='#ffffff',to='#ffffff',angle=0/0}",
            "{type='linear',from='#ffffff',to='#ffffff',angle=361}",
            "{type='linear',from='#ffffff',to='#ffffff',angle=-1}",
            "{type='linear',from='#ffffff'}",
            "{type='radial',from='#ffffff',to='#ffffff',angle=42}",
            "{type='radial',from='#ffffff',to='#ffffff',unknown=true}",
            "{type='linear',from='#ffffff',to='#ffffff',space='invalid'}",
            "{type='linear',from='#ffffff',to='#ffffff',origin={inline=-0.01}}",
            "{type='linear',from='#ffffff',to='#ffffff',origin={block=1.01}}",
            "{type='radial',from='#ffffff',to='#ffffff',origin={inline=0/0}}",
            "{type='radial',from='#ffffff',to='#ffffff',origin={block=1/0}}",
            "{type='linear',from='#ffffff',to='#ffffff',origin={x=0.5}}",
        ] {
            let error = config(invalid).unwrap_err();
            assert!(!error.to_string().contains("private-bad-color"));
        }
    }

    #[test]
    fn menu_conditions_route_in_source_order_and_guard_explicit_requests() {
        let file = TempScript::new(
            r#"local s=require("swirl.v1")
return s.config({default_menu="main",menus={
  {id="main",label="Main",items={{id="m",label="M",action=s.exec({"true"})}}},
  {id="z-browser",label="Browser",when={application="firefox*",window_title="*Docs*"},
    items=function(ctx) return {{id="z",label="Z",action=s.exec({"true"})}} end},
  {id="a-left",label="Left",when={screen_region={x=0,y=0,width=0.5,height=1,output="DP-1"}},
    items={{id="a",label="A",action=s.exec({"true"})}}}
}})"#,
        );
        let config = load_config_for_test(&file.0).unwrap();
        let window = crate::hyprland::ActiveWindow {
            class: "firefox".into(),
            title: "Docs".into(),
            ..Default::default()
        };
        let left = crate::conditions::tests::pointer(100.0, 100.0);
        let right = crate::conditions::tests::pointer(1500.0, 100.0);
        assert_eq!(
            config.resolve_menu("main", Some(&window), &left),
            Some("z-browser")
        );
        assert_eq!(config.resolve_menu("main", None, &left), Some("a-left"));
        assert_eq!(config.resolve_menu("main", None, &right), Some("main"));
        assert_eq!(config.resolve_menu("a-left", Some(&window), &right), None);
        assert_eq!(
            config.resolve_menu("a-left", Some(&window), &left),
            Some("a-left")
        );
        assert_eq!(config.resolve_menu("z-browser", None, &left), None);
        assert_eq!(config.resolve_menu("missing", None, &left), None);
        assert!(config.condition_needs_window("main"));
        assert!(!config.condition_needs_window("a-left"));
    }

    #[test]
    fn invalid_conditions_reject_the_entire_configuration() {
        for condition in [
            "{}",
            "{application=''}",
            "{typo='firefox'}",
            "{screen_region={x=0,y=0,width=2,height=1}}",
            "{screen_region={x=0,y=0,width=0.5}}",
            "{screen_region={x=0,y=0,width=0.5,height=1,typo=1}}",
        ] {
            let source = source(r#"{id="leaf",label="Leaf",action=swirl.exec({"true"})}"#).replace(
                "label = \"Main\",",
                &format!("label = \"Main\", when = {condition},"),
            );
            let file = TempScript::new(&source);
            assert!(load_config_for_test(&file.0).is_err(), "{condition}");
        }
    }

    #[test]
    fn keyboard_actions_and_macros_are_validated_before_publication() {
        for action in [
            r#"swirl.hotkey("Ctrl+Shift+p")"#,
            r#"swirl.paste("Привет 👋\nnext line", "Ctrl+Shift+v")"#,
            r#"swirl.macro({swirl.key_down("Ctrl"), swirl.hotkey("a"), swirl.delay(20), swirl.key_up("Ctrl"), swirl.paste("text")})"#,
        ] {
            let file = TempScript::new(&source(&format!(
                "{{id='input',label='Input',action={action}}}"
            )));
            let config = load_config_for_test(&file.0).unwrap();
            assert!(matches!(
                config.default_menu().menu.items[0].action(),
                Some(Action::Input { .. })
            ));
        }
        for action in [
            r#"swirl.hotkey("Not_A_Real_Key")"#,
            r#"swirl.macro({swirl.key_down("Ctrl")})"#,
            "swirl.macro({swirl.delay(30001)})",
            r#"swirl.macro({swirl.exec({"true"})})"#,
            r#"swirl.macro({swirl.key_down("Ctrl"),swirl.paste("text"),swirl.key_up("Ctrl")})"#,
        ] {
            let file = TempScript::new(&source(&format!(
                "{{id='input',label='Input',action={action}}}"
            )));
            assert!(load_config_for_test(&file.0).is_err(), "{action}");
        }
    }

    #[test]
    fn callbacks_can_return_keyboard_actions_with_the_same_validation() {
        let lua = Lua::new();
        let module = build_module(&lua).unwrap();
        lua.globals().set("swirl", module).unwrap();
        let value = lua.load(r#"return swirl.paste("hello")"#).eval().unwrap();
        assert!(matches!(
            decode_callback_result(value).unwrap(),
            CallbackResult::Action(Action::Input { .. })
        ));
        let value = lua
            .load(r#"return swirl.macro({swirl.key_down("Ctrl")})"#)
            .eval()
            .unwrap();
        assert!(decode_callback_result(value).is_err());
    }

    #[test]
    fn item_shortcuts_validate_per_ring_and_preserve_nested_reuse() {
        let items = r#"{id="folder",label="Folder",shortcut="a",children={
            {id="child",label="Child",shortcut="A",action=swirl.exec({"true"})}}},
            {id="leaf",label="Leaf",shortcut="F12",action=swirl.exec({"true"})}"#;
        let file = TempScript::new(&source(items));
        let config = load_config_for_test(&file.0).unwrap();
        let menu = config.default_menu();
        assert_eq!(
            menu.menu.items[0].shortcut(),
            Some(swirl_core::menu::ItemShortcut::Character('a'))
        );
        assert_eq!(
            menu.menu.items[0].children().unwrap()[0].shortcut(),
            menu.menu.items[0].shortcut()
        );
        for key in [
            "A",
            "Escape",
            "Return",
            "BackSpace",
            "Left",
            "1",
            " ",
            "Ctrl+a",
            "F36",
            "",
        ] {
            let file = TempScript::new(&source(
                &items.replace("shortcut=\"F12\"", &format!("shortcut={key:?}")),
            ));
            assert!(load_config_for_test(&file.0).is_err(), "accepted {key:?}");
        }
        let file = TempScript::new(&source(&items.replace("shortcut=\"F12\"", "shortcut=42")));
        assert!(load_config_for_test(&file.0).is_err());
    }

    #[test]
    fn menu_modes_are_opt_in_and_survive_factory_preparation() {
        let text = r#"local swirl = require("swirl.v1")
return swirl.config({default_menu="main",theme={preset="pie",labels="side",colors={text='#abcdee'}},menus={{
id="main", label="Main", behavior={centered=true,anchored=true,hover=true,click_required=true,release_to_activate=true},
items=function(ctx) return {{id="leaf",label="Leaf",shortcut="a",action=swirl.exec({"true"})}} end
}}})"#;
        let file = TempScript::new(text);
        let (prepared, mut generation) = load_generation(&file.0, GenerationId(1)).unwrap();
        assert_eq!(
            prepared.config.default_menu().behavior,
            config::MenuBehavior {
                centered: true,
                anchored: true,
                hover: true,
                click_required: true,
                release_to_activate: true
            }
        );
        let event = prepare_dynamic_menu(
            Some(&mut generation),
            GenerationId(1),
            "main",
            &MenuFactoryContext {
                invocation_id: 1,
                menu_id: "main".to_owned(),
                source: "control",
                output_name: "DP-1".to_owned(),
                output_scale: 1.0,
            },
            &ContextSnapshot::default(),
            1,
        );
        let ScriptEvent::MenuPrepared { menu, .. } = event else {
            panic!("factory should prepare")
        };
        assert_eq!(menu.behavior, prepared.config.default_menu().behavior);
        assert_eq!(menu.theme, prepared.config.default_menu().theme);
        assert_eq!(menu.theme.preset, crate::theme::Preset::Pie);
        assert_eq!(menu.menu.layout, swirl_core::layout::ItemLayout::Equal);
        assert_eq!(
            menu.menu.items[0].shortcut(),
            Some(swirl_core::menu::ItemShortcut::Character('a'))
        );
        for bad in [
            "{hover=1}",
            "{centered='yes'}",
            "{click_required=1}",
            "{release_to_activate=1}",
            "{unknown=true}",
        ] {
            let file = TempScript::new(&text.replace(
                "{centered=true,anchored=true,hover=true,click_required=true,release_to_activate=true}",
                bad,
            ));
            assert!(load_generation(&file.0, GenerationId(1)).is_err());
        }
        let plain = TempScript::new(&source(
            r#"{id="leaf",label="Leaf",action=swirl.exec({"true"})}"#,
        ));
        let (prepared, _) = load_generation(&plain.0, GenerationId(1)).unwrap();
        assert_eq!(
            prepared.config.default_menu().behavior,
            config::MenuBehavior::default()
        );
    }

    #[test]
    fn static_menus_do_not_start_provider_monitoring() {
        let file = TempScript::new(&source(
            r#"{id="folder",label="Folder",children={
                {id="leaf",label="Leaf",action=swirl.exec({"true"})}
            }}"#,
        ));
        let mut providers = None;
        let (_, generation) =
            load_worker_generation(&file.0, GenerationId(1), &mut providers).unwrap();
        assert!(!generation.needs_providers());
        assert!(providers.is_none());
    }

    #[test]
    fn callbacks_require_provider_monitoring() {
        let file = TempScript::new(&source(
            r#"{id="leaf",label="Leaf",on_activate=function(ctx) return nil end}"#,
        ));
        let (_, generation) = load_generation(&file.0, GenerationId(1)).unwrap();
        assert!(generation.needs_providers());
    }

    #[test]
    #[allow(clippy::float_cmp)]
    fn item_angles_accept_fractional_nested_and_automatic_items() {
        let file = TempScript::new(&source(
            r#"{
            id = "folder", label = "Folder", angle = 270, children = {
                { id = "fixed", label = "Fixed", angle = 42.5, action = swirl.exec({"true"}) },
                { id = "auto", label = "Auto", action = swirl.exec({"true"}) },
            }
        }"#,
        ));
        let (prepared, _) = load_generation(&file.0, GenerationId(7)).unwrap();
        let menu = &prepared.config.default_menu().menu;
        assert_eq!(menu.items[0].angle().unwrap().degrees(), 270.0);
        assert_eq!(
            menu.item_by_id("fixed").unwrap().angle().unwrap().degrees(),
            42.5
        );
        assert!(menu.item_by_id("auto").unwrap().angle().is_none());
    }

    #[test]
    fn rejects_invalid_and_duplicate_item_angles() {
        for angle in ["-1", "360", "0/0", "math.huge", "true", "'90'"] {
            let file = TempScript::new(&source(&format!(
                "{{ id = 'bad', label = 'Bad', angle = {angle}, action = swirl.exec({{'true'}}) }}"
            )));
            assert!(
                load_generation(&file.0, GenerationId(7)).is_err(),
                "{angle}"
            );
        }
        let siblings = r"{id='a',label='A',angle=90,action=swirl.exec({'true'})},
            {id='b',label='B',angle=90,action=swirl.exec({'true'})}";
        for items in [
            siblings.to_owned(),
            format!("{{id='folder',label='Folder',children={{{siblings}}}}}"),
        ] {
            let file = TempScript::new(&source(&items));
            assert!(load_generation(&file.0, GenerationId(7)).is_err());
        }
    }

    #[test]
    fn lua_menu_depth_accepts_sixteen_levels_and_rejects_seventeen() {
        for depth in [4, 16, 17] {
            let mut item = format!(
                r#"{{ id = "item-{depth}", label = "Leaf", action = swirl.exec({{ "true" }}) }}"#
            );
            for level in (1..depth).rev() {
                item = format!(
                    r#"{{ id = "item-{level}", label = "Folder", children = {{ {item} }} }}"#
                );
            }
            let file = TempScript::new(&source(&item));
            let result = load_generation(&file.0, GenerationId(1));
            assert_eq!(result.is_ok(), depth <= 16, "item depth {depth}");
        }
    }

    #[test]
    fn loads_static_actions_and_post_hide_callbacks() {
        let file = TempScript::new(&source(
            r#"{
          id = "dynamic", label = "Dynamic",
          on_activate = function(ctx)
            if ctx.source == "portal" then return swirl.open("https://example.invalid") end
            return nil
          end,
        }"#,
        ));
        let (prepared, mut generation) =
            load_generation(&file.0, GenerationId(7)).expect("valid Lua");
        let menu = prepared.config.default_menu();
        let action = menu
            .menu
            .item_by_id("dynamic")
            .and_then(swirl_core::menu::MenuItem::action)
            .expect("callback action");
        let handler = action.handler_id().expect("handler id");
        let event = invoke_callback(
            Some(&mut generation),
            handler,
            CallbackContext {
                invocation_id: 42,
                menu_id: "main".to_owned(),
                item_id: "dynamic".to_owned(),
                source: "portal",
                output_name: "DP-1".to_owned(),
                output_scale: 1.25,
            },
            &ContextSnapshot::default(),
        );
        assert!(
            matches!(event, ScriptEvent::CallbackCompleted { invocation_id: 42, action: Some(Action::Open { target }), .. } if target == "https://example.invalid")
        );
    }

    #[test]
    fn lua_interaction_decodes_opt_in_sticky_taps_strictly() {
        let valid = TempScript::new(
            r#"local swirl = require("swirl.v1")
return swirl.config({
  default_menu = "main",
  interaction = { sticky_tap_ms = 275 },
  menus = {{ id = "main", label = "Main", items = {
    { id = "leaf", label = "Leaf", action = swirl.exec({ "true" }) },
  } }},
})"#,
        );
        let (prepared, _) = load_generation(&valid.0, GenerationId(8)).expect("valid sticky mode");
        assert_eq!(prepared.config.interaction().sticky_tap_ms, 275);

        let invalid = TempScript::new(
            r#"local swirl = require("swirl.v1")
return swirl.config({
  default_menu = "main",
  interaction = { sticky_tap_ms = 2001 },
  menus = {{ id = "main", label = "Main", items = {
    { id = "leaf", label = "Leaf", action = swirl.exec({ "true" }) },
  } }},
})"#,
        );
        let Err(error) = load_generation(&invalid.0, GenerationId(9)) else {
            panic!("oversized sticky window must fail")
        };
        assert_eq!(error.log_reason(), "semantic_error");
    }

    #[test]
    #[allow(clippy::float_cmp)]
    fn prepares_open_time_items_from_captured_context() {
        let file = TempScript::new(
            r#"local swirl = require("swirl.v1")
return swirl.config({
  default_menu = "main",
  menus = {{
    id = "main", label = "Main",
    items = function(ctx)
      return {{
        id = "contextual",
        label = ctx.source .. " on " .. ctx.output_name,
        angle = 123.5,
        action = swirl.exec({ "true" }),
      }}
    end,
  }},
})"#,
        );
        let (prepared, mut generation) =
            load_generation(&file.0, GenerationId(9)).expect("valid factory config");
        assert!(generation.needs_providers());
        assert!(prepared.dynamic_menus.contains("main"));
        assert!(prepared.config.default_menu().menu.items.is_empty());

        let event = prepare_dynamic_menu(
            Some(&mut generation),
            GenerationId(9),
            "main",
            &MenuFactoryContext {
                invocation_id: 77,
                menu_id: "main".to_owned(),
                source: "portal",
                output_name: "DP-3".to_owned(),
                output_scale: 2.0,
            },
            &ContextSnapshot::default(),
            1,
        );
        let ScriptEvent::MenuPrepared {
            invocation_id,
            menu,
            ..
        } = event
        else {
            panic!("factory should prepare a menu")
        };
        assert_eq!(invocation_id, 77);
        assert_eq!(menu.menu.items[0].label(), "portal on DP-3");
        assert_eq!(menu.menu.items[0].angle().unwrap().degrees(), 123.5);
    }

    #[test]
    fn installs_every_built_in_provider_in_one_stable_context_shape() {
        use crate::context_providers::{
            AudioContext, BatteryContext, BluetoothContext, BluetoothDevice, DesktopContext,
            MediaContext, NetworkContext, TimeContext,
        };
        use crate::hyprland::{ActiveWindow, ActiveWorkspace, WorkspaceReference};

        let lua = Lua::new();
        let root = lua.create_table().expect("context root");
        let snapshot = ContextSnapshot {
            time: TimeContext {
                unix_ms: 1_234,
                unix_seconds: 1,
            },
            desktop: DesktopContext {
                available: true,
                window: ActiveWindow {
                    class: "firefox".to_owned(),
                    title: "Docs".to_owned(),
                    pid: 42,
                    workspace: WorkspaceReference {
                        id: 3,
                        name: "web".to_owned(),
                    },
                },
                workspace: ActiveWorkspace {
                    id: 3,
                    name: "web".to_owned(),
                    monitor: "DP-1".to_owned(),
                },
            },
            media: MediaContext {
                available: true,
                player: "org.mpris.MediaPlayer2.demo".to_owned(),
                playback_status: "Playing".to_owned(),
                title: "Track".to_owned(),
                artists: vec!["Artist".to_owned()],
            },
            bluetooth: BluetoothContext {
                available: true,
                devices: vec![BluetoothDevice {
                    id: "/org/bluez/hci0/dev_00".to_owned(),
                    name: "Headphones".to_owned(),
                    connected: true,
                    paired: true,
                }],
            },
            audio: AudioContext {
                available: true,
                volume: 0.5,
                muted: false,
            },
            network: NetworkContext {
                available: true,
                state: 70,
                connectivity: 4,
                primary_connection: "Home".to_owned(),
            },
            battery: BatteryContext {
                available: true,
                percentage: 80.0,
                state: 1,
                seconds_remaining: 3_600,
            },
        };
        install_provider_context(&lua, &root, &snapshot).expect("provider context");

        let desktop = root.get::<Table>("desktop").expect("desktop table");
        let window = desktop.get::<Table>("active_window").expect("window table");
        assert_eq!(window.get::<String>("class").expect("class"), "firefox");
        let media = root.get::<Table>("media").expect("media table");
        assert_eq!(
            media
                .get::<Table>("artists")
                .expect("artists")
                .get::<String>(1)
                .expect("first artist"),
            "Artist"
        );
        let bluetooth = root.get::<Table>("bluetooth").expect("bluetooth table");
        assert!(
            bluetooth
                .get::<Table>("devices")
                .expect("devices")
                .get::<Table>(1)
                .expect("first device")
                .get::<bool>("connected")
                .expect("connected")
        );
        assert_eq!(
            root.get::<Table>("network")
                .expect("network")
                .get::<String>("primary_connection")
                .expect("connection"),
            "Home"
        );
        assert_eq!(
            root.get::<Table>("battery")
                .expect("battery")
                .get::<i64>("seconds_remaining")
                .expect("remaining"),
            3_600
        );
    }

    #[test]
    fn factory_callbacks_are_registered_in_the_same_generation() {
        let file = TempScript::new(
            r#"local swirl = require("swirl.v1")
return swirl.config({
  default_menu = "main",
  menus = {{ id = "main", label = "Main", items = function(_)
    return {{ id = "later", label = "Later", on_activate = function(ctx)
      return swirl.open("https://" .. ctx.item_id .. ".invalid")
    end }}
  end }},
})"#,
        );
        let (_, mut generation) =
            load_generation(&file.0, GenerationId(10)).expect("valid factory config");
        let prepared = prepare_dynamic_menu(
            Some(&mut generation),
            GenerationId(10),
            "main",
            &MenuFactoryContext {
                invocation_id: 88,
                menu_id: "main".to_owned(),
                source: "control",
                output_name: "DP-1".to_owned(),
                output_scale: 1.0,
            },
            &ContextSnapshot::default(),
            1,
        );
        let ScriptEvent::MenuPrepared { menu, .. } = prepared else {
            panic!("factory should prepare a menu")
        };
        let handler = menu.menu.items[0]
            .action()
            .and_then(Action::handler_id)
            .expect("factory callback handler");
        let event = invoke_callback(
            Some(&mut generation),
            handler,
            CallbackContext {
                invocation_id: 88,
                menu_id: "main".to_owned(),
                item_id: "later".to_owned(),
                source: "control",
                output_name: "DP-1".to_owned(),
                output_scale: 1.0,
            },
            &ContextSnapshot::default(),
        );
        assert!(
            matches!(event, ScriptEvent::CallbackCompleted { action: Some(Action::Open { target }), .. } if target == "https://later.invalid")
        );
    }

    #[test]
    fn rejects_empty_or_invalid_factory_results_without_publishing_them() {
        for result in ["{}", "'not items'"] {
            let file = TempScript::new(&format!(
                r#"local swirl = require("swirl.v1")
return swirl.config({{default_menu="main", menus={{{{id="main",label="Main",items=function(_) return {result} end}}}}}})"#
            ));
            let (_, mut generation) =
                load_generation(&file.0, GenerationId(11)).expect("factory is loadable");
            let event = prepare_dynamic_menu(
                Some(&mut generation),
                GenerationId(11),
                "main",
                &MenuFactoryContext {
                    invocation_id: 99,
                    menu_id: "main".to_owned(),
                    source: "control",
                    output_name: "DP-1".to_owned(),
                    output_scale: 1.0,
                },
                &ContextSnapshot::default(),
                1,
            );
            assert!(matches!(
                event,
                ScriptEvent::MenuPreparationFailed {
                    invocation_id: 99,
                    ..
                }
            ));
        }
    }

    #[test]
    fn typed_provider_constructors_decode_to_bounded_capabilities() {
        let (lua, _, _) = new_lua().expect("Lua");
        for (expression, expected) in [
            (
                "swirl.media.play_pause()",
                ProviderCommand::Media(MediaCommand::PlayPause { player: None }),
            ),
            (
                "swirl.media.next('org.mpris.MediaPlayer2.test')",
                ProviderCommand::Media(MediaCommand::Next {
                    player: Some("org.mpris.MediaPlayer2.test".to_owned()),
                }),
            ),
            (
                "swirl.bluetooth.toggle('/org/bluez/hci0/dev_TEST')",
                ProviderCommand::Bluetooth(BluetoothCommand::Toggle {
                    device: "/org/bluez/hci0/dev_TEST".to_owned(),
                }),
            ),
            (
                "swirl.audio.set_volume(0.42)",
                ProviderCommand::Audio(AudioCommand::SetVolume { volume: 0.42 }),
            ),
            (
                "swirl.audio.toggle_mute()",
                ProviderCommand::Audio(AudioCommand::ToggleMute),
            ),
        ] {
            let value = lua
                .load(format!(
                    "local swirl = require('swirl.v1'); return {expression}"
                ))
                .eval::<Value>()
                .expect("constructor");
            let CallbackResult::ProviderCommand(actual) =
                decode_callback_result(value).expect("typed result")
            else {
                panic!("expected provider command")
            };
            assert_eq!(actual, expected);
        }
    }

    #[test]
    fn provider_command_attempt_invalidates_the_dynamic_menu_cache() {
        let file = TempScript::new(
            r#"local swirl = require("swirl.v1")
return swirl.config({
  default_menu = "dynamic",
  menus = {
    { id = "dynamic", label = "Dynamic", items = function(_)
      return {{ id = "leaf", label = "Leaf", action = swirl.exec({ "true" }) }}
    end },
    { id = "controls", label = "Controls", items = {
      { id = "mute", label = "Mute", on_activate = function(_)
        return swirl.audio.toggle_mute()
      end },
    } },
  },
})"#,
        );
        let (prepared, mut generation) =
            load_generation(&file.0, GenerationId(12)).expect("valid config");
        let context = MenuFactoryContext {
            invocation_id: 123,
            menu_id: "dynamic".to_owned(),
            source: "control",
            output_name: "DP-1".to_owned(),
            output_scale: 1.0,
        };
        assert!(matches!(
            prepare_dynamic_menu(
                Some(&mut generation),
                GenerationId(12),
                "dynamic",
                &context,
                &ContextSnapshot::default(),
                1,
            ),
            ScriptEvent::MenuPrepared {
                cache_hit: false,
                ..
            }
        ));
        assert!(matches!(
            prepare_dynamic_menu(
                Some(&mut generation),
                GenerationId(12),
                "dynamic",
                &context,
                &ContextSnapshot::default(),
                1,
            ),
            ScriptEvent::MenuPrepared {
                cache_hit: true,
                ..
            }
        ));
        let handler = prepared
            .config
            .menu("controls")
            .expect("controls")
            .menu
            .item_by_id("mute")
            .and_then(swirl_core::menu::MenuItem::action)
            .and_then(Action::handler_id)
            .expect("handler");
        assert!(matches!(
            invoke_callback(
                Some(&mut generation),
                handler,
                CallbackContext {
                    invocation_id: 123,
                    menu_id: "controls".to_owned(),
                    item_id: "mute".to_owned(),
                    source: "control",
                    output_name: "DP-1".to_owned(),
                    output_scale: 1.0,
                },
                &ContextSnapshot::default(),
            ),
            ScriptEvent::ProviderCommandFailed {
                command: "audio_toggle_mute",
                reason: "unavailable",
                ..
            }
        ));
        assert!(matches!(
            prepare_dynamic_menu(
                Some(&mut generation),
                GenerationId(12),
                "dynamic",
                &context,
                &ContextSnapshot::default(),
                1,
            ),
            ScriptEvent::MenuPrepared {
                cache_hit: false,
                ..
            }
        ));
    }

    #[test]
    fn provider_revision_invalidates_the_dynamic_menu_cache() {
        let file = TempScript::new(
            r#"local swirl = require("swirl.v1")
return swirl.config({
  default_menu = "dynamic",
  menus = {{ id = "dynamic", label = "Dynamic", items = function(_)
    return {{ id = "leaf", label = "Leaf", action = swirl.exec({ "true" }) }}
  end }},
})"#,
        );
        let (_, mut generation) = load_generation(&file.0, GenerationId(13)).expect("valid config");
        let context = MenuFactoryContext {
            invocation_id: 124,
            menu_id: "dynamic".to_owned(),
            source: "control",
            output_name: "DP-1".to_owned(),
            output_scale: 1.0,
        };
        for (revision, cache_hit) in [(1, false), (1, true), (2, false), (2, true)] {
            assert!(matches!(
                prepare_dynamic_menu(
                    Some(&mut generation),
                    GenerationId(13),
                    "dynamic",
                    &context,
                    &ContextSnapshot::default(),
                    revision,
                ),
                ScriptEvent::MenuPrepared {
                    cache_hit: actual,
                    ..
                } if actual == cache_hit
            ));
        }
    }

    #[test]
    fn provider_command_tables_are_strict_and_diagnostics_are_content_free() {
        let (lua, _, _) = new_lua().expect("Lua");
        let secret = "PRIVATE-provider-target";
        let value = lua
            .load(format!(
                "return {{ __swirl_kind='provider_command', provider='bluetooth', operation='connect', device='{secret}', extra=true }}"
            ))
            .eval::<Value>()
            .expect("table");
        let Err(error) = decode_callback_result(value) else {
            panic!("unknown command field must fail")
        };
        assert_eq!(error.log_reason(), "unknown_field");
        assert!(!format!("{error}").contains(secret));
        assert!(!format!("{error:?}").contains(secret));
    }

    #[test]
    fn sandbox_has_no_process_filesystem_package_debug_or_dynamic_loader() {
        for expression in ["os", "io", "package", "debug", "load", "loadfile", "dofile"] {
            let file = TempScript::new(&format!(
                "assert({expression} == nil)\n{}",
                source(r#"{ id = "leaf", label = "Leaf", action = swirl.exec({ "true" }) }"#)
            ));
            check(&file.0).expect("forbidden global should be absent");
        }
        let file = TempScript::new("return require('anything.else')");
        assert!(matches!(
            check(&file.0),
            Err(ScriptError::Invalid {
                reason: "evaluation_failed"
            })
        ));
    }

    #[test]
    fn instruction_limit_stops_non_terminating_loads() {
        let file = TempScript::new("while true do end");
        assert!(matches!(
            check(&file.0),
            Err(ScriptError::Invalid {
                reason: "evaluation_failed"
            })
        ));
    }

    #[test]
    fn diagnostics_never_include_script_payloads() {
        let secret = "super-secret-action-payload";
        let file = TempScript::new(&format!("return {{ unknown = {secret:?} }}"));
        let error = check(&file.0).expect_err("invalid root");
        assert!(!format!("{error}").contains(secret));
        assert!(!format!("{error:?}").contains(secret));
    }

    #[test]
    fn rejects_unknown_fields_array_holes_and_plain_action_tables() {
        let unknown = TempScript::new(&source(
            r#"{ id = "leaf", label = "Leaf", action = swirl.exec({ "true" }), typo = true }"#,
        ));
        assert!(matches!(
            check(&unknown.0),
            Err(ScriptError::Invalid {
                reason: "unknown_field"
            })
        ));
        let hole = TempScript::new(
            r#"local swirl=require("swirl.v1"); return swirl.config({default_menu="main",menus={[2]={id="main",label="Main",items={}}}})"#,
        );
        assert!(matches!(
            check(&hole.0),
            Err(ScriptError::Invalid {
                reason: "array_shape" | "array_hole"
            })
        ));
        let plain = TempScript::new(&source(
            r#"{ id = "leaf", label = "Leaf", action = { type = "exec", argv = { "true" } } }"#,
        ));
        assert!(matches!(
            check(&plain.0),
            Err(ScriptError::Invalid {
                reason: "schema_error" | "invalid_action"
            })
        ));
    }
}
