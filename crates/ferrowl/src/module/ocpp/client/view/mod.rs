//! OCPP charging-station (client) view, generic over the OCPP version via [`ClientVersion`]. Left
//! column: a connector table (CS row + one row per connector) over an add-connector input, then the
//! selected entry's state table, the scripts button, the action list and (CS-level only) the
//! config/variable block. Right column: the message log (filtered to the selected entry) over a JSON
//! payload viewer; a connection-status line.
//!
//! Selecting the CS row shows CS-level state (identity), the config table, and non-connector
//! actions. Selecting a connector shows that connector's metering/status, hides config, and shows
//! connector-scoped actions. The message log is partitioned by the same scope.
//!
//! Per-version behaviour (scope ctor, the `EditField` row map + labels, the connector-status choice
//! list, the state-driven action set, the config-vs-variable labels, the exact request JSON, and the
//! 2.0.1 `StartTransaction`/`StopTransaction` transaction-shortcut buttons) lives behind the
//! [`ClientVersion`] trait; the two concrete views are `ClientView<V1_6>` / `ClientView<V2_0_1>`.
//!
//! Split by concern: rows/types/the `ClientView` struct live here; [`mod@render`] holds frame
//! rendering + widget builders, [`mod@input`] key handling, [`mod@backend`] the sim/queue/refresh
//! glue.

mod backend;
mod input;
mod render;

use std::marker::PhantomData;
use std::sync::Arc;

use parking_lot::RwLock;

use crossterm::event::{KeyCode, KeyModifiers};
use ferrowl_ui::{
    EventResult,
    state::{ButtonState, CodeInputFieldState, InputFieldState, SelectionState, TableState},
    widgets::{Button, CodeInputField, InputField, Selection, Table, Widget},
};
use ferrowl_ui_derive::{Focus, Overlay, TableEntry, focusable};
use tokio::sync::RwLock as AsyncRwLock;

use ferrowl_ocpp::Version;
use ferrowl_ocpp::cs::CsActionHandler;

use crate::app::LogRing;
use crate::config::script::{OcppTrigger, ScriptDef, ScriptList};
use crate::dialog::scripts::ScriptDialog;
use crate::module::ocpp::action_dialog::ActionDialog;
use crate::module::ocpp::client::backend::{
    Messages, MsgHeader, MsgRow, OcppClient, OcppMessage, OcppSender, msg_row,
};
use crate::module::ocpp::client::config::{ConfigEditDialog, ConfigKey};
use crate::module::ocpp::client::lua_sim::{ClientFields, OcppSimHandle, ScopedActionQueue};
use crate::module::ocpp::client::registration::Registration;
use crate::module::ocpp::config::device::{ConnectorRef, OcppDeviceConfig};
use crate::module::ocpp::config::session::{OcppRole, OcppSpec};
use crate::module::ocpp::lock::{HasState, with_state, with_state_mut};
use crate::module::ocpp::replace::MergedCommand;
use crate::module::ocpp::scope::Scope;
use crate::module::ocpp::setup::OcppSetupView;
use crate::module::ocpp::setup_dialog::OcppSetupDialog;
use crate::module::type_descriptor::SetupView;
use crate::module::view::{CommandDescriptor, CommandSpec, ModuleView, SetScriptsError, SharedLog};
use crate::view::status_bar::StatusCell;

pub use render::{choice, number, text_input};

// --- Version trait ---------------------------------------------------------

/// The shared charging-station state surface the generic client view needs: a list of connectors,
/// the CS-level identity/config store, and the registration. Each version's `CsState`
/// implements this; the version-specific operations stay on [`ClientVersion`].
pub trait ClientState: ClientFields + Default + Send + Sync + 'static {
    /// Number of connectors (always ≥ 1).
    fn connector_count(&self) -> usize;
    /// Remove all connectors (re-seeded from device config).
    fn clear_connectors(&mut self);
    /// Clears the store with default criteria (module stopped or restarted).
    fn discard_charging_profiles(&mut self);
    /// Remove the connector at list index `idx`.
    fn remove_connector_at(&mut self, idx: usize);
    /// The list index of the connector with `connector_id`.
    fn connector_position(&self, connector_id: i64) -> Option<usize>;
    /// Read a connector field (by list index) for the action-dialog field lookup.
    fn conn_get_field(&self, idx: usize, name: &str) -> Option<ferrowl_lua::module::ValueType>;
    /// Read a CS-level field for the action-dialog field lookup.
    fn cs_get_field_named(&self, name: &str) -> Option<ferrowl_lua::module::ValueType>;
    /// The CS-level state table rows.
    fn cs_state_rows(&self) -> Vec<NvRowData>;
    /// The connector state table rows for the connector at list index `idx`.
    fn conn_state_rows(&self, idx: usize) -> Vec<NvRowData>;
    /// The config/variable store.
    fn config(&self) -> &[ConfigKey];
    /// The config/variable store (mutable).
    fn config_mut(&mut self) -> &mut Vec<ConfigKey>;
    /// The registration with the CSMS.
    fn registration(&self) -> &Registration;
    /// The registration with the CSMS (mutable).
    fn registration_mut(&mut self) -> &mut Registration;
}

/// One row of a state table (decoupled from the per-version `NvRow` so the generic view owns its
/// own table-row type).
pub struct NvRowData {
    pub name: String,
    pub unit: String,
    pub value: String,
}

