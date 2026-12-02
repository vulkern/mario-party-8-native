#![doc = include_str!("../README.md")]

use std::{
    collections::BTreeMap,
    fmt,
    panic::{AssertUnwindSafe, catch_unwind},
};

use piccolo::{
    Closure, Executor, ExecutorMode, Fuel, Lua, StashedExecutor, StashedTable, Table, Value, stdlib,
};

const MAX_SOURCE_BYTES: usize = 64 * 1024;
const MAX_VM_BYTES: usize = 4 * 1024 * 1024;
const LOAD_FUEL: i32 = 100_000;
const CALLBACK_FUEL: i32 = 10_000;
const FUEL_SLICE: i32 = 256;
const MAX_ERROR_BYTES: usize = 512;
const BASE_GLOBALS: &[&str] = &[
    "assert", "error", "ipairs", "next", "pairs", "pcall", "type",
];

/// A host event and the argument passed to its optional Lua callback.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Event {
    Start,
    Tick(i64),
    Stop,
}

impl Event {
    fn callback_name(self) -> &'static str {
        match self {
            Self::Start => "on_start",
            Self::Tick(_) => "on_tick",
            Self::Stop => "on_stop",
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum ScriptError {
    DuplicateName,
    SourceTooLarge,
    Compile(String),
    Runtime(String),
    FuelLimit,
    MemoryLimit,
    VmPanic,
    InvalidCallback {
        name: &'static str,
        found: &'static str,
    },
    InvalidReturn {
        found: &'static str,
    },
}

impl fmt::Display for ScriptError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::DuplicateName => f.write_str("a script with this name is already loaded"),
            Self::SourceTooLarge => write!(f, "Lua source exceeds {MAX_SOURCE_BYTES} bytes"),
            Self::Compile(message) => write!(f, "Lua compilation failed: {message}"),
            Self::Runtime(message) => write!(f, "Lua execution failed: {message}"),
            Self::FuelLimit => f.write_str("Lua execution budget exhausted"),
            Self::MemoryLimit => write!(f, "Lua VM allocation exceeds {MAX_VM_BYTES} bytes"),
            Self::VmPanic => f.write_str("Lua VM panicked"),
            Self::InvalidCallback { name, found } => {
                write!(f, "{name} is a {found}, expected a function")
            }
            Self::InvalidReturn { found } => {
                write!(f, "callback returned a {found}, expected an integer or nil")
            }
        }
    }
}

impl std::error::Error for ScriptError {}

/// Report for a callback that ran or failed.
#[derive(Debug, PartialEq, Eq)]
pub struct CallbackReport {
    pub script: String,
    pub outcome: Result<Option<i64>, ScriptError>,
}

/// Owns Lua VMs with isolated globals and a bounded execution budget per invocation.
///
/// The host decides when to dispatch lifecycle events and supplies source in memory.
#[derive(Default)]
pub struct ModHost {
    scripts: BTreeMap<String, Script>,
}

struct Script {
    lua: Lua,
    environment: StashedTable,
}

impl ModHost {
    /// Compile and initialize a script. A failed load leaves the existing scripts intact.
    pub fn load(&mut self, name: &str, source: &str) -> Result<(), ScriptError> {
        if self.scripts.contains_key(name) {
            return Err(ScriptError::DuplicateName);
        }
        if source.len() > MAX_SOURCE_BYTES {
            return Err(ScriptError::SourceTooLarge);
        }

        let script = handle_vm_panic(|| {
            let mut lua = Lua::empty();
            let (environment, executor) = lua.enter(|ctx| {
                stdlib::load_base(ctx);
                let environment = Table::new(&ctx);
                for &key in BASE_GLOBALS {
                    environment.set_field(ctx, key, ctx.globals().get_value(ctx, key));
                }
                let chunk = Closure::load_with_env(ctx, Some(name), source.as_bytes(), environment)
                    .map_err(|error| ScriptError::Compile(error.to_string()))?;
                Ok((
                    ctx.stash(environment),
                    ctx.stash(Executor::start(ctx, chunk.into(), ())),
                ))
            })?;
            run(&mut lua, &executor, LOAD_FUEL, false)?;
            Ok(Script { lua, environment })
        })?;
        self.scripts.insert(name.to_owned(), script);
        Ok(())
    }

