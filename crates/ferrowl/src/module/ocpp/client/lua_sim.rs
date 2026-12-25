//! Per-OCPP-module Lua simulation for the **client** (charging-station) views. The `C_OCPP` global
//! is the multi-connector [`OcppClient`] shape: bare `Get`/`Set`/`<Action>` address the CS level,
//! `Connector(id)` addresses one connector. Actions enqueue onto a [`ScopedActionQueue`] (carrying
//! the target scope) that the view drains and sends. Enabled scripts run once per second on a
//! dedicated thread (the `mlua` VM is `!Send`). The [`OcppFields`] trait + the server's bridge live
//! alongside in `server/lua.rs`.

use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use parking_lot::{Mutex, RwLock};

use ferrowl_lua::module::{
    ConnectionStatus, LogLevel, LogModule, LogSink, OcppActions, OcppClient, OcppClientHost, Read,
    StatusSource, TestModule, TimeModule, ValueType, Write,
};
use ferrowl_lua::{ContextBuilder, Error};
use ferrowl_ocpp::{V1_6, V2_0_1, Version};

use crate::app::Level;
use crate::config::MIN_SCRIPT_INTERVAL_SECS;
use crate::config::script::{OcppTrigger, ScriptDef};
use crate::module::ocpp::lock::{with_state, with_state_mut};
use crate::module::ocpp::scope::Scope;
use crate::module::view::SharedLog;
use crate::sim::events::SimWake;
use crate::sim::scheduler::{CyclePolicy, PlannedScript, ScriptSchedule, SimScheduler};
use crate::sim::script_id::{ScriptId, ScriptOwner};
use crate::view::status_bar::StatusCell;

/// A version's observed-state type, addressable by field name and exposing its action set. The
/// server states implement this (CS-level / connector) and the server Lua bridge in `server/lua.rs`
/// reads/writes through it.
pub trait OcppFields {
    /// The `C_OCPP:<Action>` method names exposed for this version.
    fn actions() -> Vec<&'static str>
    where
        Self: Sized;
    fn get_field(&self, name: &str) -> Option<ValueType>;
    fn set_field(&mut self, name: &str, value: ValueType) -> bool;
}

// --- Multi-connector client bridge (split CS / connector state) ------------

/// Actions enqueued by Lua, drained by the multi-connector client view: target `scope` + action
/// name + flat JSON override args.
pub type ScopedActionQueue = Arc<Mutex<VecDeque<(Scope, String, serde_json::Value)>>>;

/// Split-level state access for the multi-connector client `C_OCPP` bridge: bare `Get`/`Set`/
/// `<Action>` hit the CS level, `Connector(id)` hits one connector. Implemented by the client
/// `CsState`s.
pub trait ClientFields {
    /// CS-level action method names (bare `C_OCPP:<Action>`).
    fn cs_actions() -> Vec<&'static str>
    where
        Self: Sized;
    /// Connector-level action method names (`C_OCPP:Connector(id):<Action>`).
    fn conn_actions() -> Vec<&'static str>
    where
        Self: Sized;
    fn cs_get(&self, name: &str) -> Option<ValueType>;
    fn cs_set(&mut self, name: &str, value: ValueType) -> bool;

    fn conns(&self) -> Vec<i64>;
    fn conn_get(&self, id: i64, name: &str) -> Option<ValueType>;
    fn conn_set(&mut self, id: i64, name: &str, value: ValueType) -> bool;
    /// The dispatch scope for `Connector(id)` actions (version-specific: 1.6 connector / 2.0.1 evse).
    fn conn_scope(&self, id: i64) -> Scope;
}

/// Host handle for the CS level of one client module: shared state + the scoped queue. Bare
/// `Get`/`Set`/`<Action>` route here; `Connector(id)` produces a [`ClientConnHandle`].
pub(crate) struct ClientCsHandle<S: ClientFields> {
    state: Arc<RwLock<S>>,
    queue: ScopedActionQueue,
    status: StatusCell,
}

impl<S: ClientFields> ClientCsHandle<S> {
    /// Builds a CS-level handle over shared state and its action queue (used by both the running
    /// sim thread and the session-level [`crate::registry::OcppClientEntry`] `C_Module` bridge).
    pub(crate) fn new(state: Arc<RwLock<S>>, queue: ScopedActionQueue, status: StatusCell) -> Self {
        Self {
            state,
            queue,
            status,
        }
    }
}