/// Everything version-specific the generic charging-station (client) view needs. Parallels the
/// server's `ServerVersion`. Each version supplies its split [`ClientState`], its inbound handler,
/// and the per-version seams: scope construction, the connector lookup/add, the `EditField` row
/// map + the connector-status choices, the state-driven action set, the exact request payloads, and
/// (2.0.1) the `StartTransaction`/`StopTransaction` transaction shortcuts.
pub trait ClientVersion: Version + Sized + 'static {
    /// The charging-station state (CS-level identity, the config/variable store, the connectors),
    /// shared behind a `parking_lot::RwLock`.
    type Cs: ClientState;
    /// The inbound (CSMS→CS) handler answering Calls from observed state.
    type Handler: CsActionHandler<Self>;

    /// Build the inbound handler, wiring it to the backend's online flag + message log and the
    /// shared state.
    fn handler(
        online: Arc<std::sync::atomic::AtomicBool>,
        messages: Messages,
        state: Arc<RwLock<Self::Cs>>,
        sender: OcppSender<Self>,
    ) -> Self::Handler;

    /// State-driven actions (their request is fully built from state, no dialog).
    fn state_driven() -> &'static [&'static str];

    /// The title of the config/variable table ("Config" for 1.6, "Variables" for 2.0.1).
    fn config_title() -> &'static str;

    /// The placeholder of the add-connector input ("Add connector id" / "Add evse/connector").
    fn add_connector_placeholder() -> &'static str;

    /// Whether this version exposes the `StartTransaction`/`StopTransaction` transaction-shortcut
    /// buttons (which emit a `TransactionEvent`). 1.6 builds those as ordinary state-driven actions.
    fn has_tx_shortcuts() -> bool {
        false
    }

    /// The per-action send-dialog spec for `name`, or `None` (raw JSON editor).
    fn action_spec(name: &str) -> Option<crate::module::ocpp::action_dialog::ActionSpec>;

    /// Dialog-reachable actions that intentionally use the raw JSON editor (no typed form yet).
    fn json_actions() -> &'static [&'static str];

    /// A handcrafted example payload prefilling the raw JSON editor for a [`Self::json_actions`]
    /// entry (falls back to the serde-`Default` skeleton when `None`).
    fn json_template(name: &str) -> Option<serde_json::Value>;

    /// Fills `payload` of the raw-JSON action `name` with values read from the connector `scope`
    /// resolves to. The default leaves the payload unchanged.
    fn prefill_from_state(
        _s: &Self::Cs,
        _name: &str,
        _scope: Scope,
        payload: serde_json::Value,
    ) -> serde_json::Value {
        payload
    }

    /// The scope of the connector at list index `idx` (1.6 `Scope::connector`, 2.0.1 `Scope::evse`).
    fn scope_of(s: &Self::Cs, idx: usize) -> Scope;

    /// The connectors targeted by `scope` resolved to a list index (the connector on its EVSE /
    /// connector id, falling back to the first connector). Used for the action-dialog field lookup.
    fn connector_index(s: &Self::Cs, scope: Scope) -> Option<usize>;

    /// The connector index `scope` *explicitly* targets (no fall-back to the first connector): the
    /// state table shows the CS-level rows for the CS scope or an unresolved connector. `None` =
    /// show `cs_rows`.
    fn connector_index_for_state(s: &Self::Cs, scope: Scope) -> Option<usize>;

    /// Parse `raw` and add a connector, returning the new connector's id (for selection) or `None`.
    fn add_connector(s: &mut Self::Cs, raw: &str) -> Option<i64>;

    /// Seed a connector from a device-config [`ConnectorRef`] (1.6 keys on `connector`, ignoring
    /// `evse`; 2.0.1 uses `evse` defaulting to 1).
    fn seed_connector(s: &mut Self::Cs, c: &ConnectorRef);

    /// Save-time `ConnectorRef` for the connector at `idx` (1.6 `evse: None`, 2.0.1 `evse: Some`).
    fn connector_ref(s: &Self::Cs, idx: usize) -> ConnectorRef;

    /// Map a connector state-table row to its [`EditField`] (`None` = read-only / no field).
    fn conn_edit_field(row: usize) -> Option<EditField>;

    /// Build the [`EditKind`] (overlay widget) for `field`, seeded from the connector resolved by
    /// `scope` (or the CS-level identity), or `None` to suppress the overlay.
    fn edit_kind(s: &Self::Cs, scope: Scope, cs: bool, field: EditField) -> Option<EditKind>;

    /// Apply a resolved edit value back into state.
    fn apply_edit(s: &mut Self::Cs, edit: &EditOverlay, value: ResolvedEdit);

    /// Build the request payload for a state-driven action from state and `scope`.
    fn state_payload(s: &Self::Cs, name: &str, scope: Scope) -> serde_json::Value;

    /// The `StatusNotification` payload for the connector with this ID. `None` when no connector
    /// has it any more.
    fn connector_status_payload(s: &Self::Cs, connector_id: i64) -> Option<serde_json::Value>;

    /// Sets the reading context `Trigger` on every meter sample, and in 2.x the boot reason
    /// `Triggered`.
    fn mark_triggered(action: &mut Self::Action);

    /// The `Updated` event of this transaction and the log scope of the connector that holds it.
    /// `None` when no connector holds it any more (2.x only).
    fn triggered_transaction_event(
        _s: &mut Self::Cs,
        _transaction_id: &str,
    ) -> Option<(Scope, Self::Action)> {
        None
    }

    /// Build a `TransactionEvent(Started)` for `scope`, minting a tx id (2.0.1 only).
    fn start_event(_s: &mut Self::Cs, _scope: Scope) -> serde_json::Value {
        serde_json::json!({})
    }

    /// Build a `TransactionEvent(Ended)` for `scope`, or `None` if idle (2.0.1 only).
    fn stop_event(_s: &mut Self::Cs, _scope: Scope) -> Option<serde_json::Value> {
        None
    }

    /// Builds a script's raw `TransactionEvent` (2.x only). The error says why nothing is sent.
    fn script_transaction_event(
        _s: &mut Self::Cs,
        _scope: Scope,
        _overrides: serde_json::Value,
    ) -> Result<serde_json::Value, String> {
        Err("not supported by this version".to_string())
    }

    /// Apply a successful response's side-effects (1.6 transaction bookkeeping; 2.0.1 confirms the
    /// eagerly-minted tx).
    fn apply_post_send(
        s: &mut Self::Cs,
        name: &str,
        scope: Scope,
        started_tx: Option<&str>,
        response: &serde_json::Value,
    );

    /// Roll back an eagerly-minted transaction whose send failed (2.0.1 only; 1.6 is a no-op).
    fn rollback_tx(_s: &mut Self::Cs, _scope: Scope, _started_tx: Option<&str>) {}

    /// Scopes with a live transaction (1.6: open; 2.0.1: confirmed), for the auto-MeterValues tick.
    fn active_meter_scopes(s: &Self::Cs) -> Vec<Scope>;

    /// Reset the meter tick when transactions transition idle→active (1.6 only; 2.0.1 resets eagerly
    /// in `start_event`). Updates the remembered "any active" flag.
    fn track_meter_reset(_s: &Self::Cs, _tx_was_active: &mut bool, _meter_tick: &mut u32) {}
}

/// Parse a connector/evse id, tolerating a leading `e`/`c` label (e.g. `e1`, `c2`).
pub fn parse_id(raw: &str) -> Option<i64> {
    raw.trim()
        .trim_start_matches(['e', 'c', 'E', 'C'])
        .trim()
        .parse()
        .ok()
}

// --- State table -----------------------------------------------------------

#[derive(Clone, Debug, TableEntry)]
#[table_entry(header = NvHeader)]
struct NvRow {
    #[column(name = "Name", min = 18, max = 30)]
    name: String,
    #[column(name = "Unit", min = 6, max = 6)]
    unit: String,
    #[column(name = "Value", min = 6, max = 30)]
    value: String,
}

impl From<NvRowData> for NvRow {
    fn from(d: NvRowData) -> Self {
        NvRow {
            name: d.name,
            unit: d.unit,
            value: d.value,
        }
    }
}

// --- Connector table -------------------------------------------------------

/// A row in the connector table: charge-point id + connector label (empty for the CS row).
#[derive(Clone, Debug, TableEntry)]
#[table_entry(header = ConnHeader)]
struct ConnRow {
    #[column(name = "Charge Point", min = 12, max = 40)]
    cp: String,
    #[column(name = "Connector", min = 9, max = 16)]
    connector: String,
}

// --- Config / variable table -----------------------------------------------

#[derive(Clone, Debug, TableEntry)]
#[table_entry(header = ConfigHeader)]
struct ConfigRow {
    #[column(name = "Key", min = 16, max = 30)]
    key: String,
    #[column(name = "Value", min = 8, max = 30)]
    value: String,
    #[column(name = "ReadOnly", min = 9, max = 9)]
    ro: String,
}

/// Which state row an edit overlay is changing (CS-level identity or connector metering/status).
/// `open_edit` picks the right mapping from the selection.
#[derive(Clone, Copy)]
pub enum EditField {
    // Connector-level
    EvseId,
    ConnectorId,
    Phases,
    Voltage,
    Current(usize),
    Power,
    Frequency,
    TotalEnergy,
    SessionEnergy,
    Soc,
    Temperature,
    Status,
    ChargingState,
    Rfid,
    // CS-level
    Model,
    Vendor,
    FirmwareVersion,
    SerialNumber,
    // CS-level, 1.6 only (OC-R-104)
    Iccid,
    Imsi,
    MeterSerialNumber,
    MeterType,
}

impl EditField {
    /// Map a CS-level state-table row (see `CsState::cs_rows`). Reserved RFID (row 4),
    /// Reservation ID (row 5) and Registration Status (row 6) are read-only. Rows 7-10 (OC-R-104)
    /// exist only on 1.6's state table;
    /// 2.0.1/2.1 never render that many CS-level rows, so those indices are never queried there.
    pub fn from_cs_row(row: usize) -> Option<EditField> {
        Some(match row {
            0 => EditField::Model,
            1 => EditField::Vendor,
            2 => EditField::FirmwareVersion,
            3 => EditField::SerialNumber,
            7 => EditField::Iccid,
            8 => EditField::Imsi,
            9 => EditField::MeterSerialNumber,
            10 => EditField::MeterType,
            _ => return None,
        })
    }

