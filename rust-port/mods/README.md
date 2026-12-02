# Lua mod host

`wii-recomp-mods` is a standalone Rust crate for loading local Lua scripts and invoking callbacks. It currently has no game or launcher integration.

```powershell
# Windows with a GNU Rust toolchain and MSYS2 Clang installed
$env:Path = 'C:\msys64\clang64\bin;' + $env:Path
cargo test --locked --manifest-path rust-port/mods/Cargo.toml
```

A host can supply Lua source directly. Each script has a private VM and can define any of three optional global callbacks.

```rust
use wii_recomp_mods::{Event, ModHost};

let mut mods = ModHost::default();
mods.load("tick-counter", r#"
    local total = 0
    function on_start() total = 0 end
    function on_tick(tick)
        total = total + tick
        return total
    end
    function on_stop() return total end
"#)?;

mods.dispatch(Event::Start);
let reports = mods.dispatch(Event::Tick(42));
assert_eq!(reports[0].outcome, Ok(Some(42)));
mods.dispatch(Event::Stop);
# Ok::<(), wii_recomp_mods::ScriptError>(())
```

`load` runs a script's top-level code. The host controls lifecycle timing and the integer tick argument. Each dispatch calls available callbacks in lexicographic script-name order. The first return value can be an integer or `nil`. A callback failure is reported with its script name, removes only that script, and lets the other callbacks continue. `unload` removes a script without dispatching an event.

Scripts can use `assert`, `error`, `ipairs`, `next`, `pairs`, `pcall`, and `type`. The environment exposes no filesystem, package loading, network, or OS API. Lua table iteration follows the VM's rules.

Source is capped at 64 KiB. Initialization receives 100,000 units of VM fuel and each callback receives 10,000. The host checks tracked VM allocation against 4 MiB between execution slices. Fuel concerns VM work and is approximate. The allocation check permits transient overshoot during a slice. In unwind builds, a VM panic is reported and the affected state discarded. Use local scripts you trust. This prototype runs in-process and does not protect the application from VM defects that abort the process, transient large allocations, or malicious third-party code.

The crate pins a revision of the upstream Piccolo repository that includes a fix for panics during ordinary Lua table growth. The table regression test exercises both affected cases.