impl<S: ClientFields + 'static> StatusSource for ClientCsHandle<S> {
    fn connection_status(&self) -> ferrowl_lua::Result<ConnectionStatus> {
        self.status.connection_status()
    }
}

impl<S: ClientFields + 'static> Read for ClientCsHandle<S> {
    fn read(&self, name: String) -> ferrowl_lua::Result<ValueType> {
        with_state(&self.state, |s| s.cs_get(&name))
            .ok_or_else(|| Error::RuntimeError(format!("unknown CS field '{name}'")))
    }
}
impl<S: ClientFields + 'static> Write for ClientCsHandle<S> {
    fn write(&self, name: String, value: ValueType) -> ferrowl_lua::Result<()> {
        let (done, known) = with_state_mut(&self.state, |s| {
            let done = s.cs_set(&name, value);
            (done, done || s.cs_get(&name).is_some())
        });
        if done {
            Ok(())
        } else if known {
            Err(Error::RuntimeError(format!("cannot set CS field '{name}'")))
        } else {
            Err(Error::RuntimeError(format!("unknown CS field '{name}'")))
        }
    }
}
impl<S: ClientFields + 'static> OcppActions for ClientCsHandle<S> {
    fn actions() -> Vec<&'static str> {
        S::cs_actions()
    }
    fn dispatch(&self, action: &str, args: Vec<(String, ValueType)>) -> bool {
        enqueue(&self.queue, Scope::CS, action, args);
        true
    }
}
impl<S: ClientFields + 'static> OcppClientHost for ClientCsHandle<S> {
    type Conn = ClientConnHandle<S>;
    fn connector(&self, id: i64) -> ClientConnHandle<S> {
        ClientConnHandle {
            state: self.state.clone(),
            queue: self.queue.clone(),
            id,
        }
    }
    fn connectors(&self) -> Vec<i64> {
        let mut ids: Vec<i64> = with_state(&self.state, ClientFields::conns);
        ids.sort();
        ids
    }
}

/// Host handle for one connector of a client module, addressing it by id.
pub(crate) struct ClientConnHandle<S: ClientFields> {
    state: Arc<RwLock<S>>,
    queue: ScopedActionQueue,
    id: i64,
}

impl<S: ClientFields + 'static> Read for ClientConnHandle<S> {
    fn read(&self, name: String) -> ferrowl_lua::Result<ValueType> {
        with_state(&self.state, |s| s.conn_get(self.id, &name))
            .ok_or_else(|| Error::RuntimeError(format!("unknown connector field '{name}'")))
    }
}
impl<S: ClientFields + 'static> Write for ClientConnHandle<S> {
    fn write(&self, name: String, value: ValueType) -> ferrowl_lua::Result<()> {
        let (done, known) = with_state_mut(&self.state, |s| {
            let done = s.conn_set(self.id, &name, value);
            (done, done || s.conn_get(self.id, &name).is_some())
        });
        if done {
            Ok(())
        } else if known {
            Err(Error::RuntimeError(format!(
                "cannot set connector field '{name}'"
            )))
        } else {
            Err(Error::RuntimeError(format!(
                "unknown connector field '{name}'"
            )))
        }
    }
}
impl<S: ClientFields + 'static> OcppActions for ClientConnHandle<S> {
    fn actions() -> Vec<&'static str> {
        S::conn_actions()
    }
    fn dispatch(&self, action: &str, args: Vec<(String, ValueType)>) -> bool {
        let scope = with_state(&self.state, |s| s.conn_scope(self.id));
        enqueue(&self.queue, scope, action, args);
        true
    }
}

/// Push a `(scope, action, overrides-json)` item onto a scoped queue.
fn enqueue(queue: &ScopedActionQueue, scope: Scope, action: &str, args: Vec<(String, ValueType)>) {
    let mut overrides = serde_json::Map::new();
    for (key, value) in args {
        overrides.insert(key, vt_to_json(value));
    }
    queue.lock().push_back((
        scope,
        action.to_string(),
        serde_json::Value::Object(overrides),
    ));
}

/// Connector-scoped action names for OCPP 1.6 (everything else is CS-level).
const CONNECTOR_ACTIONS_V16: &[&str] = &[
    "StatusNotification",
    "MeterValues",
    "StartTransaction",
    "StopTransaction",
];