    pub fn label(self) -> &'static str {
        match self {
            EditField::EvseId => "EVSE ID",
            EditField::ConnectorId => "Connector ID",
            EditField::Phases => "Used Phases",
            EditField::Voltage => "Voltage",
            EditField::Current(0) => "Current L1",
            EditField::Current(1) => "Current L2",
            EditField::Current(_) => "Current L3",
            EditField::Power => "Power",
            EditField::Frequency => "Frequency",
            EditField::TotalEnergy => "Total Energy",
            EditField::SessionEnergy => "Session Energy",
            EditField::Soc => "State of Charge",
            EditField::Temperature => "Temperature",
            EditField::Status => "Status",
            EditField::ChargingState => "Charging State",
            EditField::Rfid => "RFID",
            EditField::Model => "Model",
            EditField::Vendor => "Vendor",
            EditField::FirmwareVersion => "Firmware Version",
            EditField::SerialNumber => "Serial Number",
            EditField::Iccid => "ICCID",
            EditField::Imsi => "IMSI",
            EditField::MeterSerialNumber => "Meter Serial Number",
            EditField::MeterType => "Meter Type",
        }
    }
}

pub const PHASE_CHOICES: [&str; 7] = ["L1", "L2", "L3", "L1,L2", "L1,L3", "L2,L3", "L1,L2,L3"];

/// A widget for an edit overlay's value (a choice list / number / text input).
pub enum EditKind {
    Choice(Widget<SelectionState<String>, Selection<String>>),
    Number(Widget<InputFieldState, InputField<f64>>),
    Text(Widget<InputFieldState, InputField<String>>),
}

/// A resolved edit value, handed to [`ClientVersion::apply_edit`].
pub enum ResolvedEdit {
    Choice(String),
    Number(f64),
    Text(String),
}

/// The single modal overlay over the client view (mutually exclusive by construction). The derive
/// supplies `is_active`/`take`/`close` and common-key routing (`Esc` closes, `Tab`/`BackTab` cycle
/// focus on the tagged variants); each variant's `Enter`/inner dispatch stays in `handle_events`.
#[derive(Overlay)]
enum ClientOverlay {
    #[overlay(none)]
    None,
    /// State-row edit (choice/number/text).
    #[overlay(esc_close)]
    Edit(Box<EditOverlay>),
    /// Config-key editor.
    #[overlay(focus_cycle)]
    Config(Box<ConfigEditDialog>),
    /// Action send dialog (routes all keys via its own `input()`).
    Action(Box<ActionDialog>),
    /// Module re-setup dialog.
    #[overlay(focus_cycle)]
    Setup(Box<OcppSetupDialog>),
    /// Lua scripts editor (routes all keys via its own `handle_events()`).
    Scripts(Box<ScriptDialog<OcppTrigger>>),
}

ferrowl_ui::impl_overlay_keys!(ConfigEditDialog, OcppSetupDialog);

/// A state-row edit overlay: which field, the scope it targets (`Scope::CS` = CS-level), and the
/// input widget.
pub struct EditOverlay {
    pub field: EditField,
    pub scope: Scope,
    kind: EditKind,
}

// --- View ------------------------------------------------------------------

type StateTable = Widget<TableState<NvRow, 3>, Table<NvRow, NvHeader, 3>>;
type ConnTable = Widget<TableState<ConnRow, 2>, Table<ConnRow, ConnHeader, 2>>;
type ConfigTable = Widget<TableState<ConfigRow, 3>, Table<ConfigRow, ConfigHeader, 3>>;
type MsgTable = Widget<TableState<MsgRow, 5>, Table<MsgRow, MsgHeader, 5>>;

/// Results produced mid-tick (in `handle_events`/`refresh`) and consumed by a later `refresh`:
/// a queued send, a queued module re-setup, or a built replacement view (version/role switch).
#[derive(Default)]
struct Deferred {
    /// A pending send: action name, payload, and the scope it targets.
    send: Option<(String, serde_json::Value, Scope)>,
    setup: Option<(OcppSpec, String, Vec<ferrowl_ocpp::HeaderDef>)>,
    replacement: Option<Box<dyn ModuleView>>,
}

/// Simulation + liveness bookkeeping: the Lua sim handle, the script action queue, and the tick
/// counters / online & log-file tracking advanced each `refresh`.
#[derive(Default)]
struct SimRuntime {
    handle: Option<OcppSimHandle>,
    /// Actions enqueued by Lua scripts (with their scope), drained and sent each `refresh`.
    action_queue: ScopedActionQueue,
    meter_tick: u32,
    /// Whether any connector had an open transaction on the previous `refresh` (1.6 meter reset).
    tx_was_active: bool,
    heartbeat_tick: u32,
    was_online: bool,
    logged_seq: u64,
    applied_log_file: Option<String>,
    /// Displayed connection status, published each refresh and read by Lua.
    status: StatusCell,
}

#[focusable]
#[derive(Focus)]
pub struct ClientView<V: ClientVersion> {
    spec: OcppSpec,
    device_path: String,
    device: OcppDeviceConfig,
    backend: OcppClient<V>,
    state: Arc<RwLock<V::Cs>>,
    log: SharedLog,
    /// Dedicated ring for Lua sim output (`C_Log:*`/`print()`) and sim lifecycle messages,
    /// separate from `log`'s connection/status/traffic lines.
    script_log: SharedLog,
    // Focus panes, declared in Tab-cycle order (see `#[derive(Focus)]`). The config trio is only
    // reachable for the CS-level entry, gated with `#[focus(when = self.cs_selected())]`.
    #[focus]
    conn_input: Widget<InputFieldState, InputField<String>>,
    #[focus]
    conn_table: ConnTable,
    #[focus]
    state_table: StateTable,
    #[focus]
    scripts_button: Widget<ButtonState, Button>,
    #[focus]
    actions: Widget<SelectionState<String>, Selection<String>>,
    #[focus(when = self.cs_selected())]
    config_table: ConfigTable,
    #[focus(when = self.cs_selected())]
    key_input: Widget<InputFieldState, InputField<String>>,
    #[focus(when = self.cs_selected())]
    value_input: Widget<InputFieldState, InputField<String>>,
    #[focus]
    msg_table: MsgTable,
    #[focus]
    code: Widget<CodeInputFieldState, CodeInputField>,
    /// All messages from the backend (every scope).
    messages: Vec<OcppMessage>,
    /// Messages for the currently-selected scope, indexed by the message table.
    visible_messages: Vec<OcppMessage>,
    /// The single active modal overlay (edit / config / action / setup / scripts).
    overlay: ClientOverlay,
    /// Results produced mid-tick, consumed by a later `refresh` (send / re-setup / replacement).
    deferred: Deferred,
    /// Identity of this view instance in the session registry (SC-R-080).
    instance_id: u64,
    /// Simulation + liveness bookkeeping (sim handle, action queue, tick counters, online/log).
    runtime: SimRuntime,
    code_content: String,
    compact: bool,
    /// Action-list level cached so `sync_actions` only rebuilds on a CS↔connector change.
    actions_for_connector: Option<bool>,
    /// UI-R-314/UI-R-315 — a stop-bearing lifecycle command (`:stop`/`:restart`) that has
    /// signalled `request_stop()` and is waiting for `refresh()` to observe `poll_stop()`
    /// complete before logging its outcome (and, for `Restart`, running the follow-up start).
    pending_lifecycle: Option<PendingLifecycle>,
    /// CL-R-057 — the settled outcome of the most recently completed `PendingLifecycle::Stop`,
    /// consumed by [`ModuleView::take_stop_outcome`] rather than re-derived from the log.
    last_stop_outcome: Option<crate::module::view::StopOutcome>,
    _version: PhantomData<V>,
}

/// UI-R-314/UI-R-315/UI-R-350 — the follow-up state a deferred stop-bearing lifecycle command or
/// applied configuration edit needs once its `poll_stop()` completes.
enum PendingLifecycle {
    Stop,
    Restart,
    ApplySetup {
        follow_up: Box<SetupFollowUp>,
        /// UI-R-354 — a lifecycle command merged into the pending apply.
        then: Option<MergedCommand>,
    },
}

/// What an applied `:edit` still has to do once its deferred stop settles: build the view that
/// replaces this one (role or version changed), or adopt the new spec in place and reconnect if the station was
/// connected when the edit was confirmed (OC-R-085).
enum SetupFollowUp {
    Replace {
        role: OcppRole,
        spec: Box<OcppSpec>,
        path: String,
        device: Box<OcppDeviceConfig>,
    },
    InPlace {
        spec: Box<OcppSpec>,
        path: String,
        device: Box<OcppDeviceConfig>,
        was_online: bool,
    },
}

