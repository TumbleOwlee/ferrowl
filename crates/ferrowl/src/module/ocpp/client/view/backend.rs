//! Simulation + backend glue: the Lua sim lifecycle, the per-tick `refresh` (deferred send/setup,
//! Lua-queued actions, auto-Heartbeat/MeterValues, message log sync), `:` command execution, and
//! payload send/dispatch.

use std::time::Instant;

use crate::app::Level;
use crate::module::ocpp::client::backend::{
    DEFAULT_HEARTBEAT_SECS, TICKS_PER_SEC, take_boot_answer,
};
use crate::module::ocpp::client::lua_sim::{
    ClientFields, merge_overrides, run_client_script_once, run_client_sim,
};
use crate::module::ocpp::client::registration::RegistrationStatus;
use crate::module::ocpp::config::device::{ConfigKeyDef, OcppDeviceConfig};
use crate::module::ocpp::config::session::OcppRole;
use crate::module::ocpp::lock::{HasState, with_state, with_state_mut};
use crate::module::ocpp::replace::{MergedCommand, build_replacement};
use crate::module::ocpp::scope::Scope;
use crate::module::view::{CommandFuture, CommandResult, RefreshFuture, parse_command};

use super::{
    ClientState, ClientVersion, ClientView, OCPP_CLIENT_COMMAND_SPECS, OcppClientCmd,
    PendingLifecycle, SetupFollowUp, config_rows, conn_rows, msg_row, nv_rows,
};

/// Read a CS-level string field (boot identity) by its `ClientFields` name, for persisting on
/// `:wd` (OC-R-103). `None` if the field is missing or not a string.
fn cs_string_field<S: ClientFields>(s: &S, name: &str) -> Option<String> {
    match s.cs_get(name) {
        Some(ferrowl_lua::module::ValueType::String(v)) => Some(v),
        _ => None,
    }
}

fn automatic_boot_failed<S: ClientState>(
    state: &std::sync::Arc<parking_lot::RwLock<S>>,
    connection: Option<u64>,
) {
    if let Some(connection) = connection {
        with_state_mut(state, |s| {
            s.registration_mut().boot_failed(connection, Instant::now());
        });
    }
}

impl<V: ClientVersion> ClientView<V> {
    /// The setup dialog `:edit` opens, prefilled from this view's spec and device.
    pub(super) fn edit_dialog(&self) -> crate::module::ocpp::setup_dialog::OcppSetupDialog {
        crate::module::ocpp::setup_dialog::OcppSetupDialog::edit(
            &self.spec,
            &self.device_path,
            &self.device.extra_headers,
        )
    }

    pub(super) fn start_sim(&mut self) {
        self.stop_sim();
        self.runtime.handle = run_client_sim(
            self.state.clone(),
            self.runtime.action_queue.clone(),
            self.enabled_scripts(),
            self.device.script_interval_duration(),
            self.script_log.clone(),
            self.runtime.status.clone(),
        );
    }

    fn stop_sim(&mut self) {
        if let Some(mut sim) = self.runtime.handle.take() {
            sim.stop();
        }
    }

    /// Execute one script once against this station's state, outside the sim (SC-R-035). The sim
    /// thread is left alone, and the script runs whether or not it is enabled.
    pub(super) fn run_script_once(&mut self, name: String, code: String) {
        run_client_script_once(
            self.state.clone(),
            self.runtime.action_queue.clone(),
            name,
            code,
            self.script_log.clone(),
            self.runtime.status.clone(),
        );
    }

    /// Drain and send one Lua-enqueued action. The transaction shortcuts map to a TransactionEvent
    /// for the action's connector; state-driven and other actions build their payload then merge.
    /// A refused action is not sent and its reason is logged.
    async fn dispatch_lua_action(
        &mut self,
        scope: Scope,
        name: &str,
        overrides: serde_json::Value,
    ) {
        match self.lua_action_payload(scope, name, overrides) {
            Ok(Some((send_name, payload))) => {
                self.send_payload(&send_name, payload, scope, false).await;
            }
            Ok(None) => {}
            Err(reason) => {
                self.log
                    .write()
                    .await
                    .write(Level::Error, &format!("{name} {reason}"));
            }
        }
    }

    /// The action name and payload a Lua-enqueued action sends, or `Ok(None)` when there is
    /// nothing to send (a stop without an active transaction). The error says why a
    /// `TransactionEvent` is refused.
    fn lua_action_payload(
        &mut self,
        scope: Scope,
        name: &str,
        overrides: serde_json::Value,
    ) -> Result<Option<(String, serde_json::Value)>, String> {
        let (send_name, mut payload) = match name {
            "TransactionEvent" if V::has_tx_shortcuts() => {
                let payload =
                    self.with_state_mut(|s| V::script_transaction_event(s, scope, overrides))?;
                return Ok(Some((name.to_string(), payload)));
            }
            "StartTransaction" if V::has_tx_shortcuts() => {
                ("TransactionEvent".to_string(), self.start_event(scope))
            }
            "StopTransaction" if V::has_tx_shortcuts() => {
                let Some(payload) = self.stop_event(scope) else {
                    return Ok(None);
                };
                ("TransactionEvent".to_string(), payload)
            }
            n if V::state_driven().contains(&n) => (name.to_string(), self.state_payload(n, scope)),
            _ => {
                let template = V::default_action(name)
                    .and_then(|a| V::encode_action(&a).ok())
                    .unwrap_or_else(|| serde_json::json!({}));
                (name.to_string(), template)
            }
        };
        merge_overrides(&mut payload, overrides);
        Ok(Some((send_name, payload)))
    }

    fn make_handler(&self) -> V::Handler {
        let auto_boot = self.spec.auto_boot.unwrap_or(true);
        self.with_state_mut(|s| s.registration_mut().set_auto_boot(auto_boot));
        V::handler(
            self.backend.online_handle(),
            self.backend.messages_handle(),
            self.state.clone(),
            self.backend.sender(),
        )
    }

    /// UI-R-350 — signal the stop an applied configuration edit needs and defer `follow_up` to the
    /// settle block, following the same overwrite/nothing-was-running rules as `:stop`/`:restart`
    /// (`OcppClientCmd::Stop`). Returns `true` if the follow-up was deferred (caller must not fall
    /// through to code that assumes it already ran), `false` if it ran inline because nothing was
    /// running.
    async fn apply_setup_follow_up(&mut self, follow_up: SetupFollowUp) -> bool {
        if self.pending_lifecycle.is_some() {
            self.pending_lifecycle = Some(PendingLifecycle::ApplySetup {
                follow_up: Box::new(follow_up),
                then: None,
            });
            return true;
        }
        match self.backend.request_stop().await {
            Ok(()) => {
                self.pending_lifecycle = Some(PendingLifecycle::ApplySetup {
                    follow_up: Box::new(follow_up),
                    then: None,
                });
                true
            }
            // Nothing was running: no in-flight task for `poll_stop()` to ever resolve, so the
            // follow-up runs inline right here.
            Err(_) => {
                match follow_up {
                    SetupFollowUp::Replace {
                        role,
                        spec,
                        path,
                        device,
                    } => {
                        self.deferred.replacement =
                            Some(build_replacement(role, *spec, path, *device, None, None).await);
                    }
                    SetupFollowUp::InPlace {
                        spec,
                        path,
                        device,
                        was_online,
                    } => {
                        self.spec = *spec;
                        self.device = *device;
                        self.device_path = path;
                        self.log
                            .write()
                            .await
                            .write(Level::Info, "Settings updated");
                        if was_online {
                            let handler = self.make_handler();
                            if let Err(e) = self
                                .backend
                                .start(&self.spec, &self.device, &self.log, handler)
                                .await
                            {
                                self.log.write().await.write(
                                    Level::Error,
                                    &format!("Restart after settings update failed: {e}"),
                                );
                            }
                        }
                    }
                }
                false
            }
        }
    }

    /// Write the device config (reconciled with the live spec, scripts + connectors preserved).
    fn save_device_to(&self, path: &str) -> CommandResult {
        use crate::convert::{Converter, FileType};
        let Some(ty) = FileType::from_path(path) else {
            return CommandResult::Handled(Some((
                Level::Warning,
                format!("unknown format for '{path}' (use .toml or .json)"),
            )));
        };
        let mut device = OcppDeviceConfig::from_spec(&self.spec, self.device.scripts.clone());
        device.version = Some(crate::config::VERSION.to_string());
        device.connectors = self.with_state(|s| {
            (0..s.connector_count())
                .map(|i| V::connector_ref(s, i))
                .collect()
        });
        // Persist the client's config keys (server config is transient, never written).
        device.config = self.with_state(|s| {
            s.config()
                .iter()
                .map(|c| ConfigKeyDef {
                    key: c.key.clone(),
                    value: c.value.clone(),
                    readonly: c.readonly,
                })
                .collect()
        });
        // Persist CS boot identity (OC-R-103).
        device.model = self.with_state(|s| cs_string_field(s, "Model"));
        device.vendor = self.with_state(|s| cs_string_field(s, "Vendor"));
        device.firmware_version = self.with_state(|s| cs_string_field(s, "Firmware Version"));
        device.serial_number = self.with_state(|s| cs_string_field(s, "Serial Number"));
        // Persist the 1.6-only meter/modem identity fields (OC-R-104); a no-op on 2.0.1/2.1.
        device.iccid = self.with_state(|s| cs_string_field(s, "ICCID"));
        device.imsi = self.with_state(|s| cs_string_field(s, "IMSI"));
        device.meter_serial_number = self.with_state(|s| cs_string_field(s, "Meter Serial Number"));
        device.meter_type = self.with_state(|s| cs_string_field(s, "Meter Type"));
        let base = ferrowl_util::path::base_dir_of(path);
        device.security.tls.server.relativize_paths(&base);
        device.security.tls.client.relativize_paths(&base);
        match Converter::save(&device, path, ty) {
            Ok(()) => CommandResult::Handled(Some((
                Level::Info,
                format!("Saved device config to {path}"),
            ))),
            Err(e) => CommandResult::Handled(Some((Level::Error, format!("Save failed: {e:?}")))),
        }
    }

    pub(super) fn set_compact(&mut self, compact: bool) {
        self.compact = compact;
        let margin = ratatui::layout::Margin {
            vertical: if compact { 0 } else { 1 },
            horizontal: 0,
        };
        // The connector table stays compact (no vertical margin) to save space.
        self.state_table.widget.set_row_margin(margin);
        self.config_table.widget.set_row_margin(margin);
        self.msg_table.widget.set_row_margin(margin);
    }

    pub(super) fn start_event(&mut self, scope: Scope) -> serde_json::Value {
        let payload = self.with_state_mut(|s| V::start_event(s, scope));
        // 2.0.1 resets the meter tick eagerly on a started transaction.
        if V::has_tx_shortcuts() {
            self.runtime.meter_tick = 0;
        }
        payload
    }

    pub(super) fn stop_event(&mut self, scope: Scope) -> Option<serde_json::Value> {
        self.with_state_mut(|s| V::stop_event(s, scope))
    }

    pub(super) fn state_payload(&self, name: &str, scope: Scope) -> serde_json::Value {
        self.with_state(|s| V::state_payload(s, name, scope))
    }

    /// Decode + send a (name, payload) at `scope` without blocking the UI loop. The Call is queued
    /// before the function returns and a spawned task waits for the answer. A transaction start
    /// mints its id eagerly (carried in the payload, 2.0.1); confirm or roll it back on the response
    /// so auto-MeterValues only fire once the start is acknowledged.
    async fn send_payload(
        &mut self,
        name: &str,
        payload: serde_json::Value,
        scope: Scope,
        automatic_boot: bool,
    ) {
        let sender = self.backend.sender();
        let state = self.state.clone();
        let log = self.log.clone();
        let name = name.to_string();
        let boot_connection = (name == "BootNotification")
            .then(|| self.with_state(|s| s.registration().connection()));
        let started_tx = (name == "TransactionEvent"
            && payload.get("eventType").and_then(|v| v.as_str()) == Some("Started"))
        .then(|| {
            payload
                .pointer("/transactionInfo/transactionId")
                .and_then(|v| v.as_str())
                .map(String::from)
        })
        .flatten();
        // OC-R-122: a transaction-start message (1.6's `StartTransaction`, or 2.x's
        // `TransactionEvent(Started)`) is followed by a coupled `StatusNotification` once the
        // start is acknowledged.
        let is_tx_start = name == "StartTransaction" || started_tx.is_some();
        // OC-R-215, OC-E-106: a stop is followed by the status whether or not the CSMS accepts it.
        let is_tx_end = name == "StopTransaction"
            || (name == "TransactionEvent"
                && payload.get("eventType").and_then(|v| v.as_str()) == Some("Ended"));
        let action = match V::decode_call(&name, payload) {
            Ok(action) => action,
            Err(e) => {
                if automatic_boot {
                    automatic_boot_failed(&state, boot_connection);
                }
                log.write()
                    .await
                    .write(Level::Error, &format!("{name} invalid payload: {e}"));
                return;
            }
        };
        let answer = sender.clone().enqueue(action, scope).await;
        tokio::spawn(async move {
            match answer.await {
                Ok(response) => {
                    with_state_mut(&state, |s| {
                        V::apply_post_send(s, &name, scope, started_tx.as_deref(), &response);
                    });
                    if let Some(connection) = boot_connection {
                        let known =
                            take_boot_answer(sender.clone(), &state, connection, &response).await;
                        if !known && automatic_boot {
                            automatic_boot_failed(&state, boot_connection);
                        }
                    }
                    if is_tx_start || is_tx_end {
                        let _ = crate::module::ocpp::client::backend::send_status_notification(
                            sender, &state, scope,
                        )
                        .await;
                    }
                }
                Err(e) => {
                    with_state_mut(&state, |s| {
                        V::rollback_tx(s, scope, started_tx.as_deref());
                    });
                    if automatic_boot {
                        automatic_boot_failed(&state, boot_connection);
                    }
                    log.write()
                        .await
                        .write(Level::Error, &format!("{name} failed: {e}"));
                    if is_tx_end {
                        let _ = crate::module::ocpp::client::backend::send_status_notification(
                            sender, &state, scope,
                        )
                        .await;
                    }
                }
            }
        });
    }

    fn discard_charging_profiles(&self) {
        self.with_state_mut(ClientState::discard_charging_profiles);
    }