    /// Remove a script and its state. This operation does not invoke a callback.
    pub fn unload(&mut self, name: &str) -> bool {
        self.scripts.remove(name).is_some()
    }

    /// Invoke the event callback on each script in lexicographic name order.
    ///
    /// Missing callbacks are skipped. An error removes the failing script and the
    /// remaining scripts still run.
    pub fn dispatch(&mut self, event: Event) -> Vec<CallbackReport> {
        let mut reports = Vec::new();
        self.scripts.retain(|name, script| {
            let outcome = match handle_vm_panic(|| script.invoke(event)) {
                Ok(Some(value)) => Ok(value),
                Ok(None) => return true,
                Err(error) => Err(error),
            };
            let keep = outcome.is_ok();
            reports.push(CallbackReport {
                script: name.clone(),
                outcome,
            });
            keep
        });
        reports
    }
}

impl Script {
    fn invoke(&mut self, event: Event) -> Result<Option<Option<i64>>, ScriptError> {
        let executor = self.lua.enter(|ctx| {
            let name = event.callback_name();
            let function = match ctx.fetch(&self.environment).get_value(ctx, name) {
                Value::Nil => return Ok(None),
                Value::Function(function) => function,
                value => {
                    return Err(ScriptError::InvalidCallback {
                        name,
                        found: value.type_name(),
                    });
                }
            };
            let executor = match event {
                Event::Tick(tick) => Executor::start(ctx, function, tick),
                Event::Start | Event::Stop => Executor::start(ctx, function, ()),
            };
            Ok(Some(ctx.stash(executor)))
        })?;
        executor
            .map(|executor| run(&mut self.lua, &executor, CALLBACK_FUEL, true))
            .transpose()
    }
}

fn handle_vm_panic<T>(
    operation: impl FnOnce() -> Result<T, ScriptError>,
) -> Result<T, ScriptError> {
    catch_unwind(AssertUnwindSafe(operation)).map_err(|_| ScriptError::VmPanic)?
}

fn run(
    lua: &mut Lua,
    executor: &StashedExecutor,
    mut remaining: i32,
    read_return: bool,
) -> Result<Option<i64>, ScriptError> {
    loop {
        if lua.total_memory() > MAX_VM_BYTES {
            return Err(ScriptError::MemoryLimit);
        }
        let allowance = remaining.min(FUEL_SLICE);
        let mut fuel = Fuel::with(allowance);
        let (halted, mode) = lua.enter(|ctx| {
            let executor = ctx.fetch(executor);
            (executor.step(ctx, &mut fuel), executor.mode())
        });
        let halted = halted.map_err(|error| ScriptError::Runtime(error.to_string()))?;
        remaining -= allowance - fuel.remaining();

        if lua.total_memory() > MAX_VM_BYTES {
            return Err(ScriptError::MemoryLimit);
        }
        if remaining < 0 || (mode != ExecutorMode::Result && remaining == 0) {
            return Err(ScriptError::FuelLimit);
        }
        if mode == ExecutorMode::Result {
            return lua.enter(|ctx| {
                let value = ctx
                    .fetch(executor)
                    .take_result::<Value>(ctx)
                    .expect("the executor was in Result mode")
                    .map_err(runtime_error)?;
                match (read_return, value) {
                    (false, _) | (_, Value::Nil) => Ok(None),
                    (_, Value::Integer(value)) => Ok(Some(value)),
                    (_, value) => Err(ScriptError::InvalidReturn {
                        found: value.type_name(),
                    }),
                }
            });
        }
        if halted {
            return Err(ScriptError::Runtime(
                "script stopped without returning".into(),
            ));
        }
    }
}

fn runtime_error(error: piccolo::Error<'_>) -> ScriptError {
    let message = match error {
        piccolo::Error::Lua(error) => match error.0 {
            Value::String(value) => {
                let bytes = value.as_bytes();
                let mut message =
                    String::from_utf8_lossy(&bytes[..bytes.len().min(MAX_ERROR_BYTES)])
                        .into_owned();
                if bytes.len() > MAX_ERROR_BYTES {
                    message.push_str("...");
                }
                message
            }
            value => format!("script raised a {} value", value.type_name()),
        },
        piccolo::Error::Runtime(error) => error.to_string(),
    };
    ScriptError::Runtime(message)
}