impl<V: ClientVersion> HasState for ClientView<V> {
    type State = V::Cs;

    fn state(&self) -> &Arc<RwLock<Self::State>> {
        &self.state
    }
}

impl<V: ClientVersion> ClientView<V> {
    pub fn new(spec: OcppSpec, device_path: String, device: OcppDeviceConfig) -> Self {
        let state = Arc::new(RwLock::new(V::Cs::default()));
        // Seed connectors from the device config (else keep the single default connector).
        if !device.connectors.is_empty() {
            with_state_mut(&state, |s| {
                s.clear_connectors();
                for c in &device.connectors {
                    V::seed_connector(s, c);
                }
                if s.connector_count() == 0 {
                    V::add_connector(s, "1");
                }
            });
        }
        // Seed persisted config keys from the device config (else keep the built-in defaults).
        if !device.config.is_empty() {
            with_state_mut(&state, |s| {
                *s.config_mut() = device
                    .config
                    .iter()
                    .map(|c| ConfigKey {
                        key: c.key.clone(),
                        value: c.value.clone(),
                        readonly: c.readonly,
                    })
                    .collect();
            });
        }
        // Seed CS boot identity from the device config (OC-R-103); a field left unset keeps the
        // built-in default rather than being overwritten with an empty string.
        with_state_mut(&state, |s| {
            for (name, value) in [
                ("Model", &device.model),
                ("Vendor", &device.vendor),
                ("Firmware Version", &device.firmware_version),
                ("Serial Number", &device.serial_number),
                ("ICCID", &device.iccid),
                ("IMSI", &device.imsi),
                ("Meter Serial Number", &device.meter_serial_number),
                ("Meter Type", &device.meter_type),
            ] {
                if let Some(value) = value {
                    s.cs_set(name, ferrowl_lua::module::ValueType::String(value.clone()));
                }
            }
        });
        let cp = spec.name.clone();
        let (conn_rows, state_rows, config_rows) = with_state(&state, |s| {
            (
                conn_rows::<V>(&cp, s),
                nv_rows(s.cs_state_rows()),
                config_rows(s),
            )
        });
        let mut view = Self {
            instance_id: crate::registry::next_instance_id(),
            device_path,
            device,
            backend: OcppClient::new(),
            state,
            log: Arc::new(AsyncRwLock::new(LogRing::init())),
            script_log: Arc::new(AsyncRwLock::new(LogRing::init())),
            conn_table: render::conn_table(conn_rows),
            conn_input: render::panel_input(V::add_connector_placeholder()),
            state_table: render::nv_table(state_rows),
            config_table: render::config_table::<V>(config_rows),
            key_input: render::panel_input("Key"),
            value_input: render::panel_input("Value"),
            actions: render::action_list(Vec::new()),
            msg_table: render::msg_table(),
            messages: Vec::new(),
            visible_messages: Vec::new(),
            code: render::code_view(),
            scripts_button: render::scripts_button(),
            overlay: ClientOverlay::None,
            focus: ClientViewFocus::ConnTable,
            view_focused: false,
            deferred: Deferred::default(),
            runtime: SimRuntime::default(),
            code_content: String::new(),
            compact: false,
            actions_for_connector: None,
            pending_lifecycle: None,
            last_stop_outcome: None,
            _version: PhantomData,
            spec,
        };
        // The connector table defaults to row 0 (the CS row) selected.
        view.sync_actions();
        view.start_sim();
        view
    }

    /// Whether the connector table's selection is the CS-level row (row 0 / none).
    fn cs_selected(&self) -> bool {
        !matches!(self.conn_table.state.table_state().selected(), Some(i) if i >= 1)
    }

    /// The scope of the selected connector-table row (CS row → `Scope::CS`).
    fn selected_scope(&self) -> Scope {
        match self.conn_table.state.table_state().selected() {
            Some(i) if i >= 1 => self.with_state(|s| {
                if i - 1 < s.connector_count() {
                    V::scope_of(s, i - 1)
                } else {
                    Scope::CS
                }
            }),
            _ => Scope::CS,
        }
    }

    fn enabled_scripts(&self) -> Vec<ScriptDef<OcppTrigger>> {
        self.device
            .scripts
            .iter()
            .filter(|s| s.enabled)
            .cloned()
            .collect()
    }
}

impl<V: ClientVersion> ModuleView for ClientView<V> {
    fn name(&self) -> String {
        self.spec.name.clone()
    }

    fn is_overlay_active(&self) -> bool {
        self.overlay.is_active()
    }

    fn render(&mut self, frame: &mut ratatui::Frame, area: ratatui::layout::Rect) {
        self.render_impl(frame, area);
    }

    fn render_overlay(&mut self, frame: &mut ratatui::Frame, area: ratatui::layout::Rect) {
        self.render_overlay_impl(frame, area);
    }

    fn handle_events(&mut self, modifiers: KeyModifiers, code: KeyCode) -> EventResult {
        self.handle_events_impl(modifiers, code)
    }

    fn refresh<'a>(&'a mut self) -> crate::module::view::RefreshFuture<'a> {
        self.refresh_impl()
    }

    fn handle_command<'a>(&'a mut self, cmd: &'a str) -> crate::module::view::CommandFuture<'a> {
        self.handle_command_impl(cmd)
    }

    fn lifecycle_pending(&self) -> bool {
        self.pending_lifecycle.is_some()
    }

    fn take_stop_outcome(&mut self) -> Option<crate::module::view::StopOutcome> {
        self.last_stop_outcome.take()
    }

    fn commands(&self) -> &[CommandDescriptor] {
        static DESCRIPTORS: std::sync::OnceLock<Vec<CommandDescriptor>> =
            std::sync::OnceLock::new();
        DESCRIPTORS.get_or_init(|| {
            OCPP_CLIENT_COMMAND_SPECS
                .iter()
                .map(|s| s.descriptor)
                .collect()
        })
    }

    fn keybinds(&self) -> &[CommandDescriptor] {
        &OCPP_CLIENT_KEYBINDS
    }

    fn log(&self) -> SharedLog {
        self.log.clone()
    }

    fn script_log(&self) -> Option<SharedLog> {
        Some(self.script_log.clone())
    }

    fn clone_setup(&self, name: &str) -> Box<dyn SetupView> {
        Box::new(OcppSetupView::from_dialog(
            self.edit_dialog().into_clone(name),
        ))
    }

    fn session_spec(&self, base: &std::path::Path) -> Option<serde_json::Value> {
        let device_path = ferrowl_util::path::relativize_under(base, &self.device_path);
        let module = crate::module::ocpp::config::session::OcppModuleSpec::from_spec(
            &self.spec,
            &device_path,
        );
        let mut v = serde_json::to_value(&module).ok()?;
        v.as_object_mut()?.insert("type".into(), "ocpp".into());
        Some(v)
    }

    fn take_replacement(&mut self) -> Option<Box<dyn ModuleView>> {
        self.deferred.replacement.take()
    }

    fn script_list(&self) -> Option<ScriptList> {
        Some(ScriptList::Ocpp(self.device.scripts.clone()))
    }

    fn set_script_list(&mut self, scripts: ScriptList) -> Result<(), SetScriptsError> {
        self.device.scripts = scripts.into_ocpp().map_err(SetScriptsError::Mismatch)?;
        self.start_sim();
        Ok(())
    }

    fn module_host(&self) -> Option<std::sync::Arc<dyn ferrowl_lua::module::ModuleHost>> {
        Some(std::sync::Arc::new(crate::registry::OcppClientEntry {
            state: self.state.clone(),
            queue: self.runtime.action_queue.clone(),
            instance_id: self.instance_id,
            status: self.runtime.status.clone(),
        }))
    }
}

static OCPP_CLIENT_KEYBINDS: [CommandDescriptor; 4] = [
    CommandDescriptor {
        name: "Tab / Shift+Tab",
        description: "next / previous pane",
    },
    CommandDescriptor {
        name: "Enter",
        description: "activate focused pane (edit/add/trigger)",
    },
    CommandDescriptor {
        name: "Space",
        description: "activate focused table/button",
    },
    CommandDescriptor {
        name: "d",
        description: "delete selected connector / config key",
    },
];