    pub(super) fn refresh_impl<'a>(&'a mut self) -> RefreshFuture<'a> {
        Box::pin(async move {
            // UI-R-314/UI-R-315/UI-R-350 — a deferred stop-bearing lifecycle command or applied
            // configuration edit only signalled `request_stop()`; drain its outcome (and run any
            // follow-up) once the task actually ends.
            if self.pending_lifecycle.is_some()
                && let Some(stop_result) = self.backend.poll_stop().await
            {
                match self.pending_lifecycle.take() {
                    Some(PendingLifecycle::Stop) => {
                        self.discard_charging_profiles();
                        let (level, msg) = match stop_result {
                            Ok(()) => (Level::Info, "Disconnected".to_string()),
                            // OC-R-102 — a stop failure logs at Error.
                            Err(e) => (Level::Error, format!("Disconnect failed: {e}")),
                        };
                        self.log.write().await.write(level, &msg);
                        self.last_stop_outcome = Some(match level {
                            Level::Error => crate::module::view::StopOutcome::Failed(msg),
                            _ => crate::module::view::StopOutcome::Clean,
                        });
                    }
                    Some(PendingLifecycle::Restart) => {
                        if let Err(e) = stop_result {
                            self.log
                                .write()
                                .await
                                .write(Level::Error, &format!("Reconnect: stop failed: {e}"));
                        }
                        self.discard_charging_profiles();
                        let handler = self.make_handler();
                        let (level, msg) = match self
                            .backend
                            .start(&self.spec, &self.device, &self.log, handler)
                            .await
                        {
                            Ok(()) => (Level::Info, "Reconnecting".to_string()),
                            Err(e) => (Level::Error, format!("Reconnect failed: {e}")),
                        };
                        self.log.write().await.write(level, &msg);
                    }
                    Some(PendingLifecycle::ApplySetup { follow_up, then }) => {
                        let stop_error = stop_result.as_ref().err().map(ToString::to_string);
                        // OC-R-102 — a stop failure logs at Error, same as the sibling `Stop` and
                        // `Restart` arms above; `Client<V>::join` has no path back to `Err` in the
                        // current fixtures, so this arm is untested there too.
                        if let Err(e) = stop_result {
                            self.log
                                .write()
                                .await
                                .write(Level::Error, &format!("Settings update: stop failed: {e}"));
                        }
                        match *follow_up {
                            SetupFollowUp::Replace {
                                role,
                                spec,
                                path,
                                device,
                            } => {
                                self.deferred.replacement = Some(
                                    build_replacement(role, *spec, path, *device, then, stop_error)
                                        .await,
                                );
                            }
                            SetupFollowUp::InPlace {
                                spec,
                                path,
                                device,
                                was_online,
                            } => {
                                self.spec = *spec;
                                self.device = *device;
                                self.device_path = path;
                                self.log
                                    .write()
                                    .await
                                    .write(Level::Info, "Settings updated");
                                match then {
                                    None => {
                                        if was_online {
                                            let handler = self.make_handler();
                                            if let Err(e) = self
                                                .backend
                                                .start(&self.spec, &self.device, &self.log, handler)
                                                .await
                                            {
                                                self.log.write().await.write(
                                                    Level::Error,
                                                    &format!(
                                                        "Restart after settings update failed: {e}"
                                                    ),
                                                );
                                            }
                                        }
                                    }
                                    Some(MergedCommand::Stop) => {
                                        self.discard_charging_profiles();
                                        let (level, msg) = match stop_error {
                                            None => (Level::Info, "Disconnected".to_string()),
                                            Some(e) => {
                                                (Level::Error, format!("Disconnect failed: {e}"))
                                            }
                                        };
                                        self.log.write().await.write(level, &msg);
                                        self.last_stop_outcome = Some(match level {
                                            Level::Error => {
                                                crate::module::view::StopOutcome::Failed(msg)
                                            }
                                            _ => crate::module::view::StopOutcome::Clean,
                                        });
                                    }
                                    Some(cmd @ (MergedCommand::Start | MergedCommand::Restart)) => {
                                        if matches!(cmd, MergedCommand::Restart) {
                                            self.discard_charging_profiles();
                                        }
                                        let handler = self.make_handler();
                                        let (level, msg) = match (
                                            self.backend
                                                .start(&self.spec, &self.device, &self.log, handler)
                                                .await,
                                            cmd,
                                        ) {
                                            (Ok(()), MergedCommand::Start) => (
                                                Level::Info,
                                                format!("Connecting to {}", self.spec.url()),
                                            ),
                                            (Ok(()), _) => {
                                                (Level::Info, "Reconnecting".to_string())
                                            }
                                            (Err(e), MergedCommand::Start) => {
                                                (Level::Error, format!("Connect failed: {e}"))
                                            }
                                            (Err(e), _) => {
                                                (Level::Error, format!("Reconnect failed: {e}"))
                                            }
                                        };
                                        self.log.write().await.write(level, &msg);
                                    }
                                }
                            }
                        }
                    }
                    None => unreachable!("outer condition checked pending_lifecycle.is_some()"),
                }
            }

            self.runtime
                .status
                .publish(self.backend.connection_status());

            if let Some((spec, path, extra_headers)) = self.deferred.setup.take() {
                let mut device = OcppDeviceConfig::from_spec(&spec, self.device.scripts.clone());
                device.log_file = self.device.log_file.clone();
                device.connectors = self.device.connectors.clone();
                device.config = self.device.config.clone();
                device.model = self.device.model.clone();
                device.vendor = self.device.vendor.clone();
                device.firmware_version = self.device.firmware_version.clone();
                device.serial_number = self.device.serial_number.clone();
                device.iccid = self.device.iccid.clone();
                device.imsi = self.device.imsi.clone();
                device.meter_serial_number = self.device.meter_serial_number.clone();
                device.meter_type = self.device.meter_type.clone();
                // Not carried forward from `self.device` like the fields above: the setup
                // dialog's headers table is authoritative for a confirmed edit, unlike device
                // metadata the dialog never exposes.
                device.extra_headers = extra_headers;
                if spec.role == OcppRole::Server {
                    self.apply_setup_follow_up(SetupFollowUp::Replace {
                        role: OcppRole::Server,
                        spec: Box::new(spec),
                        path,
                        device: Box::new(device),
                    })
                    .await;
                    return;
                }
                if spec.version != self.spec.version {
                    if !device.scripts.is_empty() {
                        self.log.write().await.write(
                            Level::Warning,
                            "Version switched: scripts kept but may call actions the new version lacks",
                        );
                    }
                    self.apply_setup_follow_up(SetupFollowUp::Replace {
                        role: OcppRole::Client,
                        spec: Box::new(spec),
                        path,
                        device: Box::new(device),
                    })
                    .await;
                    return;
                } else {
                    let was_online = self.backend.is_online();
                    let follow_up = SetupFollowUp::InPlace {
                        spec: Box::new(spec),
                        path,
                        device: Box::new(device),
                        was_online,
                    };
                    if self.apply_setup_follow_up(follow_up).await {
                        return;
                    }
                }
            }

            if let Some((name, payload, scope)) = self.deferred.send.take() {
                self.send_payload(&name, payload, scope, false).await;
            }

            // Drain Lua-enqueued actions (each with its scope) and send them.
            let queued: Vec<(Scope, String, serde_json::Value)> =
                self.runtime.action_queue.lock().drain(..).collect();
            for (scope, name, overrides) in queued {
                self.dispatch_lua_action(scope, &name, overrides).await;
            }

            let online = self.backend.is_online();
            if self.runtime.was_online && !online {
                self.log
                    .write()
                    .await
                    .write(Level::Warning, "Connection lost — auto-transmit halted");
                self.runtime.heartbeat_tick = 0;
            }
            self.runtime.was_online = online;

            let auto_boot = self.spec.auto_boot.unwrap_or(true);
            if online
                && auto_boot
                && self.with_state_mut(|s| s.registration_mut().take_due_boot(Instant::now()))
            {
                let payload = self.state_payload("BootNotification", Scope::CS);
                self.send_payload("BootNotification", payload, Scope::CS, true)
                    .await;
            }

            // With the automatic boot on, no Heartbeat or MeterValues goes out by itself before
            // `Accepted` (OC-R-220).
            let gate_open = online
                && (!auto_boot
                    || self.with_state(|s| s.registration().status())
                        == Some(RegistrationStatus::Accepted));

            // Auto-Heartbeat (CS-level) at the BootNotification-supplied cadence while connected.
            if gate_open {
                let interval_secs = self
                    .with_state(|s| s.registration().heartbeat_secs())
                    .unwrap_or(DEFAULT_HEARTBEAT_SECS)
                    .max(1);
                self.runtime.heartbeat_tick = self.runtime.heartbeat_tick.wrapping_add(1);
                if self.runtime.heartbeat_tick >= interval_secs as u32 * TICKS_PER_SEC {
                    self.runtime.heartbeat_tick = 0;
                    self.send_payload("Heartbeat", serde_json::json!({}), Scope::CS, false)
                        .await;
                }
            } else {
                self.runtime.heartbeat_tick = 0;
            }

            // Auto-MeterValues per connector with a live transaction (~every 5s).
            let active: Vec<Scope> = with_state(&self.state, |s| V::active_meter_scopes(s));
            with_state(&self.state, |s| {
                V::track_meter_reset(
                    s,
                    &mut self.runtime.tx_was_active,
                    &mut self.runtime.meter_tick,
                );
            });
            if !active.is_empty() && gate_open {
                self.runtime.meter_tick = self.runtime.meter_tick.wrapping_add(1);
                if self.runtime.meter_tick.is_multiple_of(50) {
                    for scope in active {
                        let payload = self.state_payload("MeterValues", scope);
                        self.send_payload("MeterValues", payload, scope, false)
                            .await;
                    }
                }
            }

            if self.runtime.applied_log_file != self.device.log_file {
                let name = self.spec.name.clone();
                self.log
                    .write()
                    .await
                    .set_log_file(self.device.log_file.as_deref(), &name);
                self.runtime
                    .applied_log_file
                    .clone_from(&self.device.log_file);
            }

            // Refresh tables. Messages are teed to the persistent log (all scopes) then filtered to
            // the selected entry for display.
            self.messages = self.backend.messages_snapshot().await;
            let mut max_seq = self.runtime.logged_seq;
            let new_lines: Vec<String> = self
                .messages
                .iter()
                .filter(|m| m.seq > self.runtime.logged_seq)
                .map(|m| {
                    max_seq = max_seq.max(m.seq);
                    m.log_line()
                })
                .collect();
            if !new_lines.is_empty() {
                let mut log = self.log.write().await;
                for line in new_lines {
                    log.write(Level::Info, &line);
                }
                self.runtime.logged_seq = max_seq;
            }

            let scope = self.selected_scope();
            self.visible_messages = self
                .messages
                .iter()
                .filter(|m| m.scope == scope)
                .cloned()
                .collect();
            let rows: Vec<_> = self.visible_messages.iter().map(msg_row).collect();
            let at_bottom = super::render::msg_log_at_bottom(&self.msg_table.state);
            self.msg_table.state.set_values(rows);
            // Tail the log to the newest message so incoming traffic shows instantly, but never
            // while the user is reading it (Messages scrolled up) or scrolling the payload pane
            // (whose content is driven by the selected message row).
            let follow = match self.focus {
                super::ClientViewFocus::Code => false,
                super::ClientViewFocus::MsgTable => at_bottom,
                _ => true,
            };
            if follow {
                self.msg_table.state.move_to_bottom();
            }

            let cp = self.spec.name.clone();
            let (conn_rows, state_rows, config_rows) = self.with_state(|s| {
                let state_rows = match V::connector_index_for_state(s, scope) {
                    Some(i) => nv_rows(s.conn_state_rows(i)),
                    None => nv_rows(s.cs_state_rows()),
                };
                (conn_rows::<V>(&cp, s), state_rows, config_rows(s))
            });
            self.conn_table.state.set_values(conn_rows);
            self.state_table.state.set_values(state_rows);
            self.config_table.state.set_values(config_rows);
            self.sync_code();

            if let super::ClientOverlay::Scripts(dialog) = &mut self.overlay {
                let entries =
                    crate::dialog::scripts::snapshot_log(&self.script_log, crate::app::LOG_SIZE)
                        .await;
                dialog.set_log_entries(entries);
            }
        })
    }

    pub(super) fn handle_command_impl<'a>(&'a mut self, cmd: &'a str) -> CommandFuture<'a> {
        let Some(parsed) = parse_command(&OCPP_CLIENT_COMMAND_SPECS, cmd) else {
            return Box::pin(std::future::ready(CommandResult::Unhandled));
        };
        match parsed {
            OcppClientCmd::Start => Box::pin(async move {
                if let Some(PendingLifecycle::ApplySetup { then, .. }) = &mut self.pending_lifecycle
                {
                    *then = Some(MergedCommand::Start);
                    return CommandResult::Handled(None);
                }
                let handler = self.make_handler();
                match self
                    .backend
                    .start(&self.spec, &self.device, &self.log, handler)
                    .await
                {
                    Ok(()) => CommandResult::Handled(Some((
                        Level::Info,
                        format!("Connecting to {}", self.spec.url()),
                    ))),
                    Err(e) => {
                        CommandResult::Handled(Some((Level::Error, format!("Connect failed: {e}"))))
                    }
                }
            }),
            OcppClientCmd::Stop => Box::pin(async move {
                if let Some(PendingLifecycle::ApplySetup { then, .. }) = &mut self.pending_lifecycle
                {
                    *then = Some(MergedCommand::Stop);
                    self.last_stop_outcome = None;
                    return CommandResult::Handled(None);
                }
                // A stop already in flight is overwritten with the new follow-up rather than
                // re-requested — `request_stop()` on an already-`Stopping` backend errors
                // `NotRunning`, which must never be mistaken for "nothing to stop" and drop the
                // earlier command's outcome (UI-R-315: never discarded).
                if self.pending_lifecycle.is_some() {
                    self.pending_lifecycle = Some(PendingLifecycle::Stop);
                    self.last_stop_outcome = None;
                    return CommandResult::Handled(None);
                }
                match self.backend.request_stop().await {
                    Ok(()) => {
                        self.pending_lifecycle = Some(PendingLifecycle::Stop);
                        self.last_stop_outcome = None;
                        CommandResult::Handled(None)
                    }
                    // Nothing was running: no deferred outcome to carry, and nothing for
                    // `refresh()` to ever observe — logged, never returned as `:stop`'s own
                    // immediate result (UI-R-315).
                    Err(e) => {
                        self.discard_charging_profiles();
                        self.log
                            .write()
                            .await
                            .write(Level::Error, &format!("Disconnect failed: {e}"));
                        CommandResult::Handled(None)
                    }
                }
            }),
            OcppClientCmd::Restart => Box::pin(async move {
                // See `OcppClientCmd::Stop` above.
                if let Some(PendingLifecycle::ApplySetup { then, .. }) = &mut self.pending_lifecycle
                {
                    *then = Some(MergedCommand::Restart);
                    return CommandResult::Handled(None);
                }
                if self.pending_lifecycle.is_some() {
                    self.pending_lifecycle = Some(PendingLifecycle::Restart);
                    return CommandResult::Handled(None);
                }
                match self.backend.request_stop().await {
                    Ok(()) => {
                        self.pending_lifecycle = Some(PendingLifecycle::Restart);
                        CommandResult::Handled(None)
                    }
                    // Nothing was running: run the follow-up start immediately — there is no
                    // in-flight task `poll_stop()` could ever resolve.
                    Err(ferrowl_ocpp::Error::NotRunning) => {
                        self.discard_charging_profiles();
                        let handler = self.make_handler();
                        match self
                            .backend
                            .start(&self.spec, &self.device, &self.log, handler)
                            .await
                        {
                            Ok(()) => {
                                CommandResult::Handled(Some((Level::Info, "Reconnecting".into())))
                            }
                            Err(e) => CommandResult::Handled(Some((
                                Level::Error,
                                format!("Reconnect failed: {e}"),
                            ))),
                        }
                    }
                    Err(e) => {
                        CommandResult::Handled(Some((Level::Error, format!("Restart failed: {e}"))))
                    }
                }
            }),
            OcppClientCmd::Edit => {
                self.overlay = super::ClientOverlay::Setup(Box::new(self.edit_dialog()));
                Box::pin(std::future::ready(CommandResult::Handled(None)))
            }
            OcppClientCmd::Compact => {
                self.set_compact(!self.compact);
                Box::pin(std::future::ready(CommandResult::Handled(None)))
            }
            OcppClientCmd::WriteDevice(None) => {
                let result = if self.device_path.is_empty() {
                    CommandResult::Handled(Some((
                        Level::Warning,
                        "No configuration file path configured.".into(),
                    )))
                } else {
                    self.save_device_to(&self.device_path.clone())
                };
                Box::pin(std::future::ready(result))
            }
            OcppClientCmd::WriteDevice(Some(path)) => {
                let result = self.save_device_to(&path);
                Box::pin(std::future::ready(result))
            }
            OcppClientCmd::Log(file) => {
                let msg = match file {
                    None => {
                        self.device.log_file = None;
                        "File logging disabled".to_string()
                    }
                    Some(path) => {
                        self.device.log_file = Some(path.clone());
                        format!("Logging to {path}")
                    }
                };
                Box::pin(std::future::ready(CommandResult::Handled(Some((
                    Level::Info,
                    msg,
                )))))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use ferrowl_test_support::{reserve_tcp_port, wait_until, wait_until_async};
    use parking_lot::Mutex;
    use tokio::sync::Notify;

    use super::*;
    use crate::module::ocpp::client::backend::Dir;
    use crate::module::ocpp::client::backend::testing::{Calls, Fault, start_csms};
    use crate::module::ocpp::client::charging::{Assignment, ChargingProfile, Limit};
    use crate::module::ocpp::client::registration::BootAnswer;
    use crate::module::ocpp::client::v2_0_1::state::CsState as CsState2x;
    use crate::module::ocpp::config::session::{OcppProtocol, OcppRole, OcppSpec, OcppVersion};
    use crate::module::view::ModuleView;
    use ferrowl_ocpp::csms::{self, CsmsActionHandler};
    use ferrowl_ocpp::v2_1::enumerations::charging_profile_purpose::ChargingProfilePurposeEnumType;
    use ferrowl_ocpp::v2_1::enumerations::charging_rate_unit::ChargingRateUnitEnumType;

    /// No-op log sink for the CSMS side, mirroring `ferrowl-ocpp/tests/ws_loopback_v16.rs::sink`.
    fn sink() -> impl ferrowl_ocpp::LogFn + Clone {
        |_level: ferrowl_ocpp::Level, _s: String| async move {}
    }

    fn client_view<V: ClientVersion>(version: OcppVersion, port: u16) -> ClientView<V> {
        let spec = OcppSpec {
            name: "cs".into(),
            version,
            role: OcppRole::Client,
            protocol: OcppProtocol::Ws,
            ip: "127.0.0.1".into(),
            port,
            path: String::new(),
            timeout_ms: None,
            reconnect: None,
            auto_boot: None,
            security: Default::default(),
        };
        ClientView::<V>::new(spec, String::new(), OcppDeviceConfig::default())
    }

    /// CS-E-032 — a live `:log` sink is never written by `:write-device`: the saved file carries
    /// no `log_file` key, reloading yields `log_file == None`, and the live sink stays configured.
    #[test]
    fn ut_save_device_to_omits_log_file() {
        use crate::convert::{Converter, FileType};

        let mut v = client_view::<ferrowl_ocpp::V1_6>(OcppVersion::V1_6, 0);
        v.device.log_file = Some("/tmp/x.log".into());

        let dir = ferrowl_test_support::reserve_temp_dir("ferrowl_ocpp_save_device_client");
        let path = dir.join("device.toml");
        let path = path.to_str().unwrap();

        v.save_device_to(path);

        let text = std::fs::read_to_string(path).expect("read saved device file");
        assert!(
            !text.contains("log_file"),
            "saved device file unexpectedly carries log_file: {text}"
        );

        let back: OcppDeviceConfig = Converter::load(path, FileType::Toml).expect("load");
        assert_eq!(back.log_file, None);
        assert_eq!(v.device.log_file, Some("/tmp/x.log".into()));
    }

    /// NF-R-072 — `:write-device` re-relativises `security.tls` PEM paths under the target dir.
    #[test]
    fn ut_write_device_relativizes_security_tls_paths_client() {
        use crate::convert::{Converter, FileType};
        use ferrowl_util::tls::{CertSource, ServerTlsPolicy};

        let mut v = client_view::<ferrowl_ocpp::V1_6>(OcppVersion::V1_6, 0);
        let dir = ferrowl_test_support::reserve_temp_dir("ferrowl_ocpp_client_relativize");
        let cert = dir.join("cert.pem");
        let key = dir.join("key.pem");
        v.spec.security.tls.server = ServerTlsPolicy::Tls {
            identity: CertSource::Files {
                cert_file: cert.to_str().unwrap().to_string(),
                key_file: key.to_str().unwrap().to_string(),
            },
        };

        let path = dir.join("device.toml");
        let path = path.to_str().unwrap();
        v.save_device_to(path);

        let text = std::fs::read_to_string(path).expect("read saved device file");
        assert!(text.contains("cert_file = \"cert.pem\""));
        assert!(text.contains("key_file = \"key.pem\""));

        let _: OcppDeviceConfig = Converter::load(path, FileType::Toml).expect("load");
    }

    /// NF-R-072 — a client `verify = "ca-files"` list under the save target's directory is
    /// re-encoded relative to it.
    #[test]
    fn ut_write_device_relativizes_client_ca_files_under_target_dir() {
        use crate::convert::{Converter, FileType};
        use ferrowl_util::tls::{CertVerification, ClientTlsPolicy};

        let mut v = client_view::<ferrowl_ocpp::V1_6>(OcppVersion::V1_6, 0);
        let dir = ferrowl_test_support::reserve_temp_dir("ferrowl_ocpp_client_ca_files");
        let ca = dir.join("ca.pem");
        v.spec.security.tls.client = ClientTlsPolicy::Tls {
            verification: CertVerification::CaFiles {
                ca_files: vec![ca.to_str().unwrap().to_string()],
            },
        };

        let path = dir.join("device.toml");
        let path = path.to_str().unwrap();
        v.save_device_to(path);

        let text = std::fs::read_to_string(path).expect("read saved device file");
        assert!(text.contains("ca_files = [\"ca.pem\"]"));

        let _: OcppDeviceConfig = Converter::load(path, FileType::Toml).expect("load");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    /// OC-R-123 — a client view against an unreachable CSMS with reconnect enabled shows
    /// RECONNECTING (not DISCONNECTED) once its task starts backing off, via
    /// `render_status_bar`'s `COLOR_SCHEME.warning` background.
    async fn it_cs_view_shows_reconnecting_while_backing_off() {
        use crate::view::status_bar::ConnStatus;
        use ferrowl_ui::COLOR_SCHEME;
        use ratatui::Terminal;
        use ratatui::backend::TestBackend;

        // A reserved-then-released ephemeral port: nothing answers on it afterward.
        let port = reserve_tcp_port().release();
        let mut v = client_view::<ferrowl_ocpp::V1_6>(OcppVersion::V1_6, port);
        v.spec.timeout_ms = Some(200);
        v.spec.reconnect = Some(true);
        let handler = v.make_handler();
        v.backend
            .start(&v.spec, &v.device, &v.log, handler)
            .await
            .expect("start must not fail synchronously against an unreachable CSMS");

        wait_until(
            "task backs off in Reconnecting, never Connected, against an unreachable CSMS",
            std::time::Duration::from_millis(20),
            std::time::Duration::from_secs(10),
            || (v.backend.connection_status() == ConnStatus::Reconnecting).then_some(()),
        )
        .await;

        let mut terminal = Terminal::new(TestBackend::new(120, 40)).unwrap();
        terminal
            .draw(|frame| v.render(frame, frame.area()))
            .unwrap();
        let last_row = terminal.backend().buffer().area.height - 1;
        let contents: String = (0..120)
            .map(|x| {
                terminal.backend().buffer()[(x, last_row)]
                    .symbol()
                    .to_string()
            })
            .collect();
        assert!(
            contents.contains("RECONNECTING"),
            "backing-off client must show RECONNECTING: {contents:?}"
        );
        assert_eq!(
            terminal.backend().buffer()[(0, last_row)].bg,
            COLOR_SCHEME.warning,
            "RECONNECTING row must use the warning background"
        );

        v.backend.stop().await.expect("cleanup stop");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn it_client_refresh_publishes_reconnecting() {
        use crate::view::status_bar::ConnStatus;
        use ferrowl_lua::module::{ConnectionStatus, StatusSource};

        let port = reserve_tcp_port().release();
        let mut v = client_view::<ferrowl_ocpp::V1_6>(OcppVersion::V1_6, port);
        v.spec.timeout_ms = Some(200);
        v.spec.reconnect = Some(true);
        let handler = v.make_handler();
        v.backend
            .start(&v.spec, &v.device, &v.log, handler)
            .await
            .expect("start must not fail synchronously against an unreachable CSMS");
        assert_eq!(
            v.runtime.status.connection_status().unwrap(),
            ConnectionStatus::Disconnected
        );

        wait_until(
            "task backs off in Reconnecting",
            std::time::Duration::from_millis(20),
            std::time::Duration::from_secs(10),
            || (v.backend.connection_status() == ConnStatus::Reconnecting).then_some(()),
        )
        .await;
        v.refresh().await;
        assert_eq!(
            v.runtime.status.connection_status().unwrap(),
            ConnectionStatus::Reconnecting
        );

        v.backend.stop().await.expect("cleanup stop");
    }

    /// UI-R-314 — `:start` schedules the connect task and returns immediately with its existing
    /// `(Info, …)` message, because the dial happens inside the spawned task, not on this call.
    /// A characterisation test over unchanged behaviour: it must pass first try, since `:start`
    /// carries no deferred outcome and is outside UI-R-315's stop-bearing scope.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn ut_start_command_returns_without_waiting() {
        let guard = reserve_tcp_port();
        let port = guard.port();
        let _listener = guard.into_listener();

        let mut v = client_view::<ferrowl_ocpp::V1_6>(OcppVersion::V1_6, port);
        v.spec.timeout_ms = Some(60_000);

        let before = std::time::Instant::now();
        let result = v.handle_command("start").await;
        assert!(
            before.elapsed() < std::time::Duration::from_millis(50),
            "handle_command(\"start\") took {:?}, expected to return immediately",
            before.elapsed()
        );
        assert!(
            matches!(result, CommandResult::Handled(Some((Level::Info, _)))),
            "expected an immediate Info result"
        );

        v.backend.stop().await.expect("cleanup stop");
    }

    /// UI-R-314 — `:stop` against a client whose task is genuinely alive (dialling a peer that
    /// never completes the handshake) signals termination and returns without waiting for the
    /// task to end.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn ut_stop_command_returns_without_waiting() {
        let guard = reserve_tcp_port();
        let port = guard.port();
        let _listener = guard.into_listener();

        let mut v = client_view::<ferrowl_ocpp::V1_6>(OcppVersion::V1_6, port);
        v.spec.timeout_ms = Some(60_000);
        let handler = v.make_handler();
        v.backend
            .start(&v.spec, &v.device, &v.log, handler)
            .await
            .expect("start must not fail synchronously");

        let before = std::time::Instant::now();
        let result = v.handle_command("stop").await;
        assert!(
            before.elapsed() < std::time::Duration::from_millis(50),
            "handle_command(\"stop\") took {:?}, expected to return immediately",
            before.elapsed()
        );
        assert!(matches!(result, CommandResult::Handled(None)));
        assert!(v.lifecycle_pending());

        wait_until_async(
            "lifecycle settles",
            std::time::Duration::from_millis(5),
            std::time::Duration::from_secs(10),
            async || {
                if !v.lifecycle_pending() {
                    return Some(());
                }
                v.refresh().await;
                None
            },
        )
        .await;
    }

    /// UI-R-315 — once `refresh()` settles a deferred stop, the outcome lands in the log as an
    /// `Info "Disconnected"` line rather than riding the command's own immediate result.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn ut_refresh_logs_stop_outcome() {
        let guard = reserve_tcp_port();
        let port = guard.port();
        let _listener = guard.into_listener();

        let mut v = client_view::<ferrowl_ocpp::V1_6>(OcppVersion::V1_6, port);
        v.spec.timeout_ms = Some(60_000);
        let handler = v.make_handler();
        v.backend
            .start(&v.spec, &v.device, &v.log, handler)
            .await
            .expect("start must not fail synchronously");

        let result = v.handle_command("stop").await;
        assert!(matches!(result, CommandResult::Handled(None)));

        wait_until_async(
            "lifecycle settles",
            std::time::Duration::from_millis(5),
            std::time::Duration::from_secs(10),
            async || {
                if !v.lifecycle_pending() {
                    return Some(());
                }
                v.refresh().await;
                None
            },
        )
        .await;

        let lines = v
            .log
            .read()
            .await
            .peek_n(crate::app::LOG_SIZE)
            .into_iter()
            .map(|(_, level, l)| (level, l))
            .collect::<Vec<_>>();
        assert!(
            lines
                .iter()
                .any(|(level, l)| *level == Level::Info && l == "Disconnected"),
            "missing 'Disconnected' Info line: {lines:?}"
        );
    }

    /// CL-R-057 — once `refresh()` settles a deferred stop, the outcome is available through
    /// `take_stop_outcome` (not just the log), so a caller like headless teardown can read the
    /// stop's own result without scanning for an `Error`-level line that might belong to
    /// something else entirely.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn ut_take_stop_outcome_reports_a_settled_clean_stop() {
        let guard = reserve_tcp_port();
        let port = guard.port();
        let _listener = guard.into_listener();

        let mut v = client_view::<ferrowl_ocpp::V1_6>(OcppVersion::V1_6, port);
        v.spec.timeout_ms = Some(60_000);
        let handler = v.make_handler();
        v.backend
            .start(&v.spec, &v.device, &v.log, handler)
            .await
            .expect("start must not fail synchronously");

        let result = v.handle_command("stop").await;
        assert!(matches!(result, CommandResult::Handled(None)));

        wait_until_async(
            "lifecycle settles",
            std::time::Duration::from_millis(5),
            std::time::Duration::from_secs(10),
            async || {
                if !v.lifecycle_pending() {
                    return Some(());
                }
                v.refresh().await;
                None
            },
        )
        .await;

        assert!(
            matches!(
                v.take_stop_outcome(),
                Some(crate::module::view::StopOutcome::Clean)
            ),
            "expected the settled stop's own outcome via take_stop_outcome"
        );
    }

    /// UI-R-314/UI-R-315 — a `:restart` issued while a `:stop` is still pending overwrites the
    /// follow-up in place rather than re-requesting `request_stop()` against a backend already
    /// `Stopping` (which would fall into the idle fallback and, for the client, call the full
    /// blocking `stop()` from `start()`'s own guard).
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn ut_restart_while_stop_pending_overwrites_the_follow_up() {
        let guard = reserve_tcp_port();
        let port = guard.port();
        let _listener = guard.into_listener();

        let mut v = client_view::<ferrowl_ocpp::V1_6>(OcppVersion::V1_6, port);
        v.spec.timeout_ms = Some(60_000);
        let handler = v.make_handler();
        v.backend
            .start(&v.spec, &v.device, &v.log, handler)
            .await
            .expect("start must not fail synchronously");

        assert!(matches!(
            v.handle_command("stop").await,
            CommandResult::Handled(None)
        ));
        assert!(v.lifecycle_pending());

        assert!(matches!(
            v.handle_command("restart").await,
            CommandResult::Handled(None)
        ));
        assert!(
            v.lifecycle_pending(),
            "the follow-up must still be pending, not dropped"
        );

        wait_until_async(
            "a stop overwritten with a restart must still settle, not latch forever",
            std::time::Duration::from_millis(5),
            std::time::Duration::from_secs(10),
            async || {
                if !v.lifecycle_pending() {
                    return Some(());
                }
                v.refresh().await;
                None
            },
        )
        .await;

        v.backend.stop().await.expect("cleanup stop");
    }

    struct PendingApply {
        v: ClientView<ferrowl_ocpp::V1_6>,
        old_port: u16,
        edited: OcppSpec,
        _listener: std::net::TcpListener,
        edited_listener: std::net::TcpListener,
    }

    /// Connected station view whose edit (`edit`) is pending behind a deferred stop. The edited
    /// port defaults to a second held reservation, so a dial never reaches another test's listener.
    async fn pending_apply(edit: impl FnOnce(&mut OcppSpec)) -> PendingApply {
        let guard = reserve_tcp_port();
        let old_port = guard.port();
        let listener = guard.into_listener();
        let mut v = client_view::<ferrowl_ocpp::V1_6>(OcppVersion::V1_6, old_port);
        v.spec.timeout_ms = Some(60_000);
        let handler = v.make_handler();
        v.backend
            .start(&v.spec, &v.device, &v.log, handler)
            .await
            .expect("start must not fail synchronously");
        let mut edited = v.spec.clone();
        let edited_guard = reserve_tcp_port();
        edited.port = edited_guard.port();
        let edited_listener = edited_guard.into_listener();
        edit(&mut edited);
        v.deferred.setup = Some((edited.clone(), String::new(), Vec::new()));
        v.refresh().await;
        assert!(v.lifecycle_pending());
        PendingApply {
            v,
            old_port,
            edited,
            _listener: listener,
            edited_listener,
        }
    }

    async fn settle_view(v: &mut dyn ModuleView) {
        wait_until_async(
            "lifecycle settles",
            std::time::Duration::from_millis(5),
            std::time::Duration::from_secs(10),
            async || {
                if !v.lifecycle_pending() {
                    return Some(());
                }
                v.refresh().await;
                None
            },
        )
        .await;
    }

    async fn lines_of(log: &crate::module::view::SharedLog) -> Vec<(Level, String)> {
        log.read()
            .await
            .peek_n(crate::app::LOG_SIZE)
            .into_iter()
            .map(|(_, level, l)| (level, l))
            .collect()
    }

    fn pos(lines: &[(Level, String)], text: &str) -> usize {
        lines
            .iter()
            .position(|(_, l)| l == text)
            .unwrap_or_else(|| panic!("missing {text:?} in {lines:?}"))
    }

    fn count(lines: &[(Level, String)], text: &str) -> usize {
        lines.iter().filter(|(_, l)| l == text).count()
    }

    fn can_connect(port: u16) -> bool {
        std::net::TcpStream::connect(("127.0.0.1", port)).is_ok()
    }

    /// A replacement CSMS binds from a task spawned after its start returns, so poll for it.
    async fn wait_can_connect(r: &mut Box<dyn ModuleView>, port: u16) {
        wait_until_async(
            "replacement binds",
            std::time::Duration::from_millis(5),
            std::time::Duration::from_secs(10),
            async || {
                r.refresh().await;
                can_connect(port).then_some(())
            },
        )
        .await;
    }

    /// The status bar row of a rendered view.
    fn status_row(r: &mut Box<dyn ModuleView>) -> String {
        use ratatui::Terminal;
        use ratatui::backend::TestBackend;

        let mut terminal = Terminal::new(TestBackend::new(120, 40)).unwrap();
        terminal
            .draw(|frame| r.render(frame, frame.area()))
            .unwrap();
        let last_row = terminal.backend().buffer().area.height - 1;
        (0..120)
            .map(|x| {
                terminal.backend().buffer()[(x, last_row)]
                    .symbol()
                    .to_string()
            })
            .collect()
    }

    /// The bind runs in a spawned task and logs nothing on failure, so the status bar is the
    /// signal: a replacement that tried to bind would leave DISCONNECTED (the edited port is
    /// held by the test, so it would show RECONNECTING).
    async fn assert_never_bound(r: &mut Box<dyn ModuleView>) {
        for _ in 0..30 {
            r.refresh().await;
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            let row = status_row(r);
            assert!(
                row.contains("DISCONNECTED"),
                "replacement tried to bind: {row:?}"
            );
        }
    }

    /// UI-R-354, UI-R-356, UI-E-163, UI-R-358 — `:stop` during a pending edit apply merges into
    /// it: the edit is installed, the station stays disconnected, and `:start` dials the edited
    /// port.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn ut_stop_during_pending_apply_keeps_edit_and_stays_disconnected() {
        let mut p = pending_apply(|_| {}).await;
        let edited_port = p.edited.port;
        p.edited_listener
            .set_nonblocking(true)
            .expect("non-blocking accept");
        assert!(matches!(
            p.v.handle_command("stop").await,
            CommandResult::Handled(None)
        ));
        assert_eq!(p.v.spec.port, p.old_port);
        settle_view(&mut p.v).await;

        assert_eq!(p.v.spec.port, edited_port);
        assert!(matches!(
            p.v.backend.request_stop().await,
            Err(ferrowl_ocpp::Error::NotRunning)
        ));
        let lines = lines_of(&p.v.log).await;
        assert!(pos(&lines, "Settings updated") < pos(&lines, "Disconnected"));
        assert!(matches!(
            p.v.take_stop_outcome(),
            Some(crate::module::view::StopOutcome::Clean)
        ));

        let url = p.v.spec.url();
        match p.v.handle_command("start").await {
            CommandResult::Handled(Some((Level::Info, msg))) => {
                assert_eq!(msg, format!("Connecting to {url}"));
            }
            _ => panic!(":start should return its immediate Info result"),
        }
        wait_until_async(
            "station dials the edited port",
            std::time::Duration::from_millis(10),
            std::time::Duration::from_secs(10),
            async || p.edited_listener.accept().ok().map(|_| ()),
        )
        .await;
        let _ = p.v.backend.request_stop().await;
        settle_view(&mut p.v).await;
    }

    /// UI-R-315, UI-R-355, UI-R-358 — `:start` during a pending edit apply is deferred and
    /// connects the edited station exactly once.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn ut_start_during_pending_apply_starts_edited_once() {
        let mut p = pending_apply(|_| {}).await;
        assert!(matches!(
            p.v.handle_command("start").await,
            CommandResult::Handled(None)
        ));
        settle_view(&mut p.v).await;

        assert!(p.v.backend.request_stop().await.is_ok());
        let lines = lines_of(&p.v.log).await;
        let connecting = format!("Connecting to {}", p.v.spec.url());
        assert_eq!(count(&lines, &connecting), 1);
        assert!(pos(&lines, "Settings updated") < pos(&lines, &connecting));
        settle_view(&mut p.v).await;
    }

    /// UI-R-355, UI-R-358 — `:restart` during a pending edit apply reconnects the edited station
    /// once.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn ut_restart_during_pending_apply_starts_edited_once() {
        let mut p = pending_apply(|_| {}).await;
        assert!(matches!(
            p.v.handle_command("restart").await,
            CommandResult::Handled(None)
        ));
        settle_view(&mut p.v).await;

        assert!(p.v.backend.request_stop().await.is_ok());
        let lines = lines_of(&p.v.log).await;
        assert_eq!(count(&lines, "Reconnecting"), 1);
        assert!(pos(&lines, "Settings updated") < pos(&lines, "Reconnecting"));
        settle_view(&mut p.v).await;
    }

    /// UI-R-354, UI-R-356, UI-R-358 — `:stop` during a pending role switch leaves the replacement
    /// CSMS unbound.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn ut_stop_during_pending_role_switch_leaves_csms_unbound() {
        let mut p = pending_apply(|e| e.role = OcppRole::Server).await;
        let _ = p.v.handle_command("stop").await;
        settle_view(&mut p.v).await;
        let mut r = p.v.take_replacement().expect("replacement installed");

        let lines = lines_of(&r.log()).await;
        assert!(pos(&lines, "Settings updated") < pos(&lines, "CSMS server stopped"));
        assert_never_bound(&mut r).await;
    }

    /// UI-R-355, UI-R-358 — `:start` during a pending role switch binds the replacement CSMS once.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn ut_start_during_pending_role_switch_binds_csms_once() {
        let port = reserve_tcp_port().release();
        let mut p = pending_apply(|e| {
            e.role = OcppRole::Server;
            e.port = port;
        })
        .await;
        let _ = p.v.handle_command("start").await;
        settle_view(&mut p.v).await;
        let mut r = p.v.take_replacement().expect("replacement installed");
        wait_can_connect(&mut r, port).await;

        let lines = lines_of(&r.log()).await;
        assert!(pos(&lines, "Settings updated") < pos(&lines, "CSMS server started"));
        assert_eq!(count(&lines, "CSMS server started"), 1);
        let _ = r.handle_command("stop").await;
        settle_view(r.as_mut()).await;
    }

    /// UI-R-355, UI-R-358 — `:start` during a pending version switch connects the replacement
    /// station.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn ut_start_during_pending_version_switch_starts_station() {
        let mut p = pending_apply(|e| e.version = OcppVersion::V2_0_1).await;
        let _ = p.v.handle_command("start").await;
        settle_view(&mut p.v).await;
        let mut r = p.v.take_replacement().expect("replacement installed");

        let lines = lines_of(&r.log()).await;
        let connecting = format!("Connecting to {}", p.edited.url());
        assert!(pos(&lines, "Settings updated") < pos(&lines, &connecting));
        assert_eq!(count(&lines, &connecting), 1);
        let _ = r.handle_command("stop").await;
        settle_view(r.as_mut()).await;
    }

    /// UI-R-350, UI-E-161 — applying a module configuration edit signals the stop and returns
    /// without waiting; while the stop is still pending, `self.spec` still holds the pre-edit URL,
    /// and only once the settle loop drains it does `self.spec` adopt the edited URL and the log
    /// carry `Settings updated`.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn ut_edit_apply_returns_without_blocking() {
        let guard = reserve_tcp_port();
        let port = guard.port();
        let _listener = guard.into_listener();

        let mut v = client_view::<ferrowl_ocpp::V1_6>(OcppVersion::V1_6, port);
        v.spec.timeout_ms = Some(60_000);
        let handler = v.make_handler();
        v.backend
            .start(&v.spec, &v.device, &v.log, handler)
            .await
            .expect("start must not fail synchronously");

        let pre_edit_port = v.spec.port;
        let mut edited = v.spec.clone();
        edited.port = pre_edit_port + 1;
        v.deferred.setup = Some((edited.clone(), String::new(), Vec::new()));

        let before = std::time::Instant::now();
        v.refresh().await;
        assert!(
            before.elapsed() < std::time::Duration::from_millis(50),
            "refresh() took {:?}, expected to return immediately",
            before.elapsed()
        );
        assert!(v.lifecycle_pending());
        assert_eq!(
            v.spec.port, pre_edit_port,
            "the pre-edit spec must still render until the deferred stop settles"
        );

        wait_until_async(
            "lifecycle settles",
            std::time::Duration::from_millis(5),
            std::time::Duration::from_secs(10),
            async || {
                if !v.lifecycle_pending() {
                    return Some(());
                }
                v.refresh().await;
                None
            },
        )
        .await;
        assert_eq!(
            v.spec.port, edited.port,
            "the edited spec must be adopted at settle"
        );

        let lines = v
            .log
            .read()
            .await
            .peek_n(crate::app::LOG_SIZE)
            .into_iter()
            .map(|(_, level, l)| (level, l))
            .collect::<Vec<_>>();
        assert!(
            lines
                .iter()
                .any(|(level, l)| *level == Level::Info && l == "Settings updated"),
            "missing 'Settings updated' Info line: {lines:?}"
        );

        v.backend.stop().await.expect("cleanup stop");
    }

    /// UI-R-350 — applying an edit while the module's connection attempt is still in flight (a
    /// held listener that TCP-accepts but never completes the handshake) abandons that attempt
    /// (OC-R-175) once the deferred stop settles, and the new configuration is adopted (`v.spec`
    /// matches the edited spec). The dial never reached `is_online()`, so per OC-R-085 the station
    /// stays idle rather than reconnecting; UI-E-160's "reconnects" outcome needs a station that
    /// was actually connected before the edit, which this fixture does not produce.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn ut_edit_apply_while_connect_in_flight_adopts_spec_after_settle() {
        let guard = reserve_tcp_port();
        let port = guard.port();
        let _listener = guard.into_listener();

        let mut v = client_view::<ferrowl_ocpp::V1_6>(OcppVersion::V1_6, port);
        v.spec.timeout_ms = Some(60_000);
        let handler = v.make_handler();
        v.backend
            .start(&v.spec, &v.device, &v.log, handler)
            .await
            .expect("start must not fail synchronously");

        let mut edited = v.spec.clone();
        edited.timeout_ms = Some(1500);
        v.deferred.setup = Some((edited.clone(), String::new(), Vec::new()));
        v.refresh().await;
        assert!(v.lifecycle_pending());

        wait_until_async(
            "lifecycle settles",
            std::time::Duration::from_millis(5),
            std::time::Duration::from_secs(10),
            async || {
                if !v.lifecycle_pending() {
                    return Some(());
                }
                v.refresh().await;
                None
            },
        )
        .await;
        assert_eq!(
            v.spec.timeout_ms, edited.timeout_ms,
            "the edited spec must be adopted once the abandoned in-flight attempt settles"
        );
        use crate::view::status_bar::ConnStatus;
        assert_eq!(
            v.backend.connection_status(),
            ConnStatus::Disconnected,
            "OC-R-085: the abandoned dial never connected, so the settle must not restart it"
        );

        v.backend.stop().await.expect("cleanup stop");
    }

    /// UI-R-350 — a role switch (client → server) confirmed against a running station signals the
    /// stop and defers `take_replacement()` until that deferred stop settles.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn ut_edit_apply_role_switch_defers_replacement_until_stop_settles() {
        let guard = reserve_tcp_port();
        let port = guard.port();
        let _listener = guard.into_listener();

        let mut v = client_view::<ferrowl_ocpp::V1_6>(OcppVersion::V1_6, port);
        v.spec.timeout_ms = Some(60_000);
        let handler = v.make_handler();
        v.backend
            .start(&v.spec, &v.device, &v.log, handler)
            .await
            .expect("start must not fail synchronously");

        let mut edited = v.spec.clone();
        edited.role = OcppRole::Server;
        v.deferred.setup = Some((edited, String::new(), Vec::new()));
        v.refresh().await;
        assert!(v.lifecycle_pending());
        assert!(
            v.take_replacement().is_none(),
            "the replacement must not be installed while the stop is still pending"
        );

        wait_until_async(
            "lifecycle settles",
            std::time::Duration::from_millis(5),
            std::time::Duration::from_secs(10),
            async || {
                if !v.lifecycle_pending() {
                    return Some(());
                }
                v.refresh().await;
                None
            },
        )
        .await;
        assert!(
            v.take_replacement().is_some(),
            "the replacement must be installed once the deferred stop settles"
        );
    }

    /// UI-R-350 — applying an edit against a stopped station lands within the same `refresh()`
    /// call, since `request_stop()` errors `NotRunning` and there is no in-flight task for
    /// `poll_stop()` to ever resolve.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn ut_edit_apply_on_stopped_station_applies_immediately() {
        let guard = reserve_tcp_port();
        let port = guard.port();
        let _listener = guard.into_listener();

        let mut v = client_view::<ferrowl_ocpp::V1_6>(OcppVersion::V1_6, port);

        let mut edited = v.spec.clone();
        edited.port = port + 1;
        v.deferred.setup = Some((edited.clone(), String::new(), Vec::new()));
        v.refresh().await;

        assert!(
            !v.lifecycle_pending(),
            "nothing was running, so the apply must land inline, not defer"
        );
        assert_eq!(v.spec.port, edited.port);
    }

    /// UI-R-350 — an edit confirmed while a `:stop` is already pending overwrites the follow-up
    /// in place rather than re-requesting `request_stop()` against a backend already `Stopping`,
    /// same as `ut_restart_while_stop_pending_overwrites_the_follow_up`: only the apply's own
    /// outcome (`Settings updated`) lands at settle, not `Disconnected`.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn ut_edit_apply_while_stop_pending_overwrites_the_follow_up() {
        let guard = reserve_tcp_port();
        let port = guard.port();
        let _listener = guard.into_listener();

        let mut v = client_view::<ferrowl_ocpp::V1_6>(OcppVersion::V1_6, port);
        v.spec.timeout_ms = Some(60_000);
        let handler = v.make_handler();
        v.backend
            .start(&v.spec, &v.device, &v.log, handler)
            .await
            .expect("start must not fail synchronously");

        assert!(matches!(
            v.handle_command("stop").await,
            CommandResult::Handled(None)
        ));
        assert!(v.lifecycle_pending());

        let mut edited = v.spec.clone();
        edited.timeout_ms = Some(1500);
        v.deferred.setup = Some((edited.clone(), String::new(), Vec::new()));
        v.refresh().await;
        assert!(
            v.lifecycle_pending(),
            "the follow-up must still be pending, not dropped"
        );

        wait_until_async(
            "a stop overwritten with an apply must still settle, not latch forever",
            std::time::Duration::from_millis(5),
            std::time::Duration::from_secs(10),
            async || {
                if !v.lifecycle_pending() {
                    return Some(());
                }
                v.refresh().await;
                None
            },
        )
        .await;
        assert_eq!(
            v.spec.timeout_ms, edited.timeout_ms,
            "the overwritten follow-up must be the apply, not the original stop"
        );

        let lines = v
            .log
            .read()
            .await
            .peek_n(crate::app::LOG_SIZE)
            .into_iter()
            .map(|(_, level, l)| (level, l))
            .collect::<Vec<_>>();
        assert!(
            lines
                .iter()
                .any(|(level, l)| *level == Level::Info && l == "Settings updated"),
            "missing 'Settings updated' Info line: {lines:?}"
        );
        assert!(
            !lines
                .iter()
                .any(|(level, l)| *level == Level::Info && l == "Disconnected"),
            "the overwritten stop's own outcome must not be logged: {lines:?}"
        );
    }

    /// CSMS handler answering every action used by these tests and recording the ordered list of
    /// received action names into `calls`, notifying `notify` once `StatusNotification` lands.
    struct RecordingCsms16 {
        calls: Arc<Mutex<Vec<String>>>,
        notify: Arc<Notify>,
    }

    impl CsmsActionHandler<ferrowl_ocpp::V1_6> for RecordingCsms16 {
        async fn handle_call(
            &self,
            _conn: csms::ConnectionId,
            action: ferrowl_ocpp::Action16,
        ) -> Result<ferrowl_ocpp::Response16, ferrowl_ocpp::CallError> {
            use ferrowl_ocpp::{Action16, Response16};
            let name = match &action {
                Action16::StartTransaction(_) => "StartTransaction",
                Action16::StatusNotification(_) => "StatusNotification",
                _ => "Other",
            };
            self.calls.lock().push(name.to_string());
            if name == "StatusNotification" {
                self.notify.notify_one();
            }
            match action {
                Action16::StartTransaction(_) => Ok(Response16::StartTransaction(
                    serde_json::from_value(serde_json::json!({
                        "idTagInfo": { "status": "Accepted" },
                        "transactionId": 42,
                    }))
                    .unwrap(),
                )),
                Action16::StatusNotification(_) => Ok(Response16::StatusNotification(
                    serde_json::from_value(serde_json::json!({})).unwrap(),
                )),
                _ => Err(ferrowl_ocpp::CallError::new(
                    ferrowl_ocpp::CallErrorCode::NotImplemented,
                    "unsupported",
                )),
            }
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    /// OC-R-122 — a RFID/operator-triggered `StartTransaction` (1.6) is followed by a coupled
    /// `StatusNotification` reflecting the post-start connector status, in that order.
    async fn ut_rfid_start_couples_status_notification() {
        let calls = Arc::new(Mutex::new(Vec::new()));
        let notify = Arc::new(Notify::new());
        let server = csms::ServerBuilder::<ferrowl_ocpp::V1_6>::new(
            csms::Config {
                host: "127.0.0.1".to_owned(),
                port: 0,
                timeout_ms: 2000,
                reconnect: true,
                basic_auth: None,
                tls: Default::default(),
            },
            ferrowl_ocpp::new_self_signed_cache(),
        )
        .spawn(
            RecordingCsms16 {
                calls: calls.clone(),
                notify: notify.clone(),
            },
            sink(),
        )
        .await
        .expect("server failed to bind");
        let addr = wait_until(
            "CSMS listener bind",
            std::time::Duration::from_millis(20),
            std::time::Duration::from_secs(10),
            || server.local_addr(),
        )
        .await;

        let mut v = client_view::<ferrowl_ocpp::V1_6>(OcppVersion::V1_6, addr.port());
        v.spec.auto_boot = Some(false);
        let handler = v.make_handler();
        v.backend
            .start(&v.spec, &v.device, &v.log, handler)
            .await
            .expect("start");
        wait_until(
            "client comes online",
            std::time::Duration::from_millis(20),
            std::time::Duration::from_secs(10),
            || v.backend.is_online().then_some(()),
        )
        .await;

        let scope = Scope::connector(1);
        let payload = v.state_payload("StartTransaction", scope);
        v.deferred.send = Some(("StartTransaction".to_string(), payload, scope));
        ModuleView::refresh(&mut v).await;

        tokio::time::timeout(std::time::Duration::from_secs(5), notify.notified())
            .await
            .expect("StatusNotification never sent");
        assert_eq!(
            *calls.lock(),
            vec![
                "StartTransaction".to_string(),
                "StatusNotification".to_string()
            ],
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    /// SC-R-082, SC-R-083 — a running client sim reads the status as it stands at each call through connect, CSMS loss and `:stop`, on one sim that is never restarted.
    async fn it_client_sim_reads_connection_status() {
        let server = csms::ServerBuilder::<ferrowl_ocpp::V1_6>::new(
            csms::Config {
                host: "127.0.0.1".to_owned(),
                port: 0,
                timeout_ms: 2000,
                reconnect: true,
                basic_auth: None,
                tls: Default::default(),
            },
            ferrowl_ocpp::new_self_signed_cache(),
        )
        .spawn(
            RecordingCsms16 {
                calls: Arc::new(Mutex::new(Vec::new())),
                notify: Arc::new(Notify::new()),
            },
            sink(),
        )
        .await
        .expect("server failed to bind");
        let addr = wait_until(
            "CSMS listener bind",
            std::time::Duration::from_millis(20),
            std::time::Duration::from_secs(10),
            || server.local_addr(),
        )
        .await;

        let mut v = client_view::<ferrowl_ocpp::V1_6>(OcppVersion::V1_6, addr.port());
        v.spec.timeout_ms = Some(200);
        v.spec.reconnect = Some(true);
        v.device.script_interval = 0.02;
        v.device.scripts = vec![crate::config::script::ScriptDef {
            trigger: None,
            name: "status".into(),
            code: r#"C_Log:Info("status=" .. C_OCPP:ConnectionStatus())"#.into(),
            enabled: true,
        }];
        v.start_sim();
        let handler = v.make_handler();
        v.backend
            .start(&v.spec, &v.device, &v.log, handler)
            .await
            .expect("start");

        async fn saw(v: &mut ClientView<ferrowl_ocpp::V1_6>, want: &str) -> Option<()> {
            v.refresh().await;
            v.script_log
                .read()
                .await
                .peek_n(crate::app::LOG_SIZE)
                .into_iter()
                .any(|(_, _, line)| line.contains(want))
                .then_some(())
        }
        async fn wait_for(v: &mut ClientView<ferrowl_ocpp::V1_6>, want: &'static str) {
            wait_until_async(
                want,
                std::time::Duration::from_millis(20),
                std::time::Duration::from_secs(15),
                async || saw(v, want).await,
            )
            .await;
        }

        wait_for(&mut v, "status=CONNECTED").await;
        server.terminate().await.expect("terminate CSMS");
        wait_for(&mut v, "status=RECONNECTING").await;

        v.handle_command("stop").await;
        wait_until_async(
            "lifecycle settles",
            std::time::Duration::from_millis(5),
            std::time::Duration::from_secs(10),
            async || {
                if !v.lifecycle_pending() {
                    return Some(());
                }
                v.refresh().await;
                None
            },
        )
        .await;
        wait_for(&mut v, "status=DISCONNECTED").await;

        let stopped = v
            .script_log
            .read()
            .await
            .peek_n(crate::app::LOG_SIZE)
            .into_iter()
            .any(|(_, _, line)| line.contains("stopped"));
        assert!(
            !stopped,
            "the sim must keep running across the status changes"
        );
        v.stop_sim();
    }

    /// CSMS handler answering every 2.0.1 action used by these tests and recording the ordered
    /// list of received action names into `calls`, notifying `notify` once `StatusNotification`
    /// lands.
    struct RecordingCsms201 {
        calls: Arc<Mutex<Vec<String>>>,
        notify: Arc<Notify>,
    }

    impl CsmsActionHandler<ferrowl_ocpp::V2_0_1> for RecordingCsms201 {
        async fn handle_call(
            &self,
            _conn: csms::ConnectionId,
            action: ferrowl_ocpp::Action201,
        ) -> Result<ferrowl_ocpp::Response201, ferrowl_ocpp::CallError> {
            use ferrowl_ocpp::{Action201, Response201};
            let name = match &action {
                Action201::TransactionEvent(_) => "TransactionEvent",
                Action201::StatusNotification(_) => "StatusNotification",
                _ => "Other",
            };
            self.calls.lock().push(name.to_string());
            if name == "StatusNotification" {
                self.notify.notify_one();
            }
            match action {
                Action201::TransactionEvent(_) => Ok(Response201::TransactionEvent(
                    serde_json::from_value(serde_json::json!({})).unwrap(),
                )),
                Action201::StatusNotification(_) => Ok(Response201::StatusNotification(
                    serde_json::from_value(serde_json::json!({})).unwrap(),
                )),
                _ => Err(ferrowl_ocpp::CallError::new(
                    ferrowl_ocpp::CallErrorCode::NotImplemented,
                    "unsupported",
                )),
            }
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    /// OC-R-122 — a RFID/operator-triggered `TransactionEvent(Started)` (2.0.1) is followed by a
    /// coupled `StatusNotification` reflecting the post-start connector status, in that order.
    async fn ut_transaction_event_started_couples_status_notification() {
        let calls = Arc::new(Mutex::new(Vec::new()));
        let notify = Arc::new(Notify::new());
        let server = csms::ServerBuilder::<ferrowl_ocpp::V2_0_1>::new(
            csms::Config {
                host: "127.0.0.1".to_owned(),
                port: 0,
                timeout_ms: 2000,
                reconnect: true,
                basic_auth: None,
                tls: Default::default(),
            },
            ferrowl_ocpp::new_self_signed_cache(),
        )
        .spawn(
            RecordingCsms201 {
                calls: calls.clone(),
                notify: notify.clone(),
            },
            sink(),
        )
        .await
        .expect("server failed to bind");
        let addr = wait_until(
            "CSMS listener bind",
            std::time::Duration::from_millis(20),
            std::time::Duration::from_secs(10),
            || server.local_addr(),
        )
        .await;

        let mut v = client_view::<ferrowl_ocpp::V2_0_1>(OcppVersion::V2_0_1, addr.port());
        v.spec.auto_boot = Some(false);
        let handler = v.make_handler();
        v.backend
            .start(&v.spec, &v.device, &v.log, handler)
            .await
            .expect("start");
        wait_until(
            "client comes online",
            std::time::Duration::from_millis(20),
            std::time::Duration::from_secs(10),
            || v.backend.is_online().then_some(()),
        )
        .await;

        let scope = Scope::evse(1, None);
        v.dispatch_lua_action(scope, "StartTransaction", serde_json::json!({}))
            .await;
        ModuleView::refresh(&mut v).await;

        tokio::time::timeout(std::time::Duration::from_secs(5), notify.notified())
            .await
            .expect("StatusNotification never sent");
        assert_eq!(
            *calls.lock(),
            vec![
                "TransactionEvent".to_string(),
                "StatusNotification".to_string()
            ],
        );
    }

    /// A view connected to a CSMS that records every Call. `timeout_ms` is the view's Call
    /// timeout.
    async fn connected_view<V: ClientVersion>(
        version: OcppVersion,
        fault: Fault,
        timeout_ms: Option<u64>,
    ) -> (csms::Server<V>, ClientView<V>, Calls)
    where
        V::Action: Clone,
    {
        let calls = Calls::default();
        let server = start_csms::<V>(calls.clone(), fault).await;
        let addr = wait_until(
            "CSMS listener bind",
            std::time::Duration::from_millis(20),
            std::time::Duration::from_secs(10),
            || server.local_addr(),
        )
        .await;
        let mut v = client_view::<V>(version, addr.port());
        v.spec.timeout_ms = timeout_ms;
        // These tests count the Calls of a stop, so the station must not boot by itself.
        v.spec.auto_boot = Some(false);
        let handler = v.make_handler();
        v.backend
            .start(&v.spec, &v.device, &v.log, handler)
            .await
            .expect("start");
        wait_until(
            "client comes online",
            std::time::Duration::from_millis(20),
            std::time::Duration::from_secs(10),
            || v.backend.is_online().then_some(()),
        )
        .await;
        (server, v, calls)
    }

    /// Wait for `count` Calls and return them.
    async fn received(calls: &Calls, count: usize) -> Vec<(String, serde_json::Value)> {
        wait_until(
            "the CSMS receives the Calls",
            std::time::Duration::from_millis(20),
            std::time::Duration::from_secs(5),
            || (calls.lock().len() >= count).then_some(()),
        )
        .await;
        calls.lock().clone()
    }

    fn names(calls: &[(String, serde_json::Value)]) -> Vec<&str> {
        calls.iter().map(|(name, _)| name.as_str()).collect()
    }

    /// Put connector 1 of a 1.6 station into a running transaction.
    fn charge_16(v: &ClientView<ferrowl_ocpp::V1_6>) {
        with_state_mut(&v.state, |s| {
            let c = s.connector_mut(1).expect("default connector");
            c.transaction_id = Some(42);
            c.status = "Charging".into();
        });
    }

    fn tx_16(v: &ClientView<ferrowl_ocpp::V1_6>) -> Option<i64> {
        with_state_mut(&v.state, |s| {
            s.connector_mut(1)
                .expect("default connector")
                .transaction_id
        })
    }

    /// Put connector 1 of a 2.x station into a running transaction.
    fn charge_2x<V: ClientVersion<Cs = CsState2x>>(v: &ClientView<V>) {
        with_state_mut(&v.state, |s| {
            let c = s.connector_mut(1).expect("default connector");
            c.transaction_id = Some("tx-1".into());
            c.status = "Occupied".into();
        });
    }

    async fn operator_stop_2x<V: ClientVersion<Cs = CsState2x>>(version: OcppVersion)
    where
        V::Action: Clone,
    {
        let (_server, mut v, calls) = connected_view::<V>(version, Fault::None, None).await;
        charge_2x(&v);
        let scope = Scope::evse(1, None);
        let payload = v.stop_event(scope).expect("a transaction runs");
        v.deferred.send = Some(("TransactionEvent".to_string(), payload, scope));
        ModuleView::refresh(&mut v).await;

        let calls = received(&calls, 2).await;
        assert_eq!(names(&calls), ["TransactionEvent", "StatusNotification"]);
        assert_eq!(calls[0].1["eventType"], "Ended");
        assert_eq!(calls[1].1["connectorStatus"], "Available");
    }

    /// OC-R-215 — a stop the operator sends is followed by a `StatusNotification`.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn it_operator_stop_couples_status_notification() {
        let (_server, mut v, calls) =
            connected_view::<ferrowl_ocpp::V1_6>(OcppVersion::V1_6, Fault::None, None).await;
        charge_16(&v);
        let scope = Scope::connector(1);
        let payload = v.state_payload("StopTransaction", scope);
        v.deferred.send = Some(("StopTransaction".to_string(), payload, scope));
        ModuleView::refresh(&mut v).await;

        let calls = received(&calls, 2).await;
        assert_eq!(names(&calls), ["StopTransaction", "StatusNotification"]);
        assert_eq!(calls[1].1["status"], "Available");

        operator_stop_2x::<ferrowl_ocpp::V2_0_1>(OcppVersion::V2_0_1).await;
        operator_stop_2x::<ferrowl_ocpp::V2_1>(OcppVersion::V2_1).await;
    }

    /// OC-R-215 — a stop a script sends is followed by a `StatusNotification`.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn it_script_stop_couples_status_notification() {
        let (_server, mut v, calls) =
            connected_view::<ferrowl_ocpp::V1_6>(OcppVersion::V1_6, Fault::None, None).await;
        charge_16(&v);
        v.dispatch_lua_action(
            Scope::connector(1),
            "StopTransaction",
            serde_json::json!({}),
        )
        .await;

        let calls = received(&calls, 2).await;
        assert_eq!(names(&calls), ["StopTransaction", "StatusNotification"]);
        assert_eq!(calls[1].1["status"], "Available");

        let (_server, mut v, calls) =
            connected_view::<ferrowl_ocpp::V2_0_1>(OcppVersion::V2_0_1, Fault::None, None).await;
        charge_2x(&v);
        v.dispatch_lua_action(
            Scope::evse(1, None),
            "StopTransaction",
            serde_json::json!({}),
        )
        .await;

        let calls = received(&calls, 2).await;
        assert_eq!(names(&calls), ["TransactionEvent", "StatusNotification"]);
        assert_eq!(calls[0].1["eventType"], "Ended");
        assert_eq!(calls[1].1["connectorStatus"], "Available");
    }

    /// OC-R-215 — an `Ended` the operator wrote is followed by the connector's current status and leaves
    /// the transaction running.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn it_handwritten_ended_keeps_transaction_and_reports_status() {
        let (_server, mut v, calls) =
            connected_view::<ferrowl_ocpp::V2_0_1>(OcppVersion::V2_0_1, Fault::None, None).await;
        charge_2x(&v);
        let scope = Scope::evse(1, None);
        let payload = serde_json::json!({
            "eventType": "Ended",
            "timestamp": "2026-01-01T00:00:00Z",
            "triggerReason": "StopAuthorized",
            "seqNo": 1,
            "transactionInfo": { "transactionId": "tx-1" },
        });
        v.deferred.send = Some(("TransactionEvent".to_string(), payload, scope));
        ModuleView::refresh(&mut v).await;

        let calls = received(&calls, 2).await;
        assert_eq!(names(&calls), ["TransactionEvent", "StatusNotification"]);
        assert_eq!(calls[1].1["connectorStatus"], "Occupied");
        with_state_mut(&v.state, |s| {
            let c = s.connector_mut(1).expect("default connector");
            assert_eq!(c.transaction_id.as_deref(), Some("tx-1"));
            assert_eq!(c.status, "Occupied");
        });
    }

    async fn failed_operator_stop(fault: Fault, timeout_ms: Option<u64>) {
        let (_server, mut v, calls) =
            connected_view::<ferrowl_ocpp::V1_6>(OcppVersion::V1_6, fault, timeout_ms).await;
        charge_16(&v);
        let scope = Scope::connector(1);
        let payload = v.state_payload("StopTransaction", scope);
        v.deferred.send = Some(("StopTransaction".to_string(), payload, scope));
        ModuleView::refresh(&mut v).await;

        let calls = received(&calls, 2).await;
        assert_eq!(names(&calls), ["StopTransaction", "StatusNotification"]);
        assert_eq!(calls[1].1["status"], "Charging");
        assert_eq!(tx_16(&v), Some(42));
    }

    /// OC-E-106 — a rejected stop is still followed by the connector's current status.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn it_rejected_operator_stop_reports_unchanged_status() {
        failed_operator_stop(Fault::Reject("StopTransaction"), None).await;
    }

    /// OC-E-106 — an unanswered stop is still followed by the connector's current status.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn it_unanswered_operator_stop_reports_unchanged_status() {
        failed_operator_stop(Fault::NoAnswer("StopTransaction"), Some(200)).await;
    }

    fn scripted_client_view<V: ClientVersion>(
        version: OcppVersion,
        port: u16,
        code: &str,
    ) -> ClientView<V> {
        let mut v = client_view::<V>(version, port);
        v.device.scripts = vec![crate::config::script::ScriptDef {
            trigger: None,
            name: "count".into(),
            code: code.into(),
            enabled: true,
        }];
        v.device.script_interval = 0.05;
        v.start_sim();
        v
    }

    fn model_of<V: ClientVersion>(v: &ClientView<V>) -> Option<u32> {
        match with_state(&v.state, |s| ClientFields::cs_get(s, "Model")) {
            Some(ferrowl_lua::module::ValueType::String(s)) => s.parse().ok(),
            _ => None,
        }
    }

    async fn script_lines(log: &crate::module::view::SharedLog) -> Vec<String> {
        log.read()
            .await
            .peek_n(crate::app::LOG_SIZE)
            .into_iter()
            .map(|(_, _, l)| l)
            .collect()
    }

    /// CL-R-048 — the client view exposes its script log for the headless drain.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn ut_client_view_exposes_its_script_log() {
        let v = client_view::<ferrowl_ocpp::V1_6>(OcppVersion::V1_6, 0);
        let l = v.script_log().expect("client view has a script log");
        assert!(Arc::ptr_eq(&l, &v.script_log));
    }

    /// SC-R-072, SC-R-073, SC-R-075 — an in-place edit leaves the running client sim, its globals
    /// and its `C_OCPP` field access untouched.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn ut_in_place_edit_keeps_client_sim_and_fields() {
        let guard = reserve_tcp_port();
        let port = guard.port();
        let _listener = guard.into_listener();
        let mut v = scripted_client_view::<ferrowl_ocpp::V1_6>(
            OcppVersion::V1_6,
            port,
            r#"n = (n or 0) + 1; C_OCPP:Set("Model", tostring(n)); C_OCPP:Get("Vendor")"#,
        );
        wait_until(
            "counter reaches 3",
            std::time::Duration::from_millis(10),
            std::time::Duration::from_secs(10),
            || model_of(&v).is_some_and(|m| m >= 3).then_some(()),
        )
        .await;
        let before = model_of(&v).unwrap_or(0);
        assert!(before >= 3, "counter never reached 3");

        let mut edited = v.spec.clone();
        edited.timeout_ms = Some(12_345);
        v.deferred.setup = Some((edited, String::new(), Vec::new()));
        v.refresh().await;
        assert_eq!(v.spec.timeout_ms, Some(12_345), "edit applied in place");

        let mut max = before;
        for _ in 0..30 {
            let m = model_of(&v).unwrap_or(0);
            assert!(
                m >= before,
                "counter dropped to {m} (before {before}): sim restarted"
            );
            max = max.max(m);
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert!(max > before, "counter stopped advancing");
        assert!(
            !script_lines(&v.script_log)
                .await
                .iter()
                .any(|l| l.contains("[sim]")),
            "field access errored after the edit"
        );
    }

    /// SC-R-074, SC-R-072 — a connector added through the client view's input is listed and
    /// reachable by the already-running sim on its next call.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn ut_connector_added_live_reaches_running_sim() {
        use crate::module::ocpp::client::lua_sim::ClientFields;
        let guard = reserve_tcp_port();
        let port = guard.port();
        let _listener = guard.into_listener();
        let probe = client_view::<ferrowl_ocpp::V1_6>(OcppVersion::V1_6, port);
        let k = with_state(&probe.state, |s| s.conns().len());
        let mut v = scripted_client_view::<ferrowl_ocpp::V1_6>(
            OcppVersion::V1_6,
            port,
            &format!(
                r#"if #C_OCPP:GetConnectors() > {k} then C_OCPP:Connector(5):Set("Power", 11) end"#
            ),
        );
        tokio::time::sleep(std::time::Duration::from_millis(150)).await;
        v.conn_input.state.set_input("5".into());
        v.add_connector();
        wait_until(
            "connector 5 Power set to 11.0 by the running sim",
            std::time::Duration::from_millis(10),
            std::time::Duration::from_secs(10),
            || {
                matches!(
                    with_state(&v.state, |s| s.conn_get(5, "Power")),
                    Some(ferrowl_lua::module::ValueType::Float(f)) if f == 11.0
                )
                .then_some(())
            },
        )
        .await;
    }

    /// SC-R-076, SC-E-044 — a version change stops the old sim and starts a fresh one (globals
    /// reset) on the replacement view.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn ut_version_change_restarts_client_sim_fresh() {
        let guard = reserve_tcp_port();
        let port = guard.port();
        let _listener = guard.into_listener();
        let mut v = scripted_client_view::<ferrowl_ocpp::V1_6>(
            OcppVersion::V1_6,
            port,
            r#"n = (n or 0) + 1; C_OCPP:Set("Model", tostring(n)); print(n)"#,
        );
        wait_until(
            "counter reaches 5",
            std::time::Duration::from_millis(10),
            std::time::Duration::from_secs(10),
            || model_of(&v).is_some_and(|m| m >= 5).then_some(()),
        )
        .await;
        let old_log = v.script_log.clone();

        let mut edited = v.spec.clone();
        edited.version = OcppVersion::V2_0_1;
        v.deferred.setup = Some((edited, String::new(), Vec::new()));
        v.refresh().await;
        let replacement = v
            .take_replacement()
            .expect("version change replaces the view");
        drop(v);

        let n = script_lines(&old_log).await.len();
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        assert_eq!(
            script_lines(&old_log).await.len(),
            n,
            "old sim still running"
        );

        let host = replacement.module_host().expect("host");
        let lua = mlua::Lua::new();
        let ud = host
            .ocpp_accessor(&lua, ferrowl_lua::module::OcppGuard::default())
            .expect("accessor")
            .expect("ocpp module");
        lua.globals().set("o", ud).expect("set");
        let first = wait_until(
            "fresh sim writes Model",
            std::time::Duration::from_millis(2),
            std::time::Duration::from_secs(10),
            || {
                let m: String = lua.load("return o:Get('Model')").eval().expect("get");
                m.parse::<u32>().ok()
            },
        )
        .await;
        assert!(
            first < 5,
            "globals survived the version change: first value {first}"
        );
    }

    fn set_charging_state<V: ClientVersion>(v: &ClientView<V>, name: &str)
    where
        V::Cs: crate::module::ocpp::client::lua_sim::ClientFields,
    {
        use crate::module::ocpp::client::lua_sim::ClientFields;
        with_state_mut(&v.state, |s| {
            assert!(s.conn_set(
                1,
                "Charging State",
                ferrowl_lua::module::ValueType::String(name.into())
            ));
        });
    }

    #[test]
    /// OC-R-207 — the raw-JSON send dialog opens with the selected connector's charging state.
    fn ut_json_dialog_template_prefills_selected_connector() {
        let v = client_view::<ferrowl_ocpp::V2_0_1>(OcppVersion::V2_0_1, 0);
        set_charging_state(&v, "SuspendedEV");
        let text = v.json_dialog_template("TransactionEvent", Scope::evse(1, None));
        let json: serde_json::Value = serde_json::from_str(&text).expect("template is JSON");
        assert_eq!(json["transactionInfo"]["chargingState"], "SuspendedEV");
    }

    #[test]
    /// OC-R-209 — a script's raw `TransactionEvent` carries the connector's charging state next to its overrides.
    fn ut_script_raw_transaction_event_carries_charging_state() {
        fn check<V: ClientVersion<Cs = CsState2x>>(version: OcppVersion) {
            let mut v = client_view::<V>(version, 0);
            charge_2x(&v);
            set_charging_state(&v, "EVConnected");
            let (name, payload) = v
                .lua_action_payload(
                    Scope::evse(1, Some(1)),
                    "TransactionEvent",
                    serde_json::json!({ "seqNo": 3 }),
                )
                .expect("the transaction runs")
                .expect("an event to send");
            assert_eq!(name, "TransactionEvent");
            assert_eq!(payload["transactionInfo"]["chargingState"], "EVConnected");
            assert_eq!(payload["seqNo"], 3);
        }
        check::<ferrowl_ocpp::V2_0_1>(OcppVersion::V2_0_1);
        check::<ferrowl_ocpp::V2_1>(OcppVersion::V2_1);
    }

    #[test]
    /// OC-E-101 — a `transactionInfo` override replaces the prefilled object and fails to decode.
    fn ut_script_transaction_info_override_fails_decode() {
        let mut v = client_view::<ferrowl_ocpp::V2_0_1>(OcppVersion::V2_0_1, 0);
        charge_2x(&v);
        let refused = v
            .lua_action_payload(
                Scope::evse(1, Some(1)),
                "TransactionEvent",
                serde_json::json!({ "transactionInfo": "x" }),
            )
            .expect_err("an object replaced by a string does not decode");
        assert!(refused.starts_with("invalid payload: "), "{refused}");
    }

    /// OC-E-098 — the charging state is kept while offline, and a `TransactionEvent` send fails as any offline send.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn ut_offline_charging_state_kept_and_send_fails() {
        use crate::module::ocpp::client::lua_sim::ClientFields;
        let mut v = client_view::<ferrowl_ocpp::V2_0_1>(OcppVersion::V2_0_1, 0);
        charge_2x(&v);
        set_charging_state(&v, "SuspendedEV");
        v.dispatch_lua_action(
            Scope::evse(1, Some(1)),
            "TransactionEvent",
            serde_json::json!({}),
        )
        .await;
        wait_until_async(
            "the offline send fails",
            std::time::Duration::from_millis(5),
            std::time::Duration::from_secs(5),
            async || {
                lines_of(&v.log)
                    .await
                    .iter()
                    .any(|(lvl, l)| {
                        *lvl == Level::Error && l.starts_with("TransactionEvent failed:")
                    })
                    .then_some(())
            },
        )
        .await;
        with_state(&v.state, |s| {
            assert!(matches!(
                s.conn_get(1, "Charging State"),
                Some(ferrowl_lua::module::ValueType::String(c)) if c == "SuspendedEV"
            ));
        });
    }

    enum BootReply {
        Answer(serde_json::Value),
        /// Answers with a `CallError`.
        Refuse,
        /// Answers only after 2 s.
        Silent,
    }

    /// Records every Call and answers boots from `boots`, then with `Accepted` and interval 300.
    #[derive(Clone, Default)]
    struct BootCsms {
        calls: Arc<Mutex<Vec<(String, serde_json::Value)>>>,
        boots: Arc<Mutex<std::collections::VecDeque<BootReply>>>,
        /// The connection of the latest Call, for a Call from the CSMS to the client.
        conn: Arc<Mutex<Option<csms::ConnectionId>>>,
        /// Runs before the answer to the next `StatusNotification`.
        on_status: Arc<Mutex<Option<Box<dyn FnOnce() + Send>>>>,
    }

    fn boot_body(status: &str, interval: u64) -> serde_json::Value {
        serde_json::json!({
            "currentTime": "2026-01-01T00:00:00Z",
            "interval": interval,
            "status": status,
        })
    }

    impl<V: ferrowl_ocpp::Version> CsmsActionHandler<V> for BootCsms {
        async fn handle_call(
            &self,
            conn: csms::ConnectionId,
            action: V::Action,
        ) -> Result<V::Response, ferrowl_ocpp::CallError> {
            let name = V::action_name(&action);
            *self.conn.lock() = Some(conn);
            if name == "StatusNotification"
                && let Some(hook) = self.on_status.lock().take()
            {
                hook();
            }
            let payload = V::encode_action(&action).expect("action encodes");
            self.calls.lock().push((name.to_string(), payload));
            let body = match name {
                "BootNotification" => {
                    let reply = self.boots.lock().pop_front();
                    match reply {
                        Some(BootReply::Answer(body)) => body,
                        Some(BootReply::Refuse) => {
                            return Err(ferrowl_ocpp::CallError::new(
                                ferrowl_ocpp::CallErrorCode::NotImplemented,
                                "refused",
                            ));
                        }
                        Some(BootReply::Silent) => {
                            tokio::time::sleep(std::time::Duration::from_secs(2)).await;
                            boot_body("Accepted", 300)
                        }
                        None => boot_body("Accepted", 300),
                    }
                }
                "Heartbeat" => serde_json::json!({ "currentTime": "2026-01-01T00:00:00Z" }),
                "StatusNotification" | "StopTransaction" | "MeterValues" | "TransactionEvent" => {
                    serde_json::json!({})
                }
                _ => {
                    return Err(ferrowl_ocpp::CallError::new(
                        ferrowl_ocpp::CallErrorCode::NotImplemented,
                        "unsupported",
                    ));
                }
            };
            Ok(V::decode_result(&action, body).expect("answer decodes"))
        }
    }

    async fn boot_server<V: ferrowl_ocpp::Version>(
        csms: BootCsms,
        port: u16,
    ) -> (csms::Server<V>, u16)
    where
        V::Action: Clone,
    {
        let server = csms::ServerBuilder::<V>::new(
            csms::Config {
                host: "127.0.0.1".to_owned(),
                port,
                timeout_ms: 2000,
                reconnect: true,
                basic_auth: None,
                tls: Default::default(),
            },
            ferrowl_ocpp::new_self_signed_cache(),
        )
        .spawn(csms, sink())
        .await
        .expect("server failed to bind");
        let addr = wait_until(
            "CSMS listener bind",
            std::time::Duration::from_millis(20),
            std::time::Duration::from_secs(10),
            || server.local_addr(),
        )
        .await;
        (server, addr.port())
    }

    async fn connect<V: ClientVersion>(v: &mut ClientView<V>) {
        let handler = v.make_handler();
        v.backend
            .start(&v.spec, &v.device, &v.log, handler)
            .await
            .expect("start");
        wait_until(
            "client comes online",
            std::time::Duration::from_millis(20),
            std::time::Duration::from_secs(10),
            || v.backend.is_online().then_some(()),
        )
        .await;
    }

    fn count_calls(csms: &BootCsms, name: &str) -> usize {
        csms.calls.lock().iter().filter(|(n, _)| n == name).count()
    }

    fn registration_label<V: ClientVersion>(v: &ClientView<V>) -> &'static str {
        v.with_state(|s| s.registration().label())
    }

    async fn wait_label<V: ClientVersion>(v: &ClientView<V>, label: &'static str) {
        wait_until(
            label,
            std::time::Duration::from_millis(20),
            std::time::Duration::from_secs(10),
            || (registration_label(v) == label).then_some(()),
        )
        .await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    /// OC-R-225, OC-R-229 — a script's and an operator's boot answer set the registration status,
    /// which is `None` before the first answer and after the connection is gone.
    async fn ut_manual_boot_answer_updates_registration() {
        async fn check<V: ClientVersion>(version: OcppVersion)
        where
            V::Action: Clone,
        {
            let csms = BootCsms::default();
            csms.boots.lock().extend([
                BootReply::Answer(boot_body("Rejected", 300)),
                BootReply::Answer(boot_body("Accepted", 300)),
            ]);
            let (_server, port) = boot_server::<V>(csms.clone(), 0).await;
            let mut v = client_view::<V>(version, port);
            v.spec.auto_boot = Some(false);
            connect(&mut v).await;
            assert_eq!(registration_label(&v), "None");

            v.dispatch_lua_action(Scope::CS, "BootNotification", serde_json::json!({}))
                .await;
            wait_label(&v, "Rejected").await;

            let payload = v.state_payload("BootNotification", Scope::CS);
            v.deferred.send = Some(("BootNotification".into(), payload, Scope::CS));
            ModuleView::refresh(&mut v).await;
            wait_label(&v, "Accepted").await;

            v.backend.stop().await.expect("stop");
            wait_label(&v, "None").await;
        }
        check::<ferrowl_ocpp::V1_6>(OcppVersion::V1_6).await;
        check::<ferrowl_ocpp::V2_0_1>(OcppVersion::V2_0_1).await;
        check::<ferrowl_ocpp::V2_1>(OcppVersion::V2_1).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    /// OC-R-225, OC-R-060 — a boot sent while the dial is in flight goes out on the connection
    /// that follows, and its answer sets the registration status and the cadence.
    async fn ut_boot_sent_during_the_dial_is_answered() {
        let csms = BootCsms::default();
        let (_server, port) = boot_server::<ferrowl_ocpp::V1_6>(csms.clone(), 0).await;
        // Holds the websocket handshake back, so the dial stays in flight.
        let proxy = reserve_tcp_port().into_listener();
        proxy.set_nonblocking(true).expect("nonblocking");
        let proxy = tokio::net::TcpListener::from_std(proxy).expect("proxy listens");
        let proxy_port = proxy.local_addr().expect("bound").port();
        let mut v = client_view::<ferrowl_ocpp::V1_6>(OcppVersion::V1_6, proxy_port);
        let handler = v.make_handler();
        v.backend
            .start(&v.spec, &v.device, &v.log, handler)
            .await
            .expect("start");
        let (mut client, _) = proxy.accept().await.expect("client dials");

        v.dispatch_lua_action(Scope::CS, "BootNotification", serde_json::json!({}))
            .await;
        assert!(!v.backend.is_online());
        tokio::spawn(async move {
            let mut server = tokio::net::TcpStream::connect(("127.0.0.1", port))
                .await
                .expect("CSMS reachable");
            let _ = tokio::io::copy_bidirectional(&mut client, &mut server).await;
        });

        wait_label(&v, "Accepted").await;
        assert_eq!(
            v.with_state(|s| s.registration().heartbeat_secs()),
            Some(300)
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    /// OC-E-078, OC-R-060 — an `Accepted` answer with interval 0 sends Heartbeat every 30 s.
    async fn it_accepted_zero_interval_gives_a_30_s_heartbeat() {
        use crate::module::ocpp::client::registration::RegistrationStatus;
        let csms = BootCsms::default();
        let (_server, port) = boot_server::<ferrowl_ocpp::V1_6>(csms.clone(), 0).await;
        let mut v = client_view::<ferrowl_ocpp::V1_6>(OcppVersion::V1_6, port);
        v.spec.auto_boot = Some(false);
        connect(&mut v).await;
        v.with_state_mut(|s| {
            let connection = s.registration().connection();
            s.registration_mut().answered(
                connection,
                BootAnswer {
                    status: RegistrationStatus::Accepted,
                    interval_secs: Some(1),
                },
                Instant::now(),
            );
            let zero = BootAnswer::from_response(&boot_body("Accepted", 0)).expect("answer");
            s.registration_mut()
                .answered(connection, zero, Instant::now());
        });

        for _ in 0..299 {
            ModuleView::refresh(&mut v).await;
        }
        // Still counting: no tick so far reached the cadence and sent a Heartbeat.
        assert_eq!(v.runtime.heartbeat_tick, 299);
        ModuleView::refresh(&mut v).await;
        assert_eq!(v.runtime.heartbeat_tick, 0);
        wait_until(
            "the Heartbeat",
            std::time::Duration::from_millis(20),
            std::time::Duration::from_secs(10),
            || (count_calls(&csms, "Heartbeat") == 1).then_some(()),
        )
        .await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    /// OC-R-226 — a running script reads the value the client view shows.
    async fn it_script_reads_registration_status() {
        use crate::module::ocpp::client::registration::RegistrationStatus;
        let mut v = scripted_client_view::<ferrowl_ocpp::V1_6>(
            OcppVersion::V1_6,
            0,
            r#"C_Log:Info("reg=" .. C_OCPP:Get("Registration Status"))"#,
        );
        async fn wait_line(log: &crate::module::view::SharedLog, want: &'static str) {
            wait_until_async(
                want,
                std::time::Duration::from_millis(20),
                std::time::Duration::from_secs(15),
                async || {
                    script_lines(log)
                        .await
                        .iter()
                        .any(|l| l.contains(want))
                        .then_some(())
                },
            )
            .await;
        }
        wait_line(&v.script_log, "reg=None").await;
        v.with_state_mut(|s| {
            s.registration_mut().connected(Instant::now());
            let connection = s.registration().connection();
            s.registration_mut().answered(
                connection,
                BootAnswer {
                    status: RegistrationStatus::Accepted,
                    interval_secs: None,
                },
                Instant::now(),
            );
        });
        wait_line(&v.script_log, "reg=Accepted").await;
        let rows = v.with_state(|s| s.cs_state_rows());
        let row = rows.iter().find(|r| r.name == "Registration Status");
        assert_eq!(row.map(|r| r.value.as_str()), Some("Accepted"));
        v.stop_sim();
    }

    fn assert_addressed_connector<V>(version: OcppVersion)
    where
        V: ClientVersion<Cs = crate::module::ocpp::client::v2_0_1::state::CsState>,
    {
        let mut v = client_view::<V>(version, 0);
        v.with_state_mut(|s| {
            s.connectors.clear();
            s.add_connector(1, 1);
            s.add_connector(1, 2);
            s.connectors[1].status = "Faulted".into();
            s.connectors[1].soc = 77.0;
        });
        let second = v.with_state(|s| ClientFields::conn_scope(s, 2));

        let (_, status) = v
            .lua_action_payload(second, "StatusNotification", serde_json::json!({}))
            .unwrap()
            .unwrap();
        assert_eq!(status["connectorId"], 2);
        assert_eq!(status["connectorStatus"], "Faulted");

        let (_, meter) = v
            .lua_action_payload(second, "MeterValues", serde_json::json!({}))
            .unwrap()
            .unwrap();
        let sampled = meter["meterValue"][0]["sampledValue"].as_array().unwrap();
        assert!(
            sampled
                .iter()
                .any(|x| x["measurand"] == "SoC" && x["value"] == 77.0),
            "{sampled:?}"
        );

        let (_, first) = v
            .lua_action_payload(
                Scope::evse(1, None),
                "StatusNotification",
                serde_json::json!({}),
            )
            .unwrap()
            .unwrap();
        assert_eq!(first["connectorId"], 1);
        assert_eq!(first["connectorStatus"], "Available");
    }

    /// OC-E-114 — on a 2.x EVSE with several connectors, a script's `StatusNotification` and
    /// `MeterValues` for one connector report that connector
    #[test]
    fn ut_script_send_reports_the_named_connector() {
        assert_addressed_connector::<ferrowl_ocpp::V2_0_1>(OcppVersion::V2_0_1);
        assert_addressed_connector::<ferrowl_ocpp::V2_1>(OcppVersion::V2_1);
    }

    /// Refreshes the view every 5 ms until `done`, as the app's tick drives it.
    async fn drive<V: ClientVersion>(
        v: &mut ClientView<V>,
        what: &str,
        mut done: impl FnMut(&ClientView<V>) -> bool,
    ) {
        wait_until_async(
            what,
            std::time::Duration::from_millis(5),
            std::time::Duration::from_secs(15),
            async || {
                ModuleView::refresh(v).await;
                done(v).then_some(())
            },
        )
        .await;
    }

    async fn drive_for<V: ClientVersion>(v: &mut ClientView<V>, ticks: u32) {
        for _ in 0..ticks {
            ModuleView::refresh(v).await;
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
    }

    async fn drive_until_line<V: ClientVersion>(v: &mut ClientView<V>, start: &'static str) {
        wait_until_async(
            start,
            std::time::Duration::from_millis(5),
            std::time::Duration::from_secs(15),
            async || {
                ModuleView::refresh(v).await;
                lines_of(&v.log)
                    .await
                    .iter()
                    .any(|(_, l)| l.starts_with(start))
                    .then_some(())
            },
        )
        .await;
    }

    fn boot_due_in<V: ClientVersion>(v: &mut ClientView<V>, secs: u64) -> bool {
        let at = Instant::now() + std::time::Duration::from_secs(secs);
        v.with_state_mut(|s| s.registration_mut().take_due_boot(at))
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    /// OC-R-221, OC-R-223, OC-R-227, OC-R-229 — with the switch on a station boots once per
    /// connection, and again after the connection returns.
    async fn it_client_boots_after_every_connection() {
        async fn check<V: ClientVersion>(version: OcppVersion)
        where
            V::Action: Clone,
        {
            let port = reserve_tcp_port().release();
            let first = BootCsms::default();
            let (server, _) = boot_server::<V>(first.clone(), port).await;
            let mut v = client_view::<V>(version, port);
            assert_eq!(v.spec.auto_boot, None);
            connect(&mut v).await;
            drive(&mut v, "the boot is accepted", |v| {
                registration_label(v) == "Accepted"
            })
            .await;
            drive_for(&mut v, 50).await;
            assert_eq!(count_calls(&first, "BootNotification"), 1);

            server.terminate().await.expect("terminate CSMS");
            drive(&mut v, "the connection is gone", |v| {
                registration_label(v) == "None"
            })
            .await;
            let second = BootCsms::default();
            let (_server, _) = boot_server::<V>(second.clone(), port).await;
            drive(&mut v, "the boot on the new connection", |v| {
                count_calls(&second, "BootNotification") == 1 && registration_label(v) == "Accepted"
            })
            .await;
        }
        check::<ferrowl_ocpp::V1_6>(OcppVersion::V1_6).await;
        check::<ferrowl_ocpp::V2_0_1>(OcppVersion::V2_0_1).await;
        check::<ferrowl_ocpp::V2_1>(OcppVersion::V2_1).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    /// OC-R-222 — a `Pending` or `Rejected` boot is repeated after the answer's interval.
    async fn it_client_retries_a_deferred_boot() {
        let csms = BootCsms::default();
        csms.boots.lock().extend([
            BootReply::Answer(boot_body("Pending", 1)),
            BootReply::Answer(boot_body("Rejected", 1)),
        ]);
        let (_server, port) = boot_server::<ferrowl_ocpp::V1_6>(csms.clone(), 0).await;
        let mut v = client_view::<ferrowl_ocpp::V1_6>(OcppVersion::V1_6, port);
        connect(&mut v).await;
        let mut arrivals = Vec::new();
        drive(&mut v, "the third boot is accepted", |v| {
            if count_calls(&csms, "BootNotification") > arrivals.len() {
                arrivals.push(Instant::now());
            }
            arrivals.len() == 3 && registration_label(v) == "Accepted"
        })
        .await;
        for pair in arrivals.windows(2) {
            let gap = pair[1] - pair[0];
            assert!(gap >= std::time::Duration::from_millis(900), "{gap:?}");
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    /// OC-E-110, OC-E-108 — a refused or unanswered automatic boot leaves the status and is
    /// repeated after 30 s.
    async fn it_failed_automatic_boot_is_retried_after_30_s() {
        for (reply, timeout_ms) in [(BootReply::Refuse, None), (BootReply::Silent, Some(200))] {
            let csms = BootCsms::default();
            csms.boots.lock().push_back(reply);
            let (_server, port) = boot_server::<ferrowl_ocpp::V1_6>(csms.clone(), 0).await;
            let mut v = client_view::<ferrowl_ocpp::V1_6>(OcppVersion::V1_6, port);
            v.spec.timeout_ms = timeout_ms;
            connect(&mut v).await;
            drive_until_line(&mut v, "BootNotification failed").await;
            assert_eq!(registration_label(&v), "None");
            assert!(!boot_due_in(&mut v, 25));
            assert!(boot_due_in(&mut v, 31));
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    /// OC-E-110, OC-E-109 — a failed manual boot leaves the status and the time of the next
    /// automatic boot.
    async fn it_failed_manual_boot_keeps_the_retry_time() {
        let csms = BootCsms::default();
        csms.boots.lock().extend([
            BootReply::Answer(boot_body("Pending", 10)),
            BootReply::Refuse,
            BootReply::Refuse,
        ]);
        let (_server, port) = boot_server::<ferrowl_ocpp::V1_6>(csms.clone(), 0).await;
        let mut v = client_view::<ferrowl_ocpp::V1_6>(OcppVersion::V1_6, port);
        connect(&mut v).await;
        drive(&mut v, "the boot is deferred", |v| {
            registration_label(v) == "Pending"
        })
        .await;
        v.dispatch_lua_action(Scope::CS, "BootNotification", serde_json::json!({}))
            .await;
        drive_until_line(&mut v, "BootNotification failed").await;
        assert_eq!(registration_label(&v), "Pending");
        assert!(!boot_due_in(&mut v, 5));
        assert!(boot_due_in(&mut v, 11));

        // No boot time is set now, so a refused manual boot must not schedule one.
        v.dispatch_lua_action(Scope::CS, "BootNotification", serde_json::json!({}))
            .await;
        wait_until_async(
            "the second refusal",
            std::time::Duration::from_millis(5),
            std::time::Duration::from_secs(15),
            async || {
                let lines = lines_of(&v.log).await;
                let failed = lines
                    .iter()
                    .filter(|(_, l)| l.starts_with("BootNotification failed"));
                (failed.count() == 2).then_some(())
            },
        )
        .await;
        assert!(!boot_due_in(&mut v, 3600));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    /// OC-R-219 — with the switch off no boot is sent by itself, not even after a `Pending`
    /// answer to a manual boot.
    async fn it_switch_off_sends_no_boot() {
        let csms = BootCsms::default();
        csms.boots
            .lock()
            .push_back(BootReply::Answer(boot_body("Pending", 1)));
        let (_server, port) = boot_server::<ferrowl_ocpp::V1_6>(csms.clone(), 0).await;
        let mut v = client_view::<ferrowl_ocpp::V1_6>(OcppVersion::V1_6, port);
        v.spec.auto_boot = Some(false);
        connect(&mut v).await;
        drive_for(&mut v, 50).await;
        assert_eq!(count_calls(&csms, "BootNotification"), 0);

        v.dispatch_lua_action(Scope::CS, "BootNotification", serde_json::json!({}))
            .await;
        drive(&mut v, "the boot is deferred", |v| {
            registration_label(v) == "Pending"
        })
        .await;
        let until = Instant::now() + std::time::Duration::from_millis(1500);
        drive(&mut v, "1.5 s pass", |_| Instant::now() >= until).await;
        assert_eq!(count_calls(&csms, "BootNotification"), 1);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    /// OC-R-227, OC-R-219 — an edit that switches the automatic boot off restarts the client
    /// without a boot, and `:write-device` saves the switch.
    async fn it_edit_switches_the_automatic_boot_off() {
        let csms = BootCsms::default();
        let (_server, port) = boot_server::<ferrowl_ocpp::V1_6>(csms.clone(), 0).await;
        let mut v = client_view::<ferrowl_ocpp::V1_6>(OcppVersion::V1_6, port);
        connect(&mut v).await;
        drive(&mut v, "the boot is accepted", |v| {
            registration_label(v) == "Accepted"
        })
        .await;

        let mut edited = v.spec.clone();
        edited.auto_boot = Some(false);
        v.deferred.setup = Some((edited, String::new(), Vec::new()));
        drive_until_line(&mut v, "Settings updated").await;
        drive(&mut v, "the client is online again", |v| {
            v.backend.is_online() && !v.lifecycle_pending()
        })
        .await;
        drive_for(&mut v, 50).await;
        assert_eq!(count_calls(&csms, "BootNotification"), 1);

        let dir = ferrowl_test_support::reserve_temp_dir("ferrowl_ocpp_auto_boot_off");
        let path = dir.join("device.toml");
        let path = path.to_str().unwrap();
        v.save_device_to(path);
        let text = std::fs::read_to_string(path).expect("read saved device file");
        assert!(text.contains("auto_boot = false"), "{text}");
    }

    async fn refresh_times<V: ClientVersion>(v: &mut ClientView<V>, ticks: u32) {
        for _ in 0..ticks {
            ModuleView::refresh(v).await;
        }
    }

    async fn wait_calls(csms: &BootCsms, name: &'static str, count: usize) {
        wait_until(
            name,
            std::time::Duration::from_millis(5),
            std::time::Duration::from_secs(10),
            || (count_calls(csms, name) >= count).then_some(()),
        )
        .await;
    }

    fn payloads(csms: &BootCsms, name: &str) -> Vec<serde_json::Value> {
        csms.calls
            .lock()
            .iter()
            .filter(|(n, _)| n == name)
            .map(|(_, p)| p.clone())
            .collect()
    }

    /// Connects `v` to a CSMS that accepts, and asserts one `StatusNotification` per connector,
    /// logged under the connector's own scope.
    async fn status_round<V: ClientVersion>(
        v: &mut ClientView<V>,
        csms: &BootCsms,
        connectors: usize,
    ) -> Vec<serde_json::Value>
    where
        V::Action: Clone,
    {
        let (_server, port) = boot_server::<V>(csms.clone(), 0).await;
        v.spec.port = port;
        connect(v).await;
        drive(v, "every connector is reported", |v| {
            registration_label(v) == "Accepted"
                && count_calls(csms, "StatusNotification") >= connectors
        })
        .await;
        drive_for(v, 50).await;

        let expected: Vec<Scope> =
            v.with_state(|s| (0..connectors).map(|i| V::scope_of(s, i)).collect());
        let logged: Vec<Scope> = v
            .backend
            .messages_handle()
            .read()
            .await
            .iter()
            .filter(|m| m.name == "StatusNotification" && m.direction == Dir::Out)
            .map(|m| m.scope)
            .collect();
        assert_eq!(logged, expected);
        payloads(csms, "StatusNotification")
    }

    async fn assert_status_per_evse_connector<V>(version: OcppVersion)
    where
        V: ClientVersion<Cs = crate::module::ocpp::client::v2_0_1::state::CsState>,
        V::Action: Clone,
    {
        let mut v = client_view::<V>(version, 0);
        v.with_state_mut(|s| {
            s.connectors.clear();
            s.add_connector(1, 1);
            s.add_connector(1, 2);
            s.add_connector(2, 3);
            s.connectors[1].status = "Faulted".into();
            s.connectors[2].status = "Reserved".into();
        });
        let sent: Vec<_> = status_round(&mut v, &BootCsms::default(), 3)
            .await
            .iter()
            .map(|p| {
                (
                    p["evseId"].clone(),
                    p["connectorId"].clone(),
                    p["connectorStatus"].clone(),
                )
            })
            .collect();
        assert_eq!(
            sent,
            [
                (1.into(), 1.into(), "Available".into()),
                (1.into(), 2.into(), "Faulted".into()),
                (2.into(), 3.into(), "Reserved".into()),
            ]
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    /// OC-R-224, OC-E-113 — after `Accepted` every connector is reported once with its own status,
    /// also each connector of a 2.x EVSE that has several.
    async fn it_accepted_boot_reports_every_connector() {
        assert_status_per_evse_connector::<ferrowl_ocpp::V2_0_1>(OcppVersion::V2_0_1).await;
        assert_status_per_evse_connector::<ferrowl_ocpp::V2_1>(OcppVersion::V2_1).await;

        let mut v = client_view::<ferrowl_ocpp::V1_6>(OcppVersion::V1_6, 0);
        v.with_state_mut(|s| {
            s.connectors.clear();
            s.add_connector(1);
            s.add_connector(2);
            s.connectors[1].status = "Faulted".into();
        });
        let sent: Vec<_> = status_round(&mut v, &BootCsms::default(), 2)
            .await
            .iter()
            .map(|p| (p["connectorId"].clone(), p["status"].clone()))
            .collect();
        assert_eq!(
            sent,
            [(1.into(), "Available".into()), (2.into(), "Faulted".into())]
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    /// OC-R-220, OC-R-060, OC-R-061 — no automatic `Heartbeat` or `MeterValues` before
    /// `Accepted`, an operator's send goes out, and the first `Heartbeat` follows one interval
    /// after `Accepted`.
    async fn it_automatic_sends_wait_for_accepted() {
        let csms = BootCsms::default();
        csms.boots.lock().extend([
            BootReply::Answer(boot_body("Pending", 60)),
            BootReply::Answer(boot_body("Accepted", 1)),
        ]);
        let (_server, port) = boot_server::<ferrowl_ocpp::V1_6>(csms.clone(), 0).await;
        let mut v = client_view::<ferrowl_ocpp::V1_6>(OcppVersion::V1_6, port);
        v.with_state_mut(|s| s.connectors[0].transaction_id = Some(1));
        connect(&mut v).await;
        drive(&mut v, "the boot is deferred", |v| {
            registration_label(v) == "Pending"
        })
        .await;

        // More than the 300 ticks of the 30 s fallback cadence.
        refresh_times(&mut v, 301).await;
        let payload = v.state_payload("StatusNotification", Scope::connector(1));
        v.deferred.send = Some(("StatusNotification".into(), payload, Scope::connector(1)));
        ModuleView::refresh(&mut v).await;
        wait_calls(&csms, "StatusNotification", 1).await;
        assert_eq!(count_calls(&csms, "Heartbeat"), 0);
        assert_eq!(count_calls(&csms, "MeterValues"), 0);

        v.dispatch_lua_action(Scope::CS, "BootNotification", serde_json::json!({}))
            .await;
        wait_label(&v, "Accepted").await;
        refresh_times(&mut v, 9).await;
        assert_eq!(v.runtime.heartbeat_tick, 9);
        assert_eq!(count_calls(&csms, "Heartbeat"), 0);
        ModuleView::refresh(&mut v).await;
        assert_eq!(v.runtime.heartbeat_tick, 0);
        wait_calls(&csms, "Heartbeat", 1).await;
        refresh_times(&mut v, 50).await;
        wait_calls(&csms, "MeterValues", 1).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    /// OC-R-225, OC-R-220, OC-R-222 — a `Rejected` manual boot stops the heartbeats until the
    /// client's own next boot is accepted.
    async fn it_rejected_manual_boot_stops_heartbeats() {
        let csms = BootCsms::default();
        csms.boots.lock().extend([
            BootReply::Answer(boot_body("Accepted", 1)),
            BootReply::Answer(boot_body("Rejected", 1)),
        ]);
        let (_server, port) = boot_server::<ferrowl_ocpp::V1_6>(csms.clone(), 0).await;
        let mut v = client_view::<ferrowl_ocpp::V1_6>(OcppVersion::V1_6, port);
        connect(&mut v).await;
        drive(&mut v, "the first Heartbeat", |_| {
            count_calls(&csms, "Heartbeat") >= 1
        })
        .await;

        let payload = v.state_payload("BootNotification", Scope::CS);
        v.deferred.send = Some(("BootNotification".into(), payload, Scope::CS));
        ModuleView::refresh(&mut v).await;
        wait_label(&v, "Rejected").await;
        // Lets a Heartbeat sent before the answer reach the CSMS.
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        let before = count_calls(&csms, "Heartbeat");
        refresh_times(&mut v, 9).await;
        assert_eq!(v.runtime.heartbeat_tick, 0);
        assert_eq!(count_calls(&csms, "Heartbeat"), before);

        drive(&mut v, "the client's own boot is accepted", |v| {
            count_calls(&csms, "BootNotification") == 3 && registration_label(v) == "Accepted"
        })
        .await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    /// OC-R-224, OC-R-219, OC-R-220 — with the switch off heartbeats run without a boot, and an
    /// accepted manual boot reports no connector.
    async fn it_switch_off_keeps_todays_sending() {
        let csms = BootCsms::default();
        let (_server, port) = boot_server::<ferrowl_ocpp::V1_6>(csms.clone(), 0).await;
        let mut v = client_view::<ferrowl_ocpp::V1_6>(OcppVersion::V1_6, port);
        v.spec.auto_boot = Some(false);
        connect(&mut v).await;
        refresh_times(&mut v, 301).await;
        wait_calls(&csms, "Heartbeat", 1).await;
        assert_eq!(count_calls(&csms, "BootNotification"), 0);

        v.dispatch_lua_action(Scope::CS, "BootNotification", serde_json::json!({}))
            .await;
        wait_label(&v, "Accepted").await;
        drive_for(&mut v, 50).await;
        assert_eq!(count_calls(&csms, "StatusNotification"), 0);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    /// OC-R-224 — each `StatusNotification` of the round after `Accepted` reports the connector as
    /// it is when sent, and a connector removed during the round gets none.
    async fn it_status_round_reports_the_current_status() {
        let csms = BootCsms::default();
        let (_server, port) = boot_server::<ferrowl_ocpp::V1_6>(csms.clone(), 0).await;
        let mut v = client_view::<ferrowl_ocpp::V1_6>(OcppVersion::V1_6, port);
        v.with_state_mut(|s| {
            s.connectors.clear();
            s.add_connector(1);
            s.add_connector(2);
            s.add_connector(3);
        });
        let state = v.state.clone();
        *csms.on_status.lock() = Some(Box::new(move || {
            with_state_mut(&state, |s| {
                s.connectors[1].status = "Faulted".into();
                s.connectors.pop();
            });
        }));
        connect(&mut v).await;
        drive(&mut v, "the round starts", |_| {
            count_calls(&csms, "StatusNotification") >= 2
        })
        .await;
        drive_for(&mut v, 50).await;

        let sent: Vec<_> = payloads(&csms, "StatusNotification")
            .iter()
            .map(|p| (p["connectorId"].clone(), p["status"].clone()))
            .collect();
        assert_eq!(
            sent,
            [(1.into(), "Available".into()), (2.into(), "Faulted".into())]
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    /// OC-E-115, OC-R-220 — before `Accepted` a remote stop, a reset, an operator's stop and a
    /// script's stop still transmit the stop message and its `StatusNotification`, and no
    /// `Heartbeat` or `MeterValues` goes out.
    async fn it_stops_are_reported_before_accepted() {
        use ferrowl_ocpp::{V1_6, Version};

        let csms = BootCsms::default();
        csms.boots
            .lock()
            .push_back(BootReply::Answer(boot_body("Pending", 60)));
        let (server, port) = boot_server::<V1_6>(csms.clone(), 0).await;
        let mut v = client_view::<V1_6>(OcppVersion::V1_6, port);
        connect(&mut v).await;
        drive(&mut v, "the boot is deferred", |v| {
            registration_label(v) == "Pending"
        })
        .await;

        enum Stop {
            Csms(&'static str, serde_json::Value),
            Operator,
            Script,
        }
        let stops = [
            Stop::Csms(
                "RemoteStopTransaction",
                serde_json::json!({ "transactionId": 42 }),
            ),
            Stop::Csms("Reset", serde_json::json!({ "type": "Soft" })),
            Stop::Operator,
            Stop::Script,
        ];
        let by_hand = serde_json::json!({
            "meterStop": 0,
            "timestamp": "2026-01-01T00:00:00Z",
            "transactionId": 42,
        });
        for (done, stop) in stops.into_iter().enumerate() {
            v.with_state_mut(|s| s.connectors[0].transaction_id = Some(42));
            let scope = Scope::connector(1);
            match stop {
                Stop::Csms(name, payload) => {
                    let conn = csms.conn.lock().expect("the station has called");
                    let action = V1_6::decode_call(name, payload).expect("action decodes");
                    server.call(conn, action).await.expect("client answers");
                }
                Stop::Operator => {
                    v.deferred.send = Some(("StopTransaction".into(), by_hand.clone(), scope));
                }
                Stop::Script => {
                    v.dispatch_lua_action(scope, "StopTransaction", by_hand.clone())
                        .await;
                }
            }
            drive(&mut v, "the stop is reported", |_| {
                count_calls(&csms, "StopTransaction") == done + 1
                    && count_calls(&csms, "StatusNotification") == done + 1
            })
            .await;
        }

        // A live transaction, so that only the hold-back keeps `MeterValues` from going out.
        v.with_state_mut(|s| s.connectors[0].transaction_id = Some(42));
        // More than the 300 ticks of the 30 s fallback cadence.
        refresh_times(&mut v, 301).await;
        assert_eq!(registration_label(&v), "Pending");
        assert_eq!(count_calls(&csms, "Heartbeat"), 0);
        assert_eq!(count_calls(&csms, "MeterValues"), 0);
    }

    /// OC-E-149 — a message that finds the queue full is logged as a failed send.
    #[tokio::test]
    async fn ut_message_on_a_full_queue_is_logged() {
        let mut v = client_view::<ferrowl_ocpp::V1_6>(OcppVersion::V1_6, 0);
        let _rx = v.backend.queue_for_test();
        for _ in 0..33 {
            v.runtime.action_queue.lock().push_back((
                Scope::CS,
                "Heartbeat".to_string(),
                serde_json::json!({}),
            ));
        }
        ModuleView::refresh(&mut v).await;

        let line = "Heartbeat failed: too many unsent messages";
        let log = v.log.clone();
        wait_until_async(
            "the full queue is logged",
            std::time::Duration::from_millis(5),
            std::time::Duration::from_secs(10),
            async || {
                let lines = lines_of(&log).await;
                lines
                    .contains(&(Level::Error, line.to_string()))
                    .then_some(())
            },
        )
        .await;
        assert_eq!(count(&lines_of(&v.log).await, line), 1);
    }

    /// The Calls waiting in the queue. Their replies stay open, so no send ends.
    fn queued<V: ClientVersion>(
        rx: &mut tokio::sync::mpsc::Receiver<ferrowl_ocpp::cs::Command<V>>,
    ) -> (Vec<(String, serde_json::Value)>, Vec<impl Sized>) {
        let mut calls = Vec::new();
        let mut replies = Vec::new();
        while let Ok(command) = rx.try_recv() {
            if let ferrowl_ocpp::cs::Command::SendActionAwait(action, reply) = command {
                let name = V::action_name(&action).to_string();
                let payload = V::encode_action(&action).expect("action encodes");
                calls.push((name, payload));
                replies.push(reply);
            }
        }
        (calls, replies)
    }

    async fn assert_2x_calls_are_queued_in_order<V: ClientVersion>(version: OcppVersion) {
        let mut v = client_view::<V>(version, 0);
        let mut rx = v.backend.queue_for_test();
        for name in ["StartTransaction", "StopTransaction", "StatusNotification"] {
            v.runtime.action_queue.lock().push_back((
                Scope::evse(1, Some(1)),
                name.to_string(),
                serde_json::json!({}),
            ));
        }
        ModuleView::refresh(&mut v).await;

        let (calls, _replies) = queued::<V>(&mut rx);
        let sent: Vec<_> = calls
            .iter()
            .map(|(name, payload)| (name.as_str(), payload["eventType"].as_str()))
            .collect();
        assert_eq!(
            sent,
            [
                ("TransactionEvent", Some("Started")),
                ("TransactionEvent", Some("Ended")),
                ("StatusNotification", None),
            ]
        );
    }

    /// OC-R-277 — the actions of a script are queued in the order of the calls, and no send waits
    /// for the answer to the one before it.
    #[tokio::test]
    async fn ut_script_actions_are_queued_in_call_order() {
        let mut v = client_view::<ferrowl_ocpp::V1_6>(OcppVersion::V1_6, 0);
        let mut rx = v.backend.queue_for_test();
        for (scope, name) in [
            (Scope::CS, "Heartbeat"),
            (Scope::connector(1), "MeterValues"),
            (Scope::connector(1), "StatusNotification"),
        ] {
            v.runtime.action_queue.lock().push_back((
                scope,
                name.to_string(),
                serde_json::json!({}),
            ));
        }
        ModuleView::refresh(&mut v).await;

        let (calls, _replies) = queued::<ferrowl_ocpp::V1_6>(&mut rx);
        let sent: Vec<_> = calls.iter().map(|(name, _)| name.as_str()).collect();
        assert_eq!(sent, ["Heartbeat", "MeterValues", "StatusNotification"]);

        assert_2x_calls_are_queued_in_order::<ferrowl_ocpp::V2_0_1>(OcppVersion::V2_0_1).await;
        assert_2x_calls_are_queued_in_order::<ferrowl_ocpp::V2_1>(OcppVersion::V2_1).await;
    }

    /// Runs `code` once as a script, then lets the view send what the script queued.
    async fn run_script<V: ClientVersion>(v: &mut ClientView<V>, code: &str) {
        async fn done(log: &crate::module::view::SharedLog) -> usize {
            script_lines(log)
                .await
                .iter()
                .filter(|l| l.contains("script done"))
                .count()
        }
        let before = done(&v.script_log).await;
        v.run_script_once("test".into(), format!("{code}\nC_Log:Info('script done')"));
        wait_until_async(
            "the script ends",
            std::time::Duration::from_millis(5),
            std::time::Duration::from_secs(10),
            async || (done(&v.script_log).await > before).then_some(()),
        )
        .await;
        ModuleView::refresh(v).await;
    }

    /// A connected view whose connector 1 got its transaction from a script, with that
    /// transaction's ID.
    async fn charging_by_script<V>(
        version: OcppVersion,
    ) -> (csms::Server<V>, ClientView<V>, Calls, serde_json::Value)
    where
        V: ClientVersion<Cs = CsState2x>,
        V::Action: Clone,
    {
        let (server, mut v, calls) = connected_view::<V>(version, Fault::None, None).await;
        run_script(&mut v, "C_OCPP:Connector(1):StartTransaction()").await;
        let started = received(&calls, 2).await;
        let tx = started[0].1["transactionInfo"]["transactionId"].clone();
        assert!(tx.is_string(), "{started:?}");
        (server, v, calls, tx)
    }

    fn transaction_of<V: ClientVersion<Cs = CsState2x>>(v: &ClientView<V>) -> Option<String> {
        with_state_mut(&v.state, |s| {
            s.connector_mut(1)
                .expect("default connector")
                .transaction_id
                .clone()
        })
    }

    /// OC-R-270, OC-R-271, OC-R-272, OC-R-273, OC-R-274, OC-R-209 — a script reports a charging state of the running transaction.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn it_script_reports_a_charging_state() {
        async fn check<V>(version: OcppVersion)
        where
            V: ClientVersion<Cs = CsState2x>,
            V::Action: Clone,
        {
            let before = crate::module::ocpp::client::backend::rfc3339_now();
            let (_server, mut v, calls, tx) = charging_by_script::<V>(version).await;
            run_script(
                &mut v,
                "C_OCPP:Connector(1):Set('Charging State', 'SuspendedEVSE')
                 C_OCPP:Connector(1):TransactionEvent({ eventType = 'Updated', triggerReason = 'ChargingStateChanged' })",
            )
            .await;
            let calls = received(&calls, 3).await;
            let (name, event) = &calls[2];
            assert_eq!(name, "TransactionEvent");
            assert_eq!(event["eventType"], "Updated");
            assert_eq!(event["transactionInfo"]["transactionId"], tx);
            assert_eq!(event["transactionInfo"]["chargingState"], "SuspendedEVSE");
            assert_eq!(event["seqNo"], 1);
            assert_eq!(
                event["evse"],
                serde_json::json!({ "id": 1, "connectorId": 1 })
            );
            assert_eq!(event["triggerReason"], "ChargingStateChanged");
            let stamp = event["timestamp"].as_str().expect("a timestamp");
            assert!(stamp[..19] >= before[..19], "{stamp}");
        }
        check::<ferrowl_ocpp::V2_0_1>(OcppVersion::V2_0_1).await;
        check::<ferrowl_ocpp::V2_1>(OcppVersion::V2_1).await;
    }

    /// OC-R-270, OC-R-271, OC-R-277 — an event sent right after the start takes the next sequence number.
    // One thread: the recording CSMS handles each Call in its own task and could otherwise record
    // them out of order.
    #[tokio::test]
    async fn it_script_event_follows_the_start() {
        async fn check<V>(version: OcppVersion)
        where
            V: ClientVersion<Cs = CsState2x>,
            V::Action: Clone,
        {
            let (_server, mut v, calls) = connected_view::<V>(version, Fault::None, None).await;
            run_script(
                &mut v,
                "C_OCPP:Connector(1):StartTransaction()
                 C_OCPP:Connector(1):TransactionEvent({ eventType = 'Updated' })",
            )
            .await;
            let calls = received(&calls, 2).await;
            assert_eq!(calls[0].1["eventType"], "Started");
            assert_eq!(calls[0].1["seqNo"], 0);
            assert_eq!(calls[1].1["eventType"], "Updated");
            assert_eq!(calls[1].1["seqNo"], 1);
            assert_eq!(
                calls[1].1["transactionInfo"]["transactionId"],
                calls[0].1["transactionInfo"]["transactionId"]
            );
        }
        check::<ferrowl_ocpp::V2_0_1>(OcppVersion::V2_0_1).await;
        check::<ferrowl_ocpp::V2_1>(OcppVersion::V2_1).await;
    }

    /// OC-R-276 — without a running transaction nothing is sent, the module log names the reason and the call returns `true`.
    // One thread, for the recorded order of the Calls.
    #[tokio::test]
    async fn it_script_event_without_transaction_is_logged() {
        async fn check<V>(version: OcppVersion)
        where
            V: ClientVersion<Cs = CsState2x>,
            V::Action: Clone,
        {
            let (_server, mut v, calls) = connected_view::<V>(version, Fault::None, None).await;
            run_script(
                &mut v,
                "C_Log:Info('queued=' .. tostring(C_OCPP:Connector(1):TransactionEvent({ eventType = 'Updated' })))
                 C_OCPP:Connector(1):StatusNotification()",
            )
            .await;
            let calls = received(&calls, 1).await;
            assert_eq!(names(&calls), ["StatusNotification"]);
            let script = script_lines(&v.script_log).await;
            assert!(
                script.iter().any(|l| l.contains("queued=true")),
                "{script:?}"
            );
            let line = "TransactionEvent not sent: connector 1 has no running transaction";
            assert!(
                lines_of(&v.log)
                    .await
                    .contains(&(Level::Error, line.to_string()))
            );
        }
        check::<ferrowl_ocpp::V2_0_1>(OcppVersion::V2_0_1).await;
        check::<ferrowl_ocpp::V2_1>(OcppVersion::V2_1).await;
    }

    /// OC-R-275, OC-R-215 — a script's `Ended` is followed by the status and ends the transaction.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn it_script_ended_couples_status_notification() {
        async fn check<V>(version: OcppVersion)
        where
            V: ClientVersion<Cs = CsState2x>,
            V::Action: Clone,
        {
            let (_server, mut v, calls, tx) = charging_by_script::<V>(version).await;
            run_script(
                &mut v,
                "C_OCPP:Connector(1):TransactionEvent({ eventType = 'Ended', triggerReason = 'EnergyLimitReached' })",
            )
            .await;
            let calls = received(&calls, 4).await;
            assert_eq!(calls[2].1["eventType"], "Ended");
            assert_eq!(calls[2].1["triggerReason"], "EnergyLimitReached");
            assert_eq!(calls[2].1["transactionInfo"]["transactionId"], tx);
            assert_eq!(calls[3].0, "StatusNotification");
            assert_eq!(calls[3].1["connectorStatus"], "Available");
            assert_eq!(transaction_of(&v), None);
        }
        check::<ferrowl_ocpp::V2_0_1>(OcppVersion::V2_0_1).await;
        check::<ferrowl_ocpp::V2_1>(OcppVersion::V2_1).await;
    }

    /// OC-R-270, OC-R-274, OC-E-143 — a `seqNo` override is sent as given and leaves the transaction's count as without it.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn it_script_overrides_the_sequence_number() {
        async fn check<V>(version: OcppVersion)
        where
            V: ClientVersion<Cs = CsState2x>,
            V::Action: Clone,
        {
            let (_server, mut v, calls, tx) = charging_by_script::<V>(version).await;
            run_script(
                &mut v,
                "C_OCPP:Connector(1):TransactionEvent({ seqNo = 99 })",
            )
            .await;
            received(&calls, 3).await;
            run_script(&mut v, "C_OCPP:Connector(1):TransactionEvent({})").await;
            let calls = received(&calls, 4).await;
            assert_eq!(calls[2].1["seqNo"], 99);
            assert_eq!(calls[3].1["seqNo"], 2);
            assert_eq!(calls[2].1["transactionInfo"]["transactionId"], tx);
            assert_eq!(calls[3].1["transactionInfo"]["transactionId"], tx);
        }
        check::<ferrowl_ocpp::V2_0_1>(OcppVersion::V2_0_1).await;
        check::<ferrowl_ocpp::V2_1>(OcppVersion::V2_1).await;
    }

    /// OC-R-270, OC-R-278 — an event without `eventType` is sent as `Updated` and keeps the transaction.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn it_script_event_defaults_to_updated() {
        async fn check<V>(version: OcppVersion)
        where
            V: ClientVersion<Cs = CsState2x>,
            V::Action: Clone,
        {
            let (_server, mut v, calls, tx) = charging_by_script::<V>(version).await;
            run_script(&mut v, "C_OCPP:Connector(1):TransactionEvent()").await;
            let calls = received(&calls, 3).await;
            assert_eq!(calls[2].1["eventType"], "Updated");
            assert_eq!(calls[2].1["transactionInfo"]["transactionId"], tx);
            assert_eq!(transaction_of(&v).as_deref(), tx.as_str());
        }
        check::<ferrowl_ocpp::V2_0_1>(OcppVersion::V2_0_1).await;
        check::<ferrowl_ocpp::V2_1>(OcppVersion::V2_1).await;
    }

    /// Queue a script's `TransactionEvent` for connector 1 with these overrides.
    fn queue_event<V: ClientVersion>(v: &ClientView<V>, overrides: serde_json::Value) {
        v.runtime.action_queue.lock().push_back((
            Scope::evse(1, Some(1)),
            "TransactionEvent".to_string(),
            overrides,
        ));
    }

    /// OC-E-101, OC-E-144, OC-E-146 — a refused event is logged with its reason and never reaches the message log.
    #[tokio::test]
    async fn ut_refused_script_events_are_logged() {
        let mut v = client_view::<ferrowl_ocpp::V2_0_1>(OcppVersion::V2_0_1, 0);
        charge_2x(&v);
        queue_event(&v, serde_json::json!({ "eventType": "Started" }));
        queue_event(&v, serde_json::json!({ "evse": "x" }));
        ModuleView::refresh(&mut v).await;

        let lines = lines_of(&v.log).await;
        let started = "TransactionEvent not sent: connector 1 has a running transaction, use StartTransaction to start one";
        assert!(
            lines.contains(&(Level::Error, started.to_string())),
            "{lines:?}"
        );
        assert!(
            lines.iter().any(|(level, l)| {
                *level == Level::Error && l.starts_with("TransactionEvent invalid payload: ")
            }),
            "{lines:?}"
        );
        assert!(v.backend.messages_snapshot().await.is_empty());
    }

    /// OC-E-145 — an event whose send fails uses up its sequence number, and an `Ended` still ends the transaction.
    #[tokio::test]
    async fn ut_offline_script_event_still_counts() {
        let mut v = client_view::<ferrowl_ocpp::V2_0_1>(OcppVersion::V2_0_1, 0);
        charge_2x(&v);
        queue_event(&v, serde_json::json!({ "eventType": "Updated" }));
        ModuleView::refresh(&mut v).await;
        wait_until_async(
            "the offline send fails",
            std::time::Duration::from_millis(5),
            std::time::Duration::from_secs(5),
            async || {
                lines_of(&v.log)
                    .await
                    .iter()
                    .any(|(level, l)| {
                        *level == Level::Error && l.starts_with("TransactionEvent failed:")
                    })
                    .then_some(())
            },
        )
        .await;
        with_state_mut(&v.state, |s| {
            let c = s.connector_mut(1).expect("default connector");
            assert_eq!(c.seq_no, 1);
            assert_eq!(c.transaction_id.as_deref(), Some("tx-1"));
        });

        queue_event(&v, serde_json::json!({ "eventType": "Ended" }));
        ModuleView::refresh(&mut v).await;
        with_state_mut(&v.state, |s| {
            let c = s.connector_mut(1).expect("default connector");
            assert_eq!(c.transaction_id, None);
            assert_eq!(c.status, "Available");
        });
    }

    fn default_limit_profile() -> ChargingProfile {
        ChargingProfile {
            id: 1,
            assignment: Assignment::General {
                purpose: ChargingProfilePurposeEnumType::TxDefaultProfile,
                id: 1,
            },
            stack_level: 0,
            start_ms: 0,
            duration_s: None,
            valid_from_ms: None,
            valid_to_ms: None,
            limit: Limit {
                value: 16.0,
                unit: ChargingRateUnitEnumType::A,
            },
        }
    }

    /// The two station states a view holds, so one test body covers every version.
    trait InstallProfile: ClientState {
        fn install_default_limit(&mut self);
    }

    impl InstallProfile for crate::module::ocpp::client::v1_6::state::CsState {
        fn install_default_limit(&mut self) {
            self.profiles.install(default_limit_profile());
        }
    }

    impl InstallProfile for CsState2x {
        fn install_default_limit(&mut self) {
            self.profiles.install(default_limit_profile());
        }
    }

    fn install_default_limit<V: ClientVersion>(v: &ClientView<V>)
    where
        V::Cs: InstallProfile,
    {
        v.with_state_mut(InstallProfile::install_default_limit);
    }

    fn has_default_limit<V: ClientVersion>(v: &ClientView<V>) -> bool {
        match v.with_state(|s| s.conn_get_field(0, "Default Charge Limit")) {
            Some(ferrowl_lua::module::ValueType::Float(limit)) => {
                assert_eq!(limit, 16.0);
                true
            }
            _ => false,
        }
    }

    /// OC-R-268 — a `:stop` and a `:restart` of a connected station discard the stored profiles.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn it_stop_and_restart_discard_profiles() {
        async fn check<V: ClientVersion>(version: OcppVersion)
        where
            V::Action: Clone,
            V::Cs: InstallProfile,
        {
            let (_server, mut v, _calls) = connected_view::<V>(version, Fault::None, None).await;
            install_default_limit(&v);
            assert!(has_default_limit(&v));
            v.handle_command("stop").await;
            settle_view(&mut v).await;
            assert!(!has_default_limit(&v), "stop");

            connect(&mut v).await;
            install_default_limit(&v);
            v.handle_command("restart").await;
            settle_view(&mut v).await;
            assert!(!has_default_limit(&v), "restart");
            v.backend.stop().await.expect("cleanup stop");
        }
        check::<ferrowl_ocpp::V1_6>(OcppVersion::V1_6).await;
        check::<ferrowl_ocpp::V2_0_1>(OcppVersion::V2_0_1).await;
        check::<ferrowl_ocpp::V2_1>(OcppVersion::V2_1).await;
    }

    /// OC-R-268 — `:stop` and `:restart` discard the stored profiles with no task running too.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn ut_stop_and_restart_without_connection_discard_profiles() {
        let guard = reserve_tcp_port();
        let port = guard.port();
        let _listener = guard.into_listener();
        let mut v = client_view::<ferrowl_ocpp::V1_6>(OcppVersion::V1_6, port);
        v.spec.timeout_ms = Some(60_000);

        install_default_limit(&v);
        v.handle_command("stop").await;
        assert!(!has_default_limit(&v), "stop");

        install_default_limit(&v);
        v.handle_command("restart").await;
        assert!(!has_default_limit(&v), "restart");
        v.backend.stop().await.expect("cleanup stop");
    }

    /// OC-R-263, OC-R-268 — a `:stop` or `:restart` typed while an edit is pending discards the
    /// profiles, a `:start` keeps them.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn ut_stop_or_restart_during_pending_edit_discards_profiles() {
        for (command, kept) in [("stop", false), ("restart", false), ("start", true)] {
            let mut p = pending_apply(|_| {}).await;
            install_default_limit(&p.v);
            p.v.handle_command(command).await;
            settle_view(&mut p.v).await;
            assert_eq!(has_default_limit(&p.v), kept, "{command}");
            p.v.backend.stop().await.expect("cleanup stop");
        }
    }

    /// OC-R-263 — an edit applied in place keeps the stored profiles.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn it_edit_in_place_keeps_profiles() {
        let (_server, mut v, _calls) =
            connected_view::<ferrowl_ocpp::V1_6>(OcppVersion::V1_6, Fault::None, None).await;
        install_default_limit(&v);
        let mut edited = v.spec.clone();
        edited.timeout_ms = Some(1500);
        v.deferred.setup = Some((edited, String::new(), Vec::new()));
        v.refresh().await;
        settle_view(&mut v).await;
        assert_eq!(v.spec.timeout_ms, Some(1500));
        assert!(has_default_limit(&v));
        v.backend.stop().await.expect("cleanup stop");
    }

    /// OC-E-141 — an edit that replaces a pending `:stop` or `:restart` keeps the profiles. One
    /// thread, so the task cannot end before the edit is applied.
    #[tokio::test]
    async fn ut_edit_over_pending_stop_or_restart_keeps_profiles() {
        for command in ["stop", "restart"] {
            let (_server, mut v, _calls) =
                connected_view::<ferrowl_ocpp::V1_6>(OcppVersion::V1_6, Fault::None, None).await;
            install_default_limit(&v);
            v.handle_command(command).await;
            assert!(v.lifecycle_pending());
            let mut edited = v.spec.clone();
            edited.timeout_ms = Some(1500);
            v.deferred.setup = Some((edited, String::new(), Vec::new()));
            v.refresh().await;
            settle_view(&mut v).await;
            assert_eq!(v.spec.timeout_ms, Some(1500));
            assert!(has_default_limit(&v), "{command}");
            v.backend.stop().await.expect("cleanup stop");
        }
    }

    /// OC-R-263 — the stored profiles survive a lost connection and apply after the reconnect.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn it_scenario_profiles_survive_a_lost_connection() {
        async fn check<V: ClientVersion>(version: OcppVersion)
        where
            V::Action: Clone,
            V::Cs: InstallProfile,
        {
            let port = reserve_tcp_port().release();
            let (server, _) = boot_server::<V>(BootCsms::default(), port).await;
            let mut v = client_view::<V>(version, port);
            connect(&mut v).await;
            drive(&mut v, "the boot is accepted", |v| {
                registration_label(v) == "Accepted"
            })
            .await;
            install_default_limit(&v);

            server.terminate().await.expect("terminate CSMS");
            drive(&mut v, "the connection is gone", |v| {
                registration_label(v) == "None"
            })
            .await;
            assert!(has_default_limit(&v));
            let (_server, _) = boot_server::<V>(BootCsms::default(), port).await;
            drive(&mut v, "the boot on the new connection", |v| {
                registration_label(v) == "Accepted"
            })
            .await;
            assert!(has_default_limit(&v));
            v.backend.stop().await.expect("cleanup stop");
        }
        check::<ferrowl_ocpp::V1_6>(OcppVersion::V1_6).await;
        check::<ferrowl_ocpp::V2_0_1>(OcppVersion::V2_0_1).await;
        check::<ferrowl_ocpp::V2_1>(OcppVersion::V2_1).await;
    }

    /// Delivers a `TriggerMessage` to the connected client and returns the answered status.
    async fn trigger<V: ClientVersion>(
        server: &csms::Server<V>,
        payload: serde_json::Value,
    ) -> String
    where
        V::Action: Clone,
    {
        let conn = wait_until(
            "CS connection",
            std::time::Duration::from_millis(20),
            std::time::Duration::from_secs(10),
            || server.registry().connection_ids().first().copied(),
        )
        .await;
        let action = V::decode_call("TriggerMessage", payload).expect("action decodes");
        let response = server.call(conn, action).await.expect("call failed");
        V::encode_response(&response).expect("response encodes")["status"]
            .as_str()
            .expect("status")
            .to_string()
    }

    /// `seed` leaves one connector and gives it a live transaction.
    async fn check_trigger_during_a_pending_boot<V: ClientVersion>(
        version: OcppVersion,
        seed: fn(&mut V::Cs),
    ) where
        V::Action: Clone,
    {
        let csms = BootCsms::default();
        csms.boots
            .lock()
            .push_back(BootReply::Answer(boot_body("Pending", 60)));
        let (server, port) = boot_server::<V>(csms.clone(), 0).await;
        let mut v = client_view::<V>(version, port);
        v.with_state_mut(seed);
        connect(&mut v).await;
        drive(&mut v, "the boot is deferred", |v| {
            registration_label(v) == "Pending"
        })
        .await;
        refresh_times(&mut v, 301).await;
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        assert_eq!(count_calls(&csms, "MeterValues"), 0);
        assert_eq!(count_calls(&csms, "Heartbeat"), 0);

        let status = trigger::<V>(
            &server,
            serde_json::json!({ "requestedMessage": "MeterValues" }),
        )
        .await;
        assert_eq!(status, "Accepted");
        wait_calls(&csms, "MeterValues", 1).await;
        refresh_times(&mut v, 301).await;
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        assert_eq!(count_calls(&csms, "MeterValues"), 1);
        assert_eq!(count_calls(&csms, "Heartbeat"), 0);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    /// OC-R-220, OC-R-230, OC-R-233, OC-R-242, OC-E-116 — a trigger is carried out during a pending
    /// boot and starts no automatic message.
    async fn it_trigger_during_a_pending_boot() {
        check_trigger_during_a_pending_boot::<ferrowl_ocpp::V1_6>(OcppVersion::V1_6, |s| {
            s.connectors.truncate(1);
            s.connectors[0].transaction_id = Some(42);
        })
        .await;
        fn seed_2x(s: &mut CsState2x) {
            s.connectors.truncate(1);
            s.connectors[0].transaction_id = Some("tx-1".to_string());
            s.connectors[0].tx_confirmed = true;
        }
        check_trigger_during_a_pending_boot::<ferrowl_ocpp::V2_0_1>(OcppVersion::V2_0_1, seed_2x)
            .await;
        check_trigger_during_a_pending_boot::<ferrowl_ocpp::V2_1>(OcppVersion::V2_1, seed_2x).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    /// OC-R-219, OC-R-224, OC-R-225, OC-R-230, OC-R-242 — with the automatic boot off a triggered
    /// boot is still sent, and no status follows it.
    async fn it_triggered_boot_with_the_switch_off() {
        let csms = BootCsms::default();
        let (server, port) = boot_server::<ferrowl_ocpp::V1_6>(csms.clone(), 0).await;
        let mut v = client_view::<ferrowl_ocpp::V1_6>(OcppVersion::V1_6, port);
        v.spec.auto_boot = Some(false);
        connect(&mut v).await;

        let payload = serde_json::json!({ "requestedMessage": "BootNotification" });
        assert_eq!(trigger(&server, payload).await, "Accepted");
        wait_calls(&csms, "BootNotification", 1).await;
        wait_label(&v, "Accepted").await;
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        assert_eq!(count_calls(&csms, "BootNotification"), 1);
        assert_eq!(count_calls(&csms, "StatusNotification"), 0);
    }

    async fn wait_failed_boots<V: ClientVersion>(v: &ClientView<V>, count: usize) {
        let messages = v.backend.messages_handle();
        wait_until_async(
            "the refused boot",
            std::time::Duration::from_millis(5),
            std::time::Duration::from_secs(10),
            async || {
                let failed = messages
                    .read()
                    .await
                    .iter()
                    .filter(|m| {
                        m.name == "BootNotification"
                            && m.direction == Dir::In
                            && m.ok == Some(false)
                    })
                    .count();
                (failed == count).then_some(())
            },
        )
        .await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    /// OC-E-109, OC-E-110 — a failed triggered boot leaves the status and the time of the next
    /// automatic boot.
    async fn it_failed_triggered_boot_keeps_the_retry_time() {
        let csms = BootCsms::default();
        csms.boots.lock().extend([
            BootReply::Answer(boot_body("Pending", 10)),
            BootReply::Refuse,
            BootReply::Refuse,
        ]);
        let (server, port) = boot_server::<ferrowl_ocpp::V1_6>(csms.clone(), 0).await;
        let mut v = client_view::<ferrowl_ocpp::V1_6>(OcppVersion::V1_6, port);
        connect(&mut v).await;
        drive(&mut v, "the boot is deferred", |v| {
            registration_label(v) == "Pending"
        })
        .await;
        let payload = serde_json::json!({ "requestedMessage": "BootNotification" });
        trigger(&server, payload.clone()).await;
        wait_failed_boots(&v, 1).await;
        // Lets the sending task react to the failure.
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        assert_eq!(registration_label(&v), "Pending");
        assert!(!boot_due_in(&mut v, 5));
        assert!(boot_due_in(&mut v, 11));

        // No boot time is set now, so a refused triggered boot must not schedule one.
        trigger(&server, payload).await;
        wait_failed_boots(&v, 2).await;
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        assert!(!boot_due_in(&mut v, 3600));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    /// OC-R-230, OC-R-242, OC-E-123 — a triggered heartbeat is sent and does not move the time of
    /// the next automatic one.
    async fn it_triggered_heartbeat_keeps_the_cadence() {
        let csms = BootCsms::default();
        csms.boots
            .lock()
            .push_back(BootReply::Answer(boot_body("Accepted", 60)));
        let (server, port) = boot_server::<ferrowl_ocpp::V1_6>(csms.clone(), 0).await;
        let mut v = client_view::<ferrowl_ocpp::V1_6>(OcppVersion::V1_6, port);
        connect(&mut v).await;
        drive(&mut v, "the boot is accepted", |v| {
            registration_label(v) == "Accepted"
        })
        .await;
        refresh_times(&mut v, 5).await;
        let before = v.runtime.heartbeat_tick;

        let payload = serde_json::json!({ "requestedMessage": "Heartbeat" });
        assert_eq!(trigger(&server, payload).await, "Accepted");
        wait_calls(&csms, "Heartbeat", 1).await;
        assert_eq!(v.runtime.heartbeat_tick, before);
        refresh_times(&mut v, 1).await;
        assert_eq!(v.runtime.heartbeat_tick, before + 1);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    /// OC-R-224, OC-R-230, OC-R-241, OC-R-242, OC-E-116 — after an accepted boot a triggered one is
    /// sent and followed by the statuses, and a triggered heartbeat is sent.
    async fn it_trigger_after_an_accepted_boot() {
        async fn check<V: ClientVersion>(version: OcppVersion, reason: Option<&str>)
        where
            V::Action: Clone,
        {
            let csms = BootCsms::default();
            let (server, port) = boot_server::<V>(csms.clone(), 0).await;
            let mut v = client_view::<V>(version, port);
            let connectors = v.with_state(|s| s.connector_count());
            connect(&mut v).await;
            drive(&mut v, "every connector is reported", |v| {
                registration_label(v) == "Accepted"
                    && count_calls(&csms, "StatusNotification") >= connectors
            })
            .await;
            drive_for(&mut v, 50).await;

            let payload = serde_json::json!({ "requestedMessage": "BootNotification" });
            assert_eq!(trigger(&server, payload).await, "Accepted");
            wait_calls(&csms, "BootNotification", 2).await;
            wait_calls(&csms, "StatusNotification", 2 * connectors).await;
            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
            assert_eq!(count_calls(&csms, "BootNotification"), 2);
            assert_eq!(count_calls(&csms, "StatusNotification"), 2 * connectors);
            let boots = payloads(&csms, "BootNotification");
            assert_eq!(boots[1]["reason"].as_str(), reason);

            let payload = serde_json::json!({ "requestedMessage": "Heartbeat" });
            assert_eq!(trigger(&server, payload).await, "Accepted");
            wait_calls(&csms, "Heartbeat", 1).await;
            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
            assert_eq!(count_calls(&csms, "Heartbeat"), 1);
        }
        check::<ferrowl_ocpp::V1_6>(OcppVersion::V1_6, None).await;
        check::<ferrowl_ocpp::V2_0_1>(OcppVersion::V2_0_1, Some("Triggered")).await;
        check::<ferrowl_ocpp::V2_1>(OcppVersion::V2_1, Some("Triggered")).await;
    }
}
