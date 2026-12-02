use wii_recomp_mods::{CallbackReport, Event, ModHost, ScriptError};

fn success(script: &str, value: Option<i64>) -> CallbackReport {
    CallbackReport {
        script: script.into(),
        outcome: Ok(value),
    }
}

fn failure(script: &str, error: ScriptError) -> CallbackReport {
    CallbackReport {
        script: script.into(),
        outcome: Err(error),
    }
}

#[test]
fn callbacks_keep_private_state_and_run_in_name_order() {
    let mut host = ModHost::default();
    host.load(
        "zeta",
        r#"
        counter = 20
        function on_tick(tick)
            counter = counter + tick
            return counter
        end
    "#,
    )
    .unwrap();
    host.load(
        "alpha",
        r#"
        assert(counter == nil)
        local counter = 0
        function on_start() counter = counter + 1 end
        function on_tick(tick)
            counter = counter + tick
            return counter
        end
        function on_stop() return counter end
    "#,
    )
    .unwrap();

    assert_eq!(host.dispatch(Event::Start), [success("alpha", None)]);
    assert_eq!(
        host.dispatch(Event::Tick(3)),
        [success("alpha", Some(4)), success("zeta", Some(23))]
    );
    assert_eq!(
        host.dispatch(Event::Tick(5)),
        [success("alpha", Some(9)), success("zeta", Some(28))]
    );
    assert_eq!(host.dispatch(Event::Stop), [success("alpha", Some(9))]);
    assert!(host.unload("alpha"));
    assert!(!host.unload("alpha"));
    assert_eq!(host.dispatch(Event::Tick(1)), [success("zeta", Some(29))]);
}

#[test]
fn vm_does_not_expose_host_facilities() {
    let mut host = ModHost::default();
    host.load(
        "capabilities",
        r#"
        assert(io == nil and os == nil and package == nil and require == nil)
        assert(loadfile == nil and dofile == nil and load == nil and debug == nil)
        assert(print == nil and collectgarbage == nil and coroutine == nil)
        function on_tick(tick) return tick + 1 end
    "#,
    )
    .unwrap();
    assert_eq!(
        host.dispatch(Event::Tick(41)),
        [success("capabilities", Some(42))]
    );
}

#[test]
fn failed_loads_do_not_register_or_replace_scripts() {
    let mut host = ModHost::default();
    assert!(matches!(
        host.load("mod", "function"),
        Err(ScriptError::Compile(_))
    ));
    assert_eq!(
        host.load("mod", "error('setup failed')"),
        Err(ScriptError::Runtime("setup failed".into()))
    );
    assert_eq!(
        host.load("mod", "while true do end"),
        Err(ScriptError::FuelLimit)
    );
    assert_eq!(
        host.load("mod", &" ".repeat(65_537)),
        Err(ScriptError::SourceTooLarge)
    );
    assert!(host.dispatch(Event::Tick(1)).is_empty());

    host.load("mod", "function on_tick(tick) return tick end")
        .unwrap();
    assert_eq!(host.load("mod", ""), Err(ScriptError::DuplicateName));
    assert_eq!(host.dispatch(Event::Tick(7)), [success("mod", Some(7))]);
}

#[test]
fn callback_errors_disable_only_the_responsible_script() {
    let mut host = ModHost::default();
    host.load("a-loop", "function on_tick() while true do end end")
        .unwrap();
    host.load("b-runtime", "function on_tick() error({}) end")
        .unwrap();
    host.load("c-call", "on_tick = true").unwrap();
    host.load("d-return", "function on_tick() return false end")
        .unwrap();
    host.load("survivor", "function on_tick() return 42 end")
        .unwrap();
    assert_eq!(
        host.dispatch(Event::Tick(0)),
        [
            failure("a-loop", ScriptError::FuelLimit),
            failure(
                "b-runtime",
                ScriptError::Runtime("script raised a table value".into())
            ),
            failure(
                "c-call",
                ScriptError::InvalidCallback {
                    name: "on_tick",
                    found: "boolean"
                }
            ),
            failure("d-return", ScriptError::InvalidReturn { found: "boolean" }),
            success("survivor", Some(42)),
        ]
    );
    assert_eq!(
        host.dispatch(Event::Tick(1)),
        [success("survivor", Some(42))]
    );
}

#[test]
fn vm_allocation_is_checked_during_execution() {
    let mut host = ModHost::default();
    let source = format!(
        r#"
        local chunk = '{}'
        local data = {{}}
        function on_tick()
            for _ = 1, 256 do
                data[#data + 1] = chunk .. #data
            end
        end
    "#,
        "x".repeat(32 * 1024)
    );
    host.load("growing", &source).unwrap();
    assert_eq!(
        host.dispatch(Event::Tick(1)),
        [failure("growing", ScriptError::MemoryLimit)]
    );
    assert!(host.dispatch(Event::Tick(2)).is_empty());
}

#[test]
fn lua_table_growth_handles_deleted_keys_and_mixed_keys() {
    let mut host = ModHost::default();
    host.load(
        "tables",
        r#"
        function on_tick()
            local keys = { a = 1, b = 2, c = 3 }
            keys.a = nil
            keys.d = 4
            local mixed = { k0 = 1, k1 = 1, k2 = 1, 1, 2, 3, 4, 5, 6 }
            mixed.zz = 1
            return keys.d + mixed[6] + mixed.zz
        end
    "#,
    )
    .unwrap();
    assert_eq!(host.dispatch(Event::Tick(1)), [success("tables", Some(11))]);
}