/// The parsed form of every command the CS client view accepts; produced by [`parse_command`]
/// over [`OCPP_CLIENT_COMMAND_SPECS`]. The exhaustive `match` in `handle_command_impl` is what
/// guarantees a table entry cannot exist without a handler.
pub(super) enum OcppClientCmd {
    Start,
    Stop,
    Restart,
    Edit,
    Compact,
    WriteDevice(Option<String>),
    Log(Option<String>),
}

/// Single source for this view's commands: aliases, help row, and parse target per entry.
pub(super) static OCPP_CLIENT_COMMAND_SPECS: [CommandSpec<OcppClientCmd>; 7] = [
    CommandSpec {
        aliases: &["e", "edit"],
        descriptor: CommandDescriptor {
            name: ":e | :edit",
            description: "edit module setup",
        },
        build: |_| OcppClientCmd::Edit,
    },
    CommandSpec {
        aliases: &["start"],
        descriptor: CommandDescriptor {
            name: ":start",
            description: "connect to the CSMS",
        },
        build: |_| OcppClientCmd::Start,
    },
    CommandSpec {
        aliases: &["stop"],
        descriptor: CommandDescriptor {
            name: ":stop",
            description: "disconnect",
        },
        build: |_| OcppClientCmd::Stop,
    },
    CommandSpec {
        aliases: &["restart"],
        descriptor: CommandDescriptor {
            name: ":restart",
            description: "reconnect",
        },
        build: |_| OcppClientCmd::Restart,
    },
    CommandSpec {
        aliases: &["compact"],
        descriptor: CommandDescriptor {
            name: ":compact",
            description: "toggle compact rows",
        },
        build: |_| OcppClientCmd::Compact,
    },
    CommandSpec {
        aliases: &["wd", "write-device"],
        descriptor: CommandDescriptor {
            name: ":wd | :write-device [path]",
            description: "save device config",
        },
        build: |rest| OcppClientCmd::WriteDevice(rest.map(str::to_string)),
    },
    CommandSpec {
        aliases: &["log"],
        descriptor: CommandDescriptor {
            name: ":log [file]",
            description: "set/clear log file",
        },
        build: |rest| OcppClientCmd::Log(rest.map(str::to_string)),
    },
];

/// Convert version-agnostic state rows into the view's table rows.
fn nv_rows(rows: Vec<NvRowData>) -> Vec<NvRow> {
    rows.into_iter().map(NvRow::from).collect()
}

/// Connector-table rows: a CS row (empty connector) followed by one row per connector.
fn conn_rows<V: ClientVersion>(cp: &str, s: &V::Cs) -> Vec<ConnRow> {
    let mut rows = vec![ConnRow {
        cp: cp.to_string(),
        connector: String::new(),
    }];
    for i in 0..s.connector_count() {
        rows.push(ConnRow {
            cp: cp.to_string(),
            connector: V::scope_of(s, i).label(),
        });
    }
    rows
}