impl ClientFields for crate::module::ocpp::client::v1_6::state::CsState {
    fn cs_actions() -> Vec<&'static str> {
        V1_6::cs_actions()
            .iter()
            .copied()
            .filter(|a| !CONNECTOR_ACTIONS_V16.contains(a))
            .collect()
    }
    fn conn_actions() -> Vec<&'static str> {
        V1_6::cs_actions()
            .iter()
            .copied()
            .filter(|a| CONNECTOR_ACTIONS_V16.contains(a))
            .collect()
    }
    fn cs_get(&self, name: &str) -> Option<ValueType> {
        self.cs_get_field(name)
    }
    fn cs_set(&mut self, name: &str, value: ValueType) -> bool {
        self.cs_set_field(name, value)
    }
    fn conns(&self) -> Vec<i64> {
        self.connectors.iter().map(|c| c.connector_id).collect()
    }
    fn conn_get(&self, id: i64, name: &str) -> Option<ValueType> {
        self.connector(id).and_then(|c| self.conn_field(c, name))
    }
    fn conn_set(&mut self, id: i64, name: &str, value: ValueType) -> bool {
        self.connector_mut(id)
            .is_some_and(|c| c.set_field(name, value))
    }
    fn conn_scope(&self, id: i64) -> Scope {
        Scope::connector(id)
    }
}

/// Spawn the simulation thread for one multi-connector client module. Like [`run_ocpp_sim`] but
/// over split CS/connector state via the [`OcppClient`] module (bare `Get/Set/<Action>` = CS,
/// `Connector(id)` = one connector).
/// Run one client script exactly once on a short-lived detached thread, outside the sim
/// (SC-R-035). Fresh context, same `C_*` modules as [`run_client_sim`], one script, no enabled
/// filter and no loop. Errors log under `[run]`, distinct from the sim's `[sim]` lines.
pub fn run_client_script_once<S>(
    state: Arc<RwLock<S>>,
    queue: ScopedActionQueue,
    name: String,
    code: String,
    log: SharedLog,
    status: StatusCell,
) where
    S: ClientFields + Send + Sync + 'static,
{
    std::thread::spawn(move || {
        let bridge = ClientCsHandle::new(state, queue, status);
        let context = ContextBuilder::<String>::default()
            .with_stdlib()
            .with_module(OcppClient::init(bridge))
            .with_module(TimeModule::default())
            .with_module(TestModule)
            .with_module(LogModule::init(LuaLogSink(log.clone())))
            .with_print_sink(LuaLogSink(log.clone()))
            .with_script(name.clone(), &code)
            .build();
        match context {
            Ok(mut context) => {
                if let Err(e) = context.call(&name) {
                    emit(&log, Level::Error, &format!("[run] {e}"));
                }
            }
            Err(e) => emit(
                &log,
                Level::Error,
                &format!("[run] failed to build context: {e}"),
            ),
        }
    });
}

pub fn run_client_sim<S>(
    state: Arc<RwLock<S>>,
    queue: ScopedActionQueue,
    scripts: Vec<ScriptDef<OcppTrigger>>,
    interval: Duration,
    log: SharedLog,
    status: StatusCell,
) -> Option<OcppSimHandle>
where
    S: ClientFields + Send + Sync + 'static,
{
    if scripts.is_empty() {
        return None;
    }
    let stop = Arc::new(AtomicBool::new(false));
    let thread_stop = stop.clone();
    let handle = std::thread::spawn(move || {
        let bridge = ClientCsHandle::new(state, queue, status);
        let mut builder = ContextBuilder::<String>::default()
            .with_stdlib()
            .with_module(OcppClient::init(bridge))
            .with_module(TimeModule::default())
            .with_module(TestModule)
            .with_module(LogModule::init(LuaLogSink(log.clone())))
            .with_print_sink(LuaLogSink(log.clone()))
            .with_stop_flag(thread_stop.clone());
        for script in &scripts {
            builder = builder.with_script(script.name.clone(), &script.code);
        }
        let mut context = match builder.build() {
            Ok(context) => context,
            Err(e) => {
                emit(
                    &log,
                    Level::Error,
                    &format!("[sim] failed to build context: {e}"),
                );
                return;
            }
        };
        let planned = scripts
            .iter()
            .map(|script| PlannedScript {
                id: ScriptId {
                    owner: ScriptOwner::Module,
                    name: Arc::from(script.name.as_str()),
                },
                schedule: match &script.trigger {
                    None => ScriptSchedule::EveryCycle,
                    Some(OcppTrigger::Interval { seconds }) => {
                        ScriptSchedule::interval(*seconds, MIN_SCRIPT_INTERVAL_SECS)
                    }
                },
            })
            .collect();
        SimScheduler::new(
            planned,
            interval,
            CyclePolicy::AtMostOncePerInterval,
            SimWake::default(),
            thread_stop.clone(),
            Box::new(move |level, line| emit(&log, level, line)),
        )
        .run(&mut context);
    });
    Some(OcppSimHandle {
        stop,
        handle: Some(handle),
    })
}