/// Config/variable-table rows from the store.
fn config_rows<S: ClientState>(s: &S) -> Vec<ConfigRow> {
    s.config()
        .iter()
        .map(|c| ConfigRow {
            key: c.key.clone(),
            value: c.value.clone(),
            ro: if c.readonly { "yes" } else { "no" }.to_string(),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::module::ocpp::config::session::{OcppProtocol, OcppRole, OcppVersion};
    use ferrowl_ocpp::{V1_6, V2_0_1};
    use ferrowl_test_support::{reserve_temp_dir, wait_until_async};

    fn client_view<V: ClientVersion>(version: OcppVersion) -> ClientView<V> {
        let spec = OcppSpec {
            name: "cs".into(),
            version,
            role: OcppRole::Client,
            protocol: OcppProtocol::Ws,
            ip: "127.0.0.1".into(),
            port: 0,
            path: String::new(),
            timeout_ms: None,
            reconnect: None,
            auto_boot: None,
            security: Default::default(),
        };
        ClientView::<V>::new(spec, String::new(), OcppDeviceConfig::default())
    }

    #[test]
    /// NF-R-072 — `session_spec` relativizes `device_path` against the `:write` target directory.
    fn ut_ocpp_session_spec_relativizes_device() {
        let dir = reserve_temp_dir("ferrowl_ocpp_client_nfr072");
        let device_path = dir.join("dev.toml").to_string_lossy().into_owned();
        let spec = OcppSpec {
            name: "cs".into(),
            version: OcppVersion::V1_6,
            role: OcppRole::Client,
            protocol: OcppProtocol::Ws,
            ip: "127.0.0.1".into(),
            port: 0,
            path: String::new(),
            timeout_ms: None,
            reconnect: None,
            auto_boot: None,
            security: Default::default(),
        };
        let view = ClientView::<V1_6>::new(spec, device_path, OcppDeviceConfig::default());
        let v = view.session_spec(dir.path()).unwrap();
        assert_eq!(v["device"], "dev.toml");
    }

    /// The Tab focus order visits the Payload pane and wraps; BackTab reverses it. One per version.
    fn assert_focus_cycle<V: ClientVersion>(version: OcppVersion) {
        let mut v = client_view::<V>(version);
        // Default selection is the CS row, so the config panes are in the cycle.
        v.focus = ClientViewFocus::ConnTable;
        let mut seen = vec![v.focus];
        for _ in 0..10 {
            v.focus_next();
            seen.push(v.focus);
        }
        assert!(
            seen.contains(&ClientViewFocus::Code),
            "Payload pane not in Tab order"
        );
        // 10 steps from Connectors wraps the full CS-level cycle back to Connectors.
        assert_eq!(
            v.focus,
            ClientViewFocus::ConnTable,
            "focus_next did not wrap to start"
        );
        // BackTab from Connectors lands on the add-connector input (reverse order).
        v.focus_previous();
        assert_eq!(v.focus, ClientViewFocus::ConnInput);
    }

    #[test]
    /// UI-R-049 — the 1.6 client view's focus cycle includes the payload pane.
    fn focus_cycle_includes_payload_pane_v1_6() {
        assert_focus_cycle::<V1_6>(OcppVersion::V1_6);
    }

    #[test]
    /// UI-R-049 — the 2.0.1 client view's focus cycle includes the payload pane.
    fn focus_cycle_includes_payload_pane_v2_0_1() {
        assert_focus_cycle::<V2_0_1>(OcppVersion::V2_0_1);
    }

    /// Connector rows that are display-only (no editable field): the CSMS-driven charge limits and
    /// reservation readouts.
    const READONLY_CONN_ROWS: &[&str] = &[
        "Charge Limit",
        "Default Charge Limit",
        "Max Charge Limit",
        "External Charge Limit",
        "Effective Charge Limit",
        "Reserved RFID",
        "Reservation ID",
    ];

    /// The connector state-table row order and `V::conn_edit_field` must stay in lockstep, with the
    /// only unmapped rows being the read-only ones in [`READONLY_CONN_ROWS`].
    #[test]
    /// OC-R-258, OC-R-262 — the limit rows have no edit field, so the operator cannot change them.
    fn edit_field_conn_rows_align_v1_6() {
        use crate::module::ocpp::client::v1_6::state::ConnectorState;
        let rows = ConnectorState::new(1).rows(&Default::default());
        for (i, row) in rows.iter().enumerate() {
            match V1_6::conn_edit_field(i) {
                Some(f) => assert_eq!(f.label(), row.name, "row {i} label mismatch"),
                None => assert!(
                    READONLY_CONN_ROWS.contains(&row.name.as_str()),
                    "row {i} ({}) unmapped",
                    row.name
                ),
            }
        }
        assert!(V1_6::conn_edit_field(rows.len()).is_none());
    }

    #[test]
    /// OC-R-258, OC-R-262 — the limit rows have no edit field, so the operator cannot change them.
    fn edit_field_conn_rows_align_v2_0_1() {
        use crate::module::ocpp::client::v2_0_1::state::ConnectorState;
        let rows = ConnectorState::new(1, 1).rows(&Default::default());
        for (i, row) in rows.iter().enumerate() {
            match V2_0_1::conn_edit_field(i) {
                Some(f) => assert_eq!(f.label(), row.name, "row {i} label mismatch"),
                None => assert!(
                    READONLY_CONN_ROWS.contains(&row.name.as_str()),
                    "row {i} ({}) unmapped",
                    row.name
                ),
            }
        }
        assert!(V2_0_1::conn_edit_field(rows.len()).is_none());
    }

    /// The CS state-table row order and `EditField::from_cs_row` must stay in lockstep (shared
    /// across versions; the only unmapped rows are the read-only reservation and registration readouts).
    fn assert_cs_rows_align(rows: &[NvRowData]) {
        const READONLY_CS_ROWS: &[&str] =
            &["Reserved RFID", "Reservation ID", "Registration Status"];
        for (i, row) in rows.iter().enumerate() {
            match EditField::from_cs_row(i) {
                Some(f) => assert_eq!(f.label(), row.name, "row {i} label mismatch"),
                None => assert!(
                    READONLY_CS_ROWS.contains(&row.name.as_str()),
                    "row {i} ({}) unmapped",
                    row.name
                ),
            }
        }
    }

    #[test]
    fn edit_field_cs_rows_align_v1_6() {
        let s = crate::module::ocpp::client::v1_6::state::CsState::default();
        assert_cs_rows_align(&s.cs_state_rows());
    }

    #[test]
    fn edit_field_cs_rows_align_v2_0_1() {
        let s = crate::module::ocpp::client::v2_0_1::state::CsState::default();
        assert_cs_rows_align(&s.cs_state_rows());
    }

    // --- Esc-confirm migration: Setup / Config overlays --------------------------------------

    #[test]
    /// UI-R-023 — Esc opens the close-confirm on the setup overlay; Enter closes it.
    fn setup_overlay_esc_opens_confirm_enter_closes() {
        let mut v = client_view::<V1_6>(OcppVersion::V1_6);
        v.overlay = ClientOverlay::Setup(Box::new(OcppSetupDialog::new()));
        ModuleView::handle_events(&mut v, KeyModifiers::NONE, KeyCode::Esc);
        assert!(
            v.overlay.is_active(),
            "Esc must not close the setup dialog outright (opens close-confirm)"
        );
        ModuleView::handle_events(&mut v, KeyModifiers::NONE, KeyCode::Enter);
        assert!(
            !v.overlay.is_active(),
            "Enter in close-confirm must close the setup dialog"
        );
    }

    #[test]
    /// UI-R-023 — Esc opens the close-confirm on the config overlay; Enter closes it.
    fn config_overlay_esc_opens_confirm_enter_closes() {
        let mut v = client_view::<V1_6>(OcppVersion::V1_6);
        v.overlay = ClientOverlay::Config(Box::new(ConfigEditDialog::new(
            0,
            &ConfigKey {
                key: "k".into(),
                value: "v".into(),
                readonly: false,
            },
        )));
        ModuleView::handle_events(&mut v, KeyModifiers::NONE, KeyCode::Esc);
        assert!(
            v.overlay.is_active(),
            "Esc must not close the config-key editor outright (opens close-confirm)"
        );
        ModuleView::handle_events(&mut v, KeyModifiers::NONE, KeyCode::Enter);
        assert!(
            !v.overlay.is_active(),
            "Enter in close-confirm must close the config-key editor"
        );
    }

    #[tokio::test]
    /// UI-R-059 — a header added via real keystrokes through the setup dialog's `handle_events`
    /// (typing name/value and pressing Enter to add, as a real user does — not by poking
    /// `dialog.extra_headers` directly) must survive confirming the dialog via `:edit` and
    /// reopening it.
    async fn ut_header_added_via_keystrokes_survives_edit_confirm_and_reopen() {
        let mut v = client_view::<V1_6>(OcppVersion::V1_6);
        v.handle_command("edit").await;
        assert!(v.overlay.is_active(), "edit must open the setup overlay");

        // Give the dialog a name so `resolve()` can succeed later.
        for c in "cs-1".chars() {
            ModuleView::handle_events(&mut v, KeyModifiers::NONE, KeyCode::Char(c));
        }

        // Tab from Name to HeaderNameInput: ConfigPath, Version, Role, Reconnect, AutoBoot, Ip,
        // Port, Path, then HeaderNameInput — 9 hops (ws/client dialog, headers table hidden while
        // empty; Protocol is a derived read-only display, not in the focus cycle, OC-R-127).
        for _ in 0..9 {
            ModuleView::handle_events(&mut v, KeyModifiers::NONE, KeyCode::Tab);
        }
        for c in "X-Tenant".chars() {
            ModuleView::handle_events(&mut v, KeyModifiers::NONE, KeyCode::Char(c));
        }
        ModuleView::handle_events(&mut v, KeyModifiers::NONE, KeyCode::Tab); // -> HeaderValueInput
        for c in "acme-1".chars() {
            ModuleView::handle_events(&mut v, KeyModifiers::NONE, KeyCode::Char(c));
        }
        ModuleView::handle_events(&mut v, KeyModifiers::NONE, KeyCode::Enter); // add the header

        if let ClientOverlay::Setup(dialog) = &v.overlay {
            assert_eq!(
                dialog.extra_headers().len(),
                1,
                "the header must land in the dialog's working list right after Enter-to-add"
            );
        } else {
            panic!("setup overlay must still be open after adding a header");
        }

        // Confirm/close the dialog: the literal reported sequence is a second bare Enter right
        // after add — reproduce that exactly rather than assuming a Tab away first.
        ModuleView::handle_events(&mut v, KeyModifiers::NONE, KeyCode::Enter);
        assert!(
            !v.overlay.is_active(),
            "Enter must confirm and close the setup dialog after a header was added"
        );

        v.refresh_impl().await;
        assert_eq!(
            v.device.extra_headers.len(),
            1,
            "the added header must land on the device after refresh_impl processes deferred.setup"
        );
        assert_eq!(v.device.extra_headers[0].name, "X-Tenant");

        // Reopen via :edit (the reported repro step) and check the dialog reflects it.
        v.handle_command("edit").await;
        if let ClientOverlay::Setup(dialog) = &v.overlay {
            assert_eq!(
                dialog.extra_headers().len(),
                1,
                "the reopened setup dialog must show the previously added header"
            );
        } else {
            panic!("edit must reopen the setup overlay");
        }
    }

    // --- Module lifecycle: connection loss / role-version switch -----------------------------

    #[tokio::test]
    /// OC-R-062 — losing the connection halts automatic transmission and resets the heartbeat
    /// cadence counter.
    async fn losing_connection_resets_heartbeat_and_halts_autotransmit() {
        let mut v = client_view::<V1_6>(OcppVersion::V1_6);
        // Simulate having been connected with the heartbeat counter part-way to its next beat. The
        // backend was never started, so it reports offline: this tick is the online→offline edge.
        v.runtime.was_online = true;
        v.runtime.heartbeat_tick = 7;
        assert!(!v.backend.is_online());

        v.refresh_impl().await;
        assert_eq!(
            v.runtime.heartbeat_tick, 0,
            "connection loss must reset the heartbeat cadence counter"
        );
        assert!(!v.runtime.was_online, "the offline state must be recorded");

        // While offline the auto-Heartbeat block is skipped, so the counter never advances — all
        // automatic transmission stays halted.
        v.refresh_impl().await;
        assert_eq!(
            v.runtime.heartbeat_tick, 0,
            "no heartbeat may be scheduled while offline"
        );
    }

    #[tokio::test]
    /// OC-R-085 — changing role or OCPP version replaces the view; any other change reconfigures
    /// the running instance in place, reconnecting only if it was connected.
    async fn role_or_version_change_replaces_view_else_reconfigures_in_place() {
        // Role change (client → server): the view is replaced.
        let mut v = client_view::<V1_6>(OcppVersion::V1_6);
        let mut edited = v.spec.clone();
        edited.role = OcppRole::Server;
        v.deferred.setup = Some((edited, String::new(), Vec::new()));
        wait_until_async(
            "lifecycle settles",
            std::time::Duration::from_millis(5),
            std::time::Duration::from_secs(10),
            async || {
                v.refresh_impl().await;
                (!v.lifecycle_pending()).then_some(())
            },
        )
        .await;
        assert!(
            v.take_replacement().is_some(),
            "a role change must replace the view"
        );

        // OCPP version change: the view is replaced.
        let mut v = client_view::<V1_6>(OcppVersion::V1_6);
        let mut edited = v.spec.clone();
        edited.version = OcppVersion::V2_0_1;
        v.deferred.setup = Some((edited, String::new(), Vec::new()));
        wait_until_async(
            "lifecycle settles",
            std::time::Duration::from_millis(5),
            std::time::Duration::from_secs(10),
            async || {
                v.refresh_impl().await;
                (!v.lifecycle_pending()).then_some(())
            },
        )
        .await;
        assert!(
            v.take_replacement().is_some(),
            "a version change must replace the view"
        );

        // Any other change (here the endpoint port): reconfigure in place. The instance was never
        // connected, so it must not reconnect — no replacement, spec updated, still offline.
        let mut v = client_view::<V1_6>(OcppVersion::V1_6);
        let mut edited = v.spec.clone();
        edited.port = 4711;
        v.deferred.setup = Some((edited.clone(), String::new(), Vec::new()));
        wait_until_async(
            "lifecycle settles",
            std::time::Duration::from_millis(5),
            std::time::Duration::from_secs(10),
            async || {
                v.refresh_impl().await;
                (!v.lifecycle_pending()).then_some(())
            },
        )
        .await;
        assert!(
            v.take_replacement().is_none(),
            "a non-role/version change must not replace the view"
        );
        assert_eq!(
            v.spec, edited,
            "the in-place reconfigure must adopt the spec"
        );
        assert!(
            !v.backend.is_online(),
            "an instance that was not connected must not reconnect on reconfigure"
        );
    }

    #[tokio::test]
    /// UI-R-099 — an edited header list survives an in-place setup confirm: `refresh_impl`
    /// must apply the dialog's `extra_headers` onto the reconfigured device, not just the
    /// role/version/endpoint fields carried in the `OcppSpec`.
    async fn ut_edit_confirm_carries_dialog_extra_headers_onto_device() {
        let mut v = client_view::<V1_6>(OcppVersion::V1_6);
        let edited = v.spec.clone(); // same role/version: in-place reconfigure, not a replacement
        let headers = vec![ferrowl_ocpp::HeaderDef::new("X-Tenant", "acme-1").unwrap()];
        v.deferred.setup = Some((edited, String::new(), headers.clone()));
        wait_until_async(
            "lifecycle settles",
            std::time::Duration::from_millis(5),
            std::time::Duration::from_secs(10),
            async || {
                v.refresh_impl().await;
                (!v.lifecycle_pending()).then_some(())
            },
        )
        .await;
        assert!(
            v.take_replacement().is_none(),
            "same role/version must reconfigure in place, not replace the view"
        );
        assert_eq!(v.device.extra_headers, headers);
    }

    #[tokio::test]
    /// OC-R-086 — switching a client's OCPP version keeps its Lua scripts and warns that they may
    /// call actions the new version lacks.
    async fn version_switch_keeps_scripts_and_warns() {
        let mut v = client_view::<V1_6>(OcppVersion::V1_6);
        v.device.scripts = vec![crate::config::script::ScriptDef {
            trigger: None,
            name: "sim".into(),
            code: "-- noop".into(),
            enabled: true,
        }];
        let mut edited = v.spec.clone();
        edited.version = OcppVersion::V2_0_1;
        v.deferred.setup = Some((edited, String::new(), Vec::new()));
        wait_until_async(
            "lifecycle settles",
            std::time::Duration::from_millis(5),
            std::time::Duration::from_secs(10),
            async || {
                v.refresh_impl().await;
                (!v.lifecycle_pending()).then_some(())
            },
        )
        .await;

        let replacement = v
            .take_replacement()
            .expect("version switch replaces the view");
        let Some(ScriptList::Ocpp(scripts)) = replacement.script_list() else {
            panic!("client keeps its scripts");
        };
        assert!(
            scripts.iter().any(|s| s.name == "sim"),
            "the Lua scripts must be carried into the new-version view"
        );

        let warned = v
            .log
            .write()
            .await
            .peek_n(crate::app::LOG_SIZE)
            .iter()
            .any(|(_, _, line)| line.contains("may call actions the new version lacks"));
        assert!(
            warned,
            "the version switch must warn about version-specific actions"
        );
    }

    #[tokio::test]
    /// OC-R-048, OC-R-105 — `start`/`restart` does not fail synchronously against an
    /// unreachable CSMS: the dial happens inside the retried task, so the view reports
    /// "Reconnecting" at Info level even against a dead endpoint. OC-R-102's Error-level
    /// reporting path is reached only by a genuine `stop`/`start` failure, such as the CSMS's
    /// synchronous OC-R-040 TLS-misconfiguration check, which the CS role's `start` never hits.
    async fn ut_restart_against_unreachable_csms_still_succeeds() {
        let mut v = client_view::<V2_0_1>(OcppVersion::V2_0_1);
        // The dial retries inside the spawned task rather than during start(), so start()
        // itself succeeds even against a closed port.
        v.spec.port = 1;
        let result = v.handle_command_impl("restart").await;
        match result {
            crate::module::view::CommandResult::Handled(Some((level, msg))) => {
                assert!(matches!(level, crate::app::Level::Info), "{msg}");
                assert!(msg.contains("Reconnecting"), "{msg}");
            }
            _ => panic!("restart should be handled with a log line"),
        }
    }

    #[tokio::test]
    /// ocpp/api-contract CS command table — `:write-device [path]` is the long spelling of
    /// `:wd` and saves the device config the same way.
    async fn write_device_alias_saves_like_wd() {
        use crate::module::view::CommandResult;
        let mut v = client_view::<V1_6>(OcppVersion::V1_6);
        let dir = reserve_temp_dir("ferrowl_ocpp_client_view");
        let path = dir.join("device.toml");
        let p = path.to_str().expect("temp path is valid UTF-8").to_string();
        let CommandResult::Handled(Some((_, msg))) =
            v.handle_command_impl(&format!("write-device {p}")).await
        else {
            panic!(":write-device must be handled with a message");
        };
        assert!(msg.contains("Saved device config"), "unexpected: {msg}");
        assert!(path.exists());
    }

    #[test]
    /// OC-E-102 — the operator's charging state edit on an EVSE with several connectors writes the first connector.
    fn ut_shared_evse_edit_targets_first_connector() {
        use crate::module::ocpp::client::v2_0_1::state::{ChargingState, CsState};
        let mut s = CsState::default();
        s.connectors.clear();
        assert!(s.add_connector(1, 1));
        assert!(s.add_connector(1, 2));
        let scope = Scope::evse(1, Some(2));
        let kind = V2_0_1::edit_kind(&s, scope, false, EditField::ChargingState)
            .expect("charging state is editable");
        let overlay = EditOverlay {
            field: EditField::ChargingState,
            scope,
            kind,
        };
        V2_0_1::apply_edit(&mut s, &overlay, ResolvedEdit::Choice("Charging".into()));
        assert_eq!(s.connectors[0].charging_state, ChargingState::Charging);
        assert_eq!(s.connectors[1].charging_state, ChargingState::Idle);
    }

    #[test]
    /// A prefill touches `TransactionEvent` only and keeps an undecodable payload as it is.
    fn ut_prefill_leaves_other_actions() {
        let s = crate::module::ocpp::client::v2_0_1::state::CsState::default();
        let sc = Scope::evse(1, None);
        let hb = serde_json::json!({});
        assert_eq!(
            V2_0_1::prefill_from_state(&s, "Heartbeat", sc, hb.clone()),
            hb
        );
        let bad = serde_json::json!({"x": 1});
        assert_eq!(
            V2_0_1::prefill_from_state(&s, "TransactionEvent", sc, bad.clone()),
            bad
        );
    }

    #[test]
    /// OC-R-198, OC-R-200, OC-R-201 — the operator sets the charging state through the edit dialog. It changes neither status nor metering and queues no send.
    fn ut_operator_sets_charging_state_without_sending() {
        use ferrowl_ui::widgets::GetValue;
        let mut v = client_view::<V2_0_1>(OcppVersion::V2_0_1);
        let before = with_state(&v.state, |s| {
            let c = s.connector(1).expect("connector 1");
            (c.status.clone(), c.voltage, c.power, c.soc, c.total_energy)
        });
        let kind = with_state(&v.state, |s| {
            V2_0_1::edit_kind(s, Scope::evse(1, None), false, EditField::ChargingState)
                .expect("charging state is editable")
        });
        v.overlay = ClientOverlay::Edit(Box::new(EditOverlay {
            field: EditField::ChargingState,
            scope: Scope::evse(1, None),
            kind,
        }));
        for _ in 0..5 {
            let ClientOverlay::Edit(e) = &v.overlay else {
                panic!("edit overlay open");
            };
            let EditKind::Choice(sel) = &e.kind else {
                panic!("choice kind");
            };
            if sel.state.get_value() == "SuspendedEV" {
                break;
            }
            ModuleView::handle_events(&mut v, KeyModifiers::NONE, KeyCode::Up);
        }
        ModuleView::handle_events(&mut v, KeyModifiers::NONE, KeyCode::Enter);
        assert!(!v.overlay.is_active(), "Enter closes the edit overlay");
        with_state(&v.state, |s| {
            let c = s.connector(1).expect("connector 1");
            assert_eq!(
                c.charging_state,
                crate::module::ocpp::client::v2_0_1::state::ChargingState::SuspendedEV
            );
            assert_eq!(
                before,
                (c.status.clone(), c.voltage, c.power, c.soc, c.total_energy)
            );
        });
        assert!(v.deferred.send.is_none(), "no message is queued");
    }

    #[tokio::test]
    /// OC-R-202 — `:wd` never stores a 2.x connector's charging state, a reloaded view starts at `Idle`.
    async fn ut_write_device_omits_charging_state() {
        use crate::convert::{Converter, FileType};
        use crate::module::view::CommandResult;
        use ferrowl_lua::module::ValueType;

        let mut v = client_view::<V2_0_1>(OcppVersion::V2_0_1);
        with_state_mut(&v.state, |s| {
            s.conn_set(1, "Charging State", ValueType::String("Charging".into()));
        });

        let dir = reserve_temp_dir("ferrowl_ocpp_client_view");
        let path = dir.join("device.toml");
        let p = path.to_str().expect("temp path is valid UTF-8").to_string();
        let CommandResult::Handled(Some(_)) = v.handle_command_impl(&format!("wd {p}")).await
        else {
            panic!(":wd must be handled with a message");
        };

        let text = std::fs::read_to_string(&path).expect("read written device config");
        assert!(!text.contains("Charging State") && !text.contains("charging_state"));
        let device: OcppDeviceConfig =
            Converter::load(&p, FileType::Toml).expect("reload saved device config");
        let reloaded = ClientView::<V2_0_1>::new(v.spec.clone(), p.clone(), device);
        with_state(&reloaded.state, |s| {
            assert!(matches!(
                s.conn_get(1, "Charging State"),
                Some(ValueType::String(v)) if v == "Idle"
            ));
        });
    }

    #[tokio::test]
    /// OC-R-103, OC-R-140 — `:wd` persists CS boot identity, and reloading the written device config seeds
    /// it back into a fresh view instead of the built-in defaults.
    async fn ut_write_device_persists_and_reloads_boot_identity() {
        use crate::convert::{Converter, FileType};
        use crate::module::view::CommandResult;
        use ferrowl_lua::module::ValueType;

        let mut v = client_view::<V1_6>(OcppVersion::V1_6);
        with_state_mut(&v.state, |s| {
            s.cs_set("Vendor", ValueType::String("Acme".into()));
            s.cs_set("Model", ValueType::String("Acme-EVSE".into()));
        });

        let dir = reserve_temp_dir("ferrowl_ocpp_client_view");
        let path = dir.join("device.toml");
        let p = path.to_str().expect("temp path is valid UTF-8").to_string();
        let CommandResult::Handled(Some(_)) = v.handle_command_impl(&format!("wd {p}")).await
        else {
            panic!(":wd must be handled with a message");
        };

        let device: OcppDeviceConfig =
            Converter::load(&p, FileType::Toml).expect("reload saved device config");
        assert_eq!(device.vendor.as_deref(), Some("Acme"));
        assert_eq!(device.model.as_deref(), Some("Acme-EVSE"));

        let reloaded = ClientView::<V1_6>::new(v.spec.clone(), p.clone(), device);
        with_state(&reloaded.state, |s| {
            assert!(matches!(s.cs_get("Vendor"), Some(ValueType::String(v)) if v == "Acme"));
            assert!(matches!(s.cs_get("Model"), Some(ValueType::String(v)) if v == "Acme-EVSE"));
        });
    }

    #[tokio::test]
    /// OC-R-104, OC-R-141 — `:wd` persists the 1.6-only meter/modem identity fields, and reloading the
    /// written device config seeds them back into a fresh view.
    async fn ut_write_device_persists_and_reloads_meter_identity() {
        use crate::convert::{Converter, FileType};
        use crate::module::view::CommandResult;
        use ferrowl_lua::module::ValueType;

        let mut v = client_view::<V1_6>(OcppVersion::V1_6);
        with_state_mut(&v.state, |s| {
            s.cs_set("ICCID", ValueType::String("8912".into()));
            s.cs_set("IMSI", ValueType::String("2901".into()));
            s.cs_set("Meter Serial Number", ValueType::String("MTR-1".into()));
            s.cs_set("Meter Type", ValueType::String("MT-X".into()));
        });

        let dir = reserve_temp_dir("ferrowl_ocpp_client_view");
        let path = dir.join("device.toml");
        let p = path.to_str().expect("temp path is valid UTF-8").to_string();
        let CommandResult::Handled(Some(_)) = v.handle_command_impl(&format!("wd {p}")).await
        else {
            panic!(":wd must be handled with a message");
        };

        let device: OcppDeviceConfig =
            Converter::load(&p, FileType::Toml).expect("reload saved device config");
        assert_eq!(device.iccid.as_deref(), Some("8912"));
        assert_eq!(device.imsi.as_deref(), Some("2901"));
        assert_eq!(device.meter_serial_number.as_deref(), Some("MTR-1"));
        assert_eq!(device.meter_type.as_deref(), Some("MT-X"));

        let reloaded = ClientView::<V1_6>::new(v.spec.clone(), p.clone(), device);
        with_state(&reloaded.state, |s| {
            assert!(matches!(s.cs_get("ICCID"), Some(ValueType::String(v)) if v == "8912"));
            assert!(matches!(s.cs_get("IMSI"), Some(ValueType::String(v)) if v == "2901"));
            assert!(
                matches!(s.cs_get("Meter Serial Number"), Some(ValueType::String(v)) if v == "MTR-1")
            );
            assert!(matches!(s.cs_get("Meter Type"), Some(ValueType::String(v)) if v == "MT-X"));
        });
    }

    /// UI-R-366, UI-R-367 — the client clone confirms into a tab with the source's endpoint.
    #[tokio::test]
    async fn ut_clone_setup_round_trips_client() {
        let spec = OcppSpec {
            name: "cs".into(),
            version: OcppVersion::V1_6,
            role: OcppRole::Client,
            protocol: OcppProtocol::Ws,
            ip: "10.0.0.7".into(),
            port: 9100,
            path: "/ocpp/cp7".into(),
            timeout_ms: None,
            reconnect: None,
            auto_boot: None,
            security: Default::default(),
        };
        let view = ClientView::<V1_6>::new(spec, String::new(), OcppDeviceConfig::default());
        let base = std::path::Path::new(".");
        let (name, factory) = view.clone_setup("cs-2").confirm().unwrap();
        assert_eq!(name, "cs-2");
        let mut expected = view.session_spec(base).unwrap();
        expected["name"] = "cs-2".into();
        assert_eq!(factory().session_spec(base).unwrap(), expected);
    }
}