/// Connector-scoped action names for OCPP 2.0.1 (everything else is CS-level). The
/// `StartTransaction`/`StopTransaction` shortcuts (mapped to TransactionEvent by the view) are also
/// connector-scoped and are prepended by `conn_actions`.
const CONNECTOR_ACTIONS_V201: &[&str] = &["MeterValues", "StatusNotification", "TransactionEvent"];

impl ClientFields for crate::module::ocpp::client::v2_0_1::state::CsState {
    fn cs_actions() -> Vec<&'static str> {
        V2_0_1::cs_actions()
            .iter()
            .copied()
            .filter(|a| !CONNECTOR_ACTIONS_V201.contains(a))
            .collect()
    }
    fn conn_actions() -> Vec<&'static str> {
        let mut actions = vec!["StartTransaction", "StopTransaction"];
        actions.extend(
            V2_0_1::cs_actions()
                .iter()
                .copied()
                .filter(|a| CONNECTOR_ACTIONS_V201.contains(a)),
        );
        actions
    }
    fn cs_get(&self, name: &str) -> Option<ValueType> {
        self.cs_get_field(name)
    }
    fn cs_set(&mut self, name: &str, value: ValueType) -> bool {
        self.cs_set_field(name, value)
    }
    fn conns(&self) -> Vec<i64> {
        self.connectors.iter().map(|c| c.connector_id).collect()
    }
    fn conn_get(&self, id: i64, name: &str) -> Option<ValueType> {
        self.connector(id).and_then(|c| self.conn_field(c, name))
    }
    fn conn_set(&mut self, id: i64, name: &str, value: ValueType) -> bool {
        self.connector_mut(id)
            .is_some_and(|c| c.set_field(name, value))
    }
    fn conn_scope(&self, id: i64) -> Scope {
        match self.connector(id) {
            Some(c) => Scope::evse(c.evse_id, Some(c.connector_id)),
            None => Scope::evse(1, Some(id)),
        }
    }
}

/// Map a Lua `ValueType` to JSON for the override args (integers narrow to i64 — override values
/// are small scalars like ports and currents).
pub(crate) fn vt_to_json(value: ValueType) -> serde_json::Value {
    match value {
        ValueType::Int(v) => serde_json::Value::from(v as i64),
        ValueType::Float(v) => serde_json::json!(v),
        ValueType::String(v) => serde_json::Value::String(v),
        ValueType::Bool(v) => serde_json::Value::Bool(v),
        ValueType::Nil => serde_json::Value::Null,
    }
}

/// Shallow-merge a JSON object of override fields into a base payload object (overrides win).
/// No-op when either side is not an object.
pub fn merge_overrides(base: &mut serde_json::Value, overrides: serde_json::Value) {
    if let (Some(base), Some(overrides)) = (base.as_object_mut(), overrides.as_object()) {
        for (key, value) in overrides {
            base.insert(key.clone(), value.clone());
        }
    }
}

/// Controls a running OCPP simulation thread: setting the flag and joining stops it.
pub struct OcppSimHandle {
    stop: Arc<AtomicBool>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl OcppSimHandle {
    pub fn stop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }

    /// Construct a handle from its stop flag and join handle (for sibling sim runners, e.g. the
    /// server's single-sim runner in `server/lua.rs`).
    pub(crate) fn from_parts(stop: Arc<AtomicBool>, handle: std::thread::JoinHandle<()>) -> Self {
        Self {
            stop,
            handle: Some(handle),
        }
    }
}

impl Drop for OcppSimHandle {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Append a line to the module's ring log from the (non-runtime) sim thread.
pub(crate) fn emit(log: &SharedLog, level: Level, line: &str) {
    log.blocking_write().write(level, line);
}

/// Routes `C_Log:Info/Warn/Error(..)` lines from a Lua sim into the module's ring log. Used to
/// build the `C_Log` module for both the client and server sims (and `session_sim`).
pub(crate) struct LuaLogSink(pub SharedLog);

impl LogSink for LuaLogSink {
    fn log(&self, level: LogLevel, line: &str) {
        emit(&self.0, level.into(), line);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::module::ocpp::client::registration::{BootAnswer, RegistrationStatus};
    use crate::module::ocpp::client::v1_6::state::CsState as Cs16;
    use crate::module::ocpp::client::v2_0_1::state::CsState as Cs201;
    use crate::module::ocpp::client::view::ClientState;

    #[test]
    fn ut_v16_actions_partition_disjoint_and_covers() {
        let cs = <Cs16 as ClientFields>::cs_actions();
        let conn = <Cs16 as ClientFields>::conn_actions();
        // The two levels are disjoint and together cover every 1.6 CS action.
        for a in &conn {
            assert!(!cs.contains(a), "{a} in both levels");
        }
        assert_eq!(cs.len() + conn.len(), V1_6::cs_actions().len());
        assert!(conn.contains(&"StartTransaction"));
        assert!(cs.contains(&"BootNotification"));
    }

    #[test]
    fn ut_conn_scope_is_version_specific() {
        // 1.6: connector-only scope.
        let s16 = Cs16::default();
        assert_eq!(
            <Cs16 as ClientFields>::conn_scope(&s16, 1),
            Scope::connector(1)
        );
        // 2.0.1: scope carries the connector's EVSE.
        let mut s201 = Cs201::default();
        s201.add_connector(2, 5);
        assert_eq!(
            <Cs201 as ClientFields>::conn_scope(&s201, 5),
            Scope::evse(2, Some(5))
        );
    }

    #[test]
    fn ut_v201_conn_actions_include_shortcuts() {
        let conn = <Cs201 as ClientFields>::conn_actions();
        assert!(conn.contains(&"StartTransaction"));
        assert!(conn.contains(&"StopTransaction"));
        // CS-level excludes connector-scoped reals like MeterValues.
        let cs = <Cs201 as ClientFields>::cs_actions();
        assert!(!cs.contains(&"MeterValues"));
        assert!(cs.contains(&"BootNotification"));
    }

    #[test]
    /// OC-R-238, OC-R-242, OC-E-122 — a script reads the limit fields and cannot set them.
    fn ut_limit_fields_are_not_settable() {
        use crate::module::ocpp::client::charging::{Assignment, ChargingProfile, Limit};
        use ferrowl_ocpp::v2_1::enumerations::charging_profile_purpose::ChargingProfilePurposeEnumType as Purpose;

        let mut s = Cs16::default();
        let purposes = [
            Purpose::TxProfile,
            Purpose::TxDefaultProfile,
            Purpose::ChargingStationMaxProfile,
        ];
        for (i, purpose) in purposes.into_iter().enumerate() {
            let id = i as i64 + 1;
            let assignment = if purpose == Purpose::TxProfile {
                Assignment::Tx {
                    id: 1,
                    transaction: "1".into(),
                }
            } else {
                Assignment::General { purpose, id: 1 }
            };
            s.profiles.install(ChargingProfile {
                id,
                assignment,
                stack_level: 0,
                start_ms: 0,
                duration_s: None,
                valid_from_ms: None,
                valid_to_ms: None,
                limit: Limit {
                    value: 16.0,
                    unit: Default::default(),
                },
            });
        }
        let handle = ClientCsHandle::new(Arc::new(RwLock::new(s)), queue(), StatusCell::default());
        let conn = handle.connector(1);
        for field in [
            "Charge Limit",
            "Default Charge Limit",
            "Max Charge Limit",
            "Effective Charge Limit",
        ] {
            let error = conn
                .write(field.into(), ValueType::Float(1.0))
                .expect_err(field);
            assert!(
                error
                    .to_string()
                    .contains(&format!("cannot set connector field '{field}'")),
                "{error}"
            );
            assert!(
                matches!(conn.read(field.into()), Ok(ValueType::Float(v)) if v == 16.0),
                "{field}"
            );
        }
    }

    #[test]
    /// OC-R-242, OC-E-122 — a 2.x script reads `External Charge Limit` and cannot set it.
    fn ut_v2_external_limit_field_is_not_settable() {
        use crate::module::ocpp::client::charging::{Assignment, ChargingProfile, Limit};
        use ferrowl_ocpp::v2_1::enumerations::charging_profile_purpose::ChargingProfilePurposeEnumType as Purpose;

        let mut s = Cs201::default();
        s.profiles.install(ChargingProfile {
            id: 1,
            assignment: Assignment::General {
                purpose: Purpose::ChargingStationExternalConstraints,
                id: 1,
            },
            stack_level: 0,
            start_ms: 0,
            duration_s: None,
            valid_from_ms: None,
            valid_to_ms: None,
            limit: Limit {
                value: 16.0,
                unit: Default::default(),
            },
        });
        let handle = ClientCsHandle::new(Arc::new(RwLock::new(s)), queue(), StatusCell::default());
        let conn = handle.connector(1);
        let field = "External Charge Limit";
        let error = conn
            .write(field.into(), ValueType::Float(1.0))
            .expect_err(field);
        assert!(
            error
                .to_string()
                .contains(&format!("cannot set connector field '{field}'")),
            "{error}"
        );
        assert!(matches!(conn.read(field.into()), Ok(ValueType::Float(v)) if v == 16.0));
    }

    #[test]
    fn ut_vt_to_json_maps_all_variants() {
        assert_eq!(vt_to_json(ValueType::Int(5)), serde_json::json!(5));
        assert_eq!(vt_to_json(ValueType::Float(1.5)), serde_json::json!(1.5));
        assert_eq!(
            vt_to_json(ValueType::String("x".into())),
            serde_json::json!("x")
        );
        assert_eq!(vt_to_json(ValueType::Bool(true)), serde_json::json!(true));
        assert_eq!(vt_to_json(ValueType::Nil), serde_json::Value::Null);
    }

    #[test]
    fn ut_merge_overrides_object_and_noop() {
        let mut base = serde_json::json!({ "a": 1, "b": 2 });
        merge_overrides(&mut base, serde_json::json!({ "b": 9, "c": 3 }));
        assert_eq!(base, serde_json::json!({ "a": 1, "b": 9, "c": 3 }));
        // A non-object override (or base) is a no-op.
        let mut scalar = serde_json::json!(1);
        merge_overrides(&mut scalar, serde_json::json!({ "a": 1 }));
        assert_eq!(scalar, serde_json::json!(1));
    }

    fn queue() -> ScopedActionQueue {
        Arc::new(Mutex::new(VecDeque::new()))
    }

    fn log() -> SharedLog {
        Arc::new(tokio::sync::RwLock::new(crate::app::LogRing::init()))
    }

    fn script(name: &str, code: &str) -> ScriptDef<OcppTrigger> {
        ScriptDef {
            name: name.to_string(),
            code: code.to_string(),
            enabled: true,
            trigger: None,
        }
    }

    #[test]
    /// SC-R-032 — a client sim script error is logged at Error level with the `[sim]` prefix.
    fn ut_client_sim_error_logged_with_sim_prefix() {
        let state = Arc::new(RwLock::new(Cs201::default()));
        let sim_log = log();
        let mut handle = run_client_sim(
            state,
            queue(),
            vec![script("bad", r#"error("boom")"#)],
            Duration::from_millis(50),
            sim_log.clone(),
            StatusCell::default(),
        )
        .expect("a non-empty script set spawns a sim thread");
        ferrowl_test_support::wait_until_blocking(
            "the script error is logged",
            Duration::from_millis(5),
            Duration::from_secs(5),
            || {
                sim_log
                    .blocking_read()
                    .peek_n(crate::app::LOG_SIZE)
                    .into_iter()
                    .any(|(_, level, line)| level == Level::Error && line.starts_with("[sim] "))
                    .then_some(())
            },
        );
        handle.stop();
    }

    #[test]
    /// SC-R-012 — stopping a runaway OCPP client sim completes promptly via the execution hook
    /// (SC-R-034) instead of blocking the join on a between-cycles-only stop check.
    fn ut_stop_interrupts_runaway_client_script_promptly() {
        let state = Arc::new(RwLock::new(Cs201::default()));
        let q = queue();
        let mut handle = run_client_sim(
            state,
            q,
            vec![script("runaway", "while true do end")],
            Duration::from_millis(50),
            log(),
            StatusCell::default(),
        )
        .expect("a non-empty script set spawns a sim thread");

        // Let the sim thread actually enter the runaway script's busy loop before requesting a
        // stop, so the assertion below exercises "interrupted mid-execution", not "never started".
        std::thread::sleep(Duration::from_millis(100));

        let start = std::time::Instant::now();
        handle.stop();
        assert!(
            start.elapsed() < Duration::from_millis(500),
            "stop() blocked instead of the hook interrupting the runaway script"
        );
    }

    #[test]
    fn ut_enqueue_pushes_scope_action_and_json_overrides() {
        let q = queue();
        enqueue(
            &q,
            Scope::connector(2),
            "MeterValues",
            vec![("power".into(), ValueType::Float(11.0))],
        );
        let item = q.lock().pop_front().unwrap();
        assert_eq!(item.0, Scope::connector(2));
        assert_eq!(item.1, "MeterValues");
        assert_eq!(item.2, serde_json::json!({ "power": 11.0 }));
    }

    fn accept<S: ClientState>(s: &mut S) {
        s.registration_mut().connected(std::time::Instant::now());
        let connection = s.registration().connection();
        s.registration_mut().answered(
            connection,
            BootAnswer {
                status: RegistrationStatus::Accepted,
                interval_secs: None,
            },
            std::time::Instant::now(),
        );
    }

    fn text<S: ClientFields + 'static>(handle: &ClientCsHandle<S>) -> Option<String> {
        match handle.read("Registration Status".into()) {
            Ok(ValueType::String(s)) => Some(s),
            _ => None,
        }
    }

    #[test]
    /// OC-R-226, SC-R-085 — a script reads the registration status under the view's label.
    fn ut_registration_status_is_readable_by_label() {
        fn check<S: ClientState>() {
            let state = Arc::new(RwLock::new(S::default()));
            let handle = ClientCsHandle::new(state.clone(), queue(), StatusCell::default());
            assert_eq!(text(&handle).as_deref(), Some("None"));
            accept(&mut *state.write());
            assert_eq!(text(&handle).as_deref(), Some("Accepted"));
            let rows = state.read().cs_state_rows();
            let row = rows.iter().find(|r| r.name == "Registration Status");
            assert_eq!(row.map(|r| r.value.as_str()), Some("Accepted"));
        }
        check::<Cs201>();
        check::<Cs16>();
    }

    #[test]
    /// OC-E-111 — a script cannot set the registration status.
    fn ut_registration_status_is_not_settable() {
        fn check<S: ClientState>() {
            let state = Arc::new(RwLock::new(S::default()));
            let handle = ClientCsHandle::new(state, queue(), StatusCell::default());
            let err = handle
                .write(
                    "Registration Status".into(),
                    ValueType::String("Accepted".into()),
                )
                .unwrap_err();
            assert!(
                err.to_string()
                    .contains("cannot set CS field 'Registration Status'"),
                "got: {err}"
            );
            assert_eq!(text(&handle).as_deref(), Some("None"));
        }
        check::<Cs201>();
        check::<Cs16>();
    }

    #[test]
    /// SC-R-028 — a Lua CS-level write applies to observed state; an action dispatch enqueues it.
    fn ut_cs_handle_read_write_dispatch() {
        let state = Arc::new(RwLock::new(Cs201::default()));
        let q = queue();
        let handle = ClientCsHandle::new(state.clone(), q.clone(), StatusCell::default());
        // read/write route through cs_get/cs_set.
        assert!(matches!(
            handle.read("Model".into()),
            Ok(ValueType::String(_))
        ));
        assert!(handle.read("Nope".into()).is_err());
        handle
            .write("Model".into(), ValueType::String("Custom".into()))
            .unwrap();
        assert_eq!(state.read().model, "Custom");
        assert!(handle.write("Nope".into(), ValueType::Int(1)).is_err());
        // dispatch enqueues at CS scope.
        assert!(handle.dispatch("BootNotification", vec![]));
        assert_eq!(q.lock().front().unwrap().0, Scope::CS);
        // connectors() returns the sorted connector ids.
        assert_eq!(handle.connectors(), vec![1]);
    }

    #[test]
    /// SC-R-028 — a Lua connector-level write applies to that connector; dispatch uses its scope.
    fn ut_conn_handle_read_write_dispatch() {
        let state = Arc::new(RwLock::new(Cs201::default()));
        let q = queue();
        let cs = ClientCsHandle::new(state.clone(), q.clone(), StatusCell::default());
        let conn = cs.connector(1);
        assert!(matches!(
            conn.read("Voltage".into()),
            Ok(ValueType::Float(_))
        ));
        assert!(conn.read("Nope".into()).is_err());
        conn.write("Voltage".into(), ValueType::Float(240.0))
            .unwrap();
        assert_eq!(state.read().connector(1).unwrap().voltage, 240.0);
        assert!(conn.write("Nope".into(), ValueType::Int(1)).is_err());
        assert!(conn.dispatch("MeterValues", vec![]));
        // 2.0.1 connector scope carries the EVSE.
        assert_eq!(q.lock().front().unwrap().0, Scope::evse(1, Some(1)));
    }

    #[test]
    /// OC-R-198, OC-R-201 — a script sets and reads a connector's charging state and nothing is queued.
    fn ut_script_sets_charging_state_without_sending() {
        let state = Arc::new(RwLock::new(Cs201::default()));
        let q = queue();
        let cs = ClientCsHandle::new(state, q.clone(), StatusCell::default());
        let conn = cs.connector(1);
        conn.write(
            "Charging State".into(),
            ValueType::String("Charging".into()),
        )
        .unwrap();
        assert!(matches!(
            conn.read("Charging State".into()),
            Ok(ValueType::String(s)) if s == "Charging"
        ));
        assert!(q.lock().is_empty());
    }

    #[test]
    /// OC-E-099 — a script setting an unknown charging state name gets the connector field error and the value stays.
    fn ut_script_set_unknown_charging_state_raises() {
        let state = Arc::new(RwLock::new(Cs201::default()));
        let cs = ClientCsHandle::new(state, queue(), StatusCell::default());
        let conn = cs.connector(1);
        let msg =
            err_text(conn.write("Charging State".into(), ValueType::String("Plugged".into())));
        assert!(
            msg.contains("cannot set connector field 'Charging State'"),
            "{msg}"
        );
        assert!(matches!(
            conn.read("Charging State".into()),
            Ok(ValueType::String(s)) if s == "Idle"
        ));
    }

    fn client_handle() -> ClientCsHandle<Cs16> {
        let state = Arc::new(RwLock::new(Cs16::default()));
        let queue: ScopedActionQueue = Arc::new(Mutex::new(VecDeque::new()));
        ClientCsHandle::new(state, queue, StatusCell::default())
    }

    fn err_text<T: std::fmt::Debug>(r: ferrowl_lua::Result<T>) -> String {
        r.expect_err("expected an error").to_string()
    }

    #[test]
    /// SC-R-085 — a connector field is read by the label its state table shows.
    fn ut_connector_get_by_view_label() {
        let cs = client_handle();
        with_state_mut(&cs.state, |s| {
            s.connector_mut(1).unwrap().session_energy = 4.5;
        });
        let conn = cs.connector(1);
        assert!(matches!(
            conn.read("Session Energy".to_string()),
            Ok(ValueType::Float(v)) if v == 4.5
        ));
        conn.write("Current L2".to_string(), ValueType::Float(7.0))
            .unwrap();
        assert!(matches!(
            conn.read("Current L2".to_string()),
            Ok(ValueType::Float(v)) if v == 7.0
        ));
    }

    #[test]
    /// SC-E-046, SC-E-047 — a name that is not a label raises the unknown-field error on get and set.
    fn ut_get_with_non_label_raises_unknown_field() {
        let cs = client_handle();
        let conn = cs.connector(1);
        for name in ["SessionEnergy", "session energy"] {
            assert!(err_text(conn.read(name.to_string())).contains("unknown connector field"));
        }
        assert!(
            err_text(conn.write("SessionEnergy".to_string(), ValueType::Int(1)))
                .contains("unknown connector field")
        );
        assert!(err_text(cs.read("FirmwareVersion".to_string())).contains("unknown CS field"));
        assert!(
            err_text(cs.write("FirmwareVersion".to_string(), ValueType::String("x".into())))
                .contains("unknown CS field")
        );
        // A label that resolves but is not settable keeps the cannot-set error.
        assert!(
            err_text(conn.write("Reserved RFID".to_string(), ValueType::String("x".into())))
                .contains("cannot set connector field")
        );
    }
}
