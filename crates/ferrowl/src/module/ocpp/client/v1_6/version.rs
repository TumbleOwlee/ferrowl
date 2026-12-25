//! OCPP 1.6 binding for the generic charging-station view: the [`ClientState`] surface over
//! [`CsState`] plus the [`ClientVersion`] seams (scope ctor, `EditField` row map, status choices,
//! the state-driven action set, the exact 1.6 request payloads, and the post-send transaction
//! bookkeeping). 1.6 has no transaction shortcuts — StartTransaction/StopTransaction are ordinary
//! state-driven actions whose side-effects land in `apply_post_send`.

use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use parking_lot::RwLock;

use ferrowl_lua::module::ValueType;
use ferrowl_ocpp::v1_6::types::ReadingContext;
use ferrowl_ocpp::{Action16, V1_6};

use crate::module::ocpp::action_dialog::ActionSpec;
use crate::module::ocpp::client::backend::{Messages, OcppSender, rfc3339_now};
use crate::module::ocpp::client::charging::ClearCriteria;
use crate::module::ocpp::client::config::ConfigKey;
use crate::module::ocpp::client::registration::Registration;
use crate::module::ocpp::client::v1_6::handler::CsStateHandler;
use crate::module::ocpp::client::v1_6::state::CsState;
use crate::module::ocpp::client::view::{
    ClientState, ClientVersion, EditField, EditKind, EditOverlay, NvRowData, PHASE_CHOICES,
    ResolvedEdit, choice, number, text_input,
};
use crate::module::ocpp::config::device::ConnectorRef;
use crate::module::ocpp::scope::Scope;

const STATUS_CHOICES: [&str; 7] = [
    "Available",
    "Preparing",
    "Charging",
    "SuspendedEV",
    "SuspendedEVSE",
    "Finishing",
    "Faulted",
];

/// State-driven actions: their request is fully built from state, no dialog.
const STATE_DRIVEN: [&str; 7] = [
    "Authorize",
    "BootNotification",
    "Heartbeat",
    "MeterValues",
    "StartTransaction",
    "StatusNotification",
    "StopTransaction",
];

impl ClientState for CsState {
    fn connector_count(&self) -> usize {
        self.connectors.len()
    }
    fn clear_connectors(&mut self) {
        self.connectors.clear();
    }
    fn remove_connector_at(&mut self, idx: usize) {
        let mut removed = self.connectors.remove(idx);
        removed.end_tx(&mut self.profiles);
        let id = removed.connector_id;
        if id != 0 && !self.connectors.iter().any(|c| c.connector_id == id) {
            self.profiles.clear(&ClearCriteria {
                target_id: Some(id),
                ..Default::default()
            });
        }
    }
    fn connector_position(&self, connector_id: i64) -> Option<usize> {
        self.connectors
            .iter()
            .position(|c| c.connector_id == connector_id)
    }
    fn conn_get_field(&self, idx: usize, name: &str) -> Option<ValueType> {
        self.connectors
            .get(idx)
            .and_then(|c| self.conn_field(c, name))
    }
    fn cs_get_field_named(&self, name: &str) -> Option<ValueType> {
        self.cs_get_field(name)
    }
    fn cs_state_rows(&self) -> Vec<NvRowData> {
        CsState::cs_rows(self)
            .into_iter()
            .map(|r| NvRowData {
                name: r.name,
                unit: r.unit,
                value: r.value,
            })
            .collect()
    }
    fn conn_state_rows(&self, idx: usize) -> Vec<NvRowData> {
        let now_ms = crate::time::now_unix_ms() as i64;
        self.connectors.get(idx).map_or_default(|c| {
            c.rows(&self.limits(c, now_ms))
                .into_iter()
                .map(|r| NvRowData {
                    name: r.name,
                    unit: r.unit,
                    value: r.value,
                })
                .collect()
        })
    }
    fn discard_charging_profiles(&mut self) {
        self.profiles.clear(&ClearCriteria::default());
    }
    fn config(&self) -> &[ConfigKey] {
        &self.config
    }
    fn config_mut(&mut self) -> &mut Vec<ConfigKey> {
        &mut self.config
    }
    fn registration(&self) -> &Registration {
        &self.registration
    }
    fn registration_mut(&mut self) -> &mut Registration {
        &mut self.registration
    }
}

fn status_notification(connector_id: i64, status: &str) -> serde_json::Value {
    serde_json::json!({ "connectorId": connector_id, "errorCode": "NoError", "status": status })
}

impl ClientVersion for V1_6 {
    type Cs = CsState;
    type Handler = CsStateHandler;

    fn handler(
        online: Arc<AtomicBool>,
        messages: Messages,
        state: Arc<RwLock<CsState>>,
        sender: OcppSender<V1_6>,
    ) -> CsStateHandler {
        CsStateHandler::new(online, messages, state, sender)
    }

    fn state_driven() -> &'static [&'static str] {
        &STATE_DRIVEN
    }

    fn config_title() -> &'static str {
        "Config"
    }

    fn add_connector_placeholder() -> &'static str {
        "Add connector id"
    }

    fn action_spec(name: &str) -> Option<ActionSpec> {
        crate::module::ocpp::spec::v1_6::action_spec(name)
    }

    fn json_actions() -> &'static [&'static str] {
        crate::module::ocpp::spec::v1_6::json_actions()
    }

    fn json_template(name: &str) -> Option<serde_json::Value> {
        crate::module::ocpp::spec::v1_6::json_template(name)
    }

    fn scope_of(s: &CsState, idx: usize) -> Scope {
        Scope::connector(s.connectors[idx].connector_id)
    }

    fn connector_index(s: &CsState, scope: Scope) -> Option<usize> {
        scope
            .connector
            .and_then(|id| s.connectors.iter().position(|c| c.connector_id == id))
            .or((!s.connectors.is_empty()).then_some(0))
    }

    fn connector_index_for_state(s: &CsState, scope: Scope) -> Option<usize> {
        scope
            .connector
            .and_then(|id| s.connectors.iter().position(|c| c.connector_id == id))
    }

    fn add_connector(s: &mut CsState, raw: &str) -> Option<i64> {
        let id = raw.trim().parse::<i64>().ok()?;
        s.add_connector(id).then_some(id)
    }

    fn seed_connector(s: &mut CsState, c: &ConnectorRef) {
        s.add_connector(c.connector);
    }

    fn connector_ref(s: &CsState, idx: usize) -> ConnectorRef {
        ConnectorRef {
            evse: None,
            connector: s.connectors[idx].connector_id,
        }
    }

    /// Map a connector state-table row (see [`ConnectorState::rows`]). Charge Limit (row 14) is
    /// read-only (set by the CSMS via SetChargingProfile).
    fn conn_edit_field(row: usize) -> Option<EditField> {
        Some(match row {
            0 => EditField::ConnectorId,
            1 => EditField::Phases,
            2 => EditField::Voltage,
            3 => EditField::Current(0),
            4 => EditField::Current(1),
            5 => EditField::Current(2),
            6 => EditField::Power,
            7 => EditField::Frequency,
            8 => EditField::TotalEnergy,
            9 => EditField::SessionEnergy,
            10 => EditField::Soc,
            11 => EditField::Temperature,
            12 => EditField::Status,
            13 => EditField::Rfid,
            _ => return None,
        })
    }

    fn edit_kind(s: &CsState, scope: Scope, _cs: bool, field: EditField) -> Option<EditKind> {
        let conn = scope
            .connector
            .and_then(|id| s.connector(id))
            .or_else(|| s.connectors.first());
        Some(match field {
            EditField::Phases => EditKind::Choice(choice(
                &PHASE_CHOICES,
                conn.map_or("", |c| c.phases.as_str()),
            )),
            EditField::Status => EditKind::Choice(choice(
                &STATUS_CHOICES,
                conn.map_or("", |c| c.status.as_str()),
            )),
            EditField::ConnectorId => {
                EditKind::Number(number(conn.map_or(0.0, |c| c.connector_id as f64)))
            }
            EditField::Voltage => EditKind::Number(number(conn.map_or(0.0, |c| c.voltage))),
            EditField::Current(i) => EditKind::Number(number(conn.map_or(0.0, |c| c.current[i]))),
            EditField::Power => EditKind::Number(number(conn.map_or(0.0, |c| c.power))),
            EditField::Frequency => EditKind::Number(number(conn.map_or(0.0, |c| c.frequency))),
            EditField::TotalEnergy => {
                EditKind::Number(number(conn.map_or(0.0, |c| c.total_energy)))
            }
            EditField::SessionEnergy => {
                EditKind::Number(number(conn.map_or(0.0, |c| c.session_energy)))
            }
            EditField::Soc => EditKind::Number(number(conn.map_or(0.0, |c| c.soc))),
            EditField::Temperature => EditKind::Number(number(conn.map_or(0.0, |c| c.temperature))),
            EditField::Rfid => EditKind::Text(text_input(conn.map_or("", |c| c.rfid.as_str()))),
            EditField::Model => EditKind::Text(text_input(&s.model)),
            EditField::Vendor => EditKind::Text(text_input(&s.vendor)),
            EditField::FirmwareVersion => EditKind::Text(text_input(&s.firmware_version)),
            EditField::SerialNumber => EditKind::Text(text_input(&s.serial_number)),
            EditField::Iccid => EditKind::Text(text_input(&s.iccid)),
            EditField::Imsi => EditKind::Text(text_input(&s.imsi)),
            EditField::MeterSerialNumber => EditKind::Text(text_input(&s.meter_serial_number)),
            EditField::MeterType => EditKind::Text(text_input(&s.meter_type)),
            // 1.6 has no EVSE id or charging state field; the row map never produces them.
            EditField::EvseId | EditField::ChargingState => return None,
        })
    }

    fn apply_edit(s: &mut CsState, edit: &EditOverlay, value: ResolvedEdit) {
        // Resolve the targeted connector for connector-level fields.
        let conn_idx = edit
            .scope
            .connector
            .and_then(|id| s.connectors.iter().position(|c| c.connector_id == id))
            .or((!s.connectors.is_empty()).then_some(0));
        match value {
            ResolvedEdit::Choice(value) => {
                if let Some(i) = conn_idx {
                    let c = &mut s.connectors[i];
                    match edit.field {
                        EditField::Phases => c.phases = value,
                        EditField::Status => c.status = value,
                        _ => {}
                    }
                }
            }
            ResolvedEdit::Number(value) => {
                if let Some(i) = conn_idx {
                    let c = &mut s.connectors[i];
                    match edit.field {
                        EditField::ConnectorId => c.connector_id = value as i64,
                        EditField::Voltage => c.voltage = value,
                        EditField::Current(j) => c.current[j] = value,
                        EditField::Power => c.power = value,
                        EditField::Frequency => c.frequency = value,
                        EditField::TotalEnergy => c.total_energy = value,
                        EditField::SessionEnergy => c.session_energy = value,
                        EditField::Soc => c.soc = value,
                        EditField::Temperature => c.temperature = value,
                        _ => {}
                    }
                }
            }
            ResolvedEdit::Text(value) => match edit.field {
                EditField::Rfid => {
                    if let Some(i) = conn_idx {
                        s.connectors[i].rfid = value;
                    }
                }
                EditField::Model => s.model = value,
                EditField::Vendor => s.vendor = value,
                EditField::FirmwareVersion => s.firmware_version = value,
                EditField::SerialNumber => s.serial_number = value,
                EditField::Iccid => s.iccid = value,
                EditField::Imsi => s.imsi = value,
                EditField::MeterSerialNumber => s.meter_serial_number = value,
                EditField::MeterType => s.meter_type = value,
                _ => {}
            },
        }
    }

    fn connector_status_payload(s: &CsState, connector_id: i64) -> Option<serde_json::Value> {
        s.connector(connector_id)
            .map(|c| status_notification(c.connector_id, &c.status))
    }

    fn mark_triggered(action: &mut Self::Action) {
        if let Action16::MeterValues(req) = action {
            for value in &mut req.meter_value {
                for sample in &mut value.sampled_value {
                    sample.context = Some(ReadingContext::Trigger);
                }
            }
        }
    }

    fn state_payload(s: &CsState, name: &str, scope: Scope) -> serde_json::Value {
        let conn = scope
            .connector
            .and_then(|id| s.connector(id))
            .or_else(|| s.connectors.first());
        let cid = conn.map_or(1, |c| c.connector_id);
        let rfid = conn.map_or_default(|c| c.rfid.clone());
        match name {
            "Authorize" => serde_json::json!({ "idTag": rfid }),
            "BootNotification" => {
                let mut payload = serde_json::json!({
                    "chargePointModel": s.model,
                    "chargePointVendor": s.vendor,
                    "chargePointSerialNumber": s.serial_number,
                    "firmwareVersion": s.firmware_version,
                });
                // OC-R-104 — optional identity fields are included only when set; the wire field
                // requires length >= 1 when present, so an empty value must be omitted, not sent
                // as "".
                for (key, value) in [
                    ("iccid", &s.iccid),
                    ("imsi", &s.imsi),
                    ("meterSerialNumber", &s.meter_serial_number),
                    ("meterType", &s.meter_type),
                ] {
                    if !value.is_empty() {
                        payload[key] = serde_json::json!(value);
                    }
                }
                payload
            }
            "Heartbeat" => serde_json::json!({}),
            "MeterValues" => serde_json::json!({
                "connectorId": cid,
                "meterValue": conn.map(super::state::ConnectorState::meter_value_json).unwrap_or(serde_json::json!([])),
            }),
            "StartTransaction" => serde_json::json!({
                "connectorId": cid,
                "idTag": rfid,
                "meterStart": conn.map_or(0, super::state::ConnectorState::meter_wh),
                "timestamp": rfc3339_now(),
            }),
            "StopTransaction" => serde_json::json!({
                "transactionId": conn.and_then(|c| c.transaction_id).unwrap_or_default(),
                "meterStop": conn.map_or(0, super::state::ConnectorState::meter_wh),
                "timestamp": rfc3339_now(),
                "idTag": rfid,
            }),
            "StatusNotification" => {
                status_notification(cid, conn.map_or("", |c| c.status.as_str()))
            }
            _ => serde_json::json!({}),
        }
    }

    /// Apply a successful response's side-effects to the targeted connector / CS state.
    fn apply_post_send(
        s: &mut CsState,
        name: &str,
        scope: Scope,
        _started_tx: Option<&str>,
        response: &serde_json::Value,
    ) {
        let idx = scope
            .connector
            .and_then(|id| s.connectors.iter().position(|c| c.connector_id == id))
            .or((!s.connectors.is_empty()).then_some(0));
        let Some(i) = idx else { return };
        let CsState {
            connectors,
            profiles,
            ..
        } = s;
        let c = &mut connectors[i];
        match name {
            "StartTransaction" => {
                c.end_tx(profiles);
                c.transaction_id = response["transactionId"].as_i64();
                c.status = "Charging".to_string();
                c.session_energy = 0.0;
            }
            "StopTransaction" => {
                c.end_tx(profiles);
            }
            _ => {}
        }
    }

    fn active_meter_scopes(s: &CsState) -> Vec<Scope> {
        s.connectors
            .iter()
            .filter(|c| c.transaction_id.is_some())
            .map(|c| Scope::connector(c.connector_id))
            .collect()
    }

    fn track_meter_reset(s: &CsState, tx_was_active: &mut bool, meter_tick: &mut u32) {
        let any_active = s.connectors.iter().any(|c| c.transaction_id.is_some());
        if any_active && !*tx_was_active {
            *meter_tick = 0;
        }
        *tx_was_active = any_active;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::module::ocpp::client::charging::{Assignment, ChargingProfile, Limit, ProfileStore};
    use ferrowl_ocpp::v2_1::enumerations::charging_profile_purpose::ChargingProfilePurposeEnumType as Purpose;

    /// A 1.6 CS with the given connector ids (no default connectors).
    fn state_with(ids: &[i64]) -> CsState {
        let mut s = CsState::default();
        s.connectors.clear();
        for &id in ids {
            assert!(s.add_connector(id));
        }
        s
    }

    #[test]
    /// OC-R-058 — the generic view sees each connector's own state through `ClientState`.
    fn ut_client_state_surface_over_connectors() {
        let mut s = state_with(&[1, 2]);
        assert_eq!(s.connector_count(), 2);
        assert_eq!(s.connector_position(2), Some(1));
        assert!(!s.cs_state_rows().is_empty());
        assert!(!s.conn_state_rows(0).is_empty());
        assert!(s.conn_state_rows(9).is_empty());
        assert!(!s.config().is_empty());
        s.remove_connector_at(0);
        assert_eq!(s.connector_count(), 1);
        s.clear_connectors();
        assert_eq!(s.connector_count(), 0);
    }

    #[test]
    /// OC-R-059 — the 1.6 state-driven action set (built from state, no dialog).
    fn ut_state_driven_set() {
        let sd = <V1_6 as ClientVersion>::state_driven();
        assert!(sd.contains(&"BootNotification"));
        assert!(sd.contains(&"StartTransaction"));
        assert!(sd.contains(&"StopTransaction"));
        assert_eq!(<V1_6 as ClientVersion>::config_title(), "Config");
        assert_eq!(
            <V1_6 as ClientVersion>::add_connector_placeholder(),
            "Add connector id"
        );
    }

    #[test]
    fn ut_connector_index_and_scope() {
        let s = state_with(&[3, 7]);
        assert_eq!(
            <V1_6 as ClientVersion>::connector_index(&s, Scope::connector(7)),
            Some(1)
        );
        assert_eq!(
            <V1_6 as ClientVersion>::connector_index(&s, Scope::CS),
            Some(0)
        );
        assert_eq!(
            <V1_6 as ClientVersion>::connector_index_for_state(&s, Scope::CS),
            None
        );
        assert_eq!(
            <V1_6 as ClientVersion>::scope_of(&s, 1),
            Scope::connector(7)
        );
        let r = <V1_6 as ClientVersion>::connector_ref(&s, 0);
        assert_eq!((r.evse, r.connector), (None, 3));
    }

    #[test]
    fn ut_add_connector_parses_bare_id() {
        let mut s = state_with(&[]);
        assert_eq!(
            <V1_6 as ClientVersion>::add_connector(&mut s, " 5 "),
            Some(5)
        );
        assert_eq!(<V1_6 as ClientVersion>::add_connector(&mut s, "5"), None); // duplicate
        assert_eq!(<V1_6 as ClientVersion>::add_connector(&mut s, "x"), None);
        <V1_6 as ClientVersion>::seed_connector(
            &mut s,
            &ConnectorRef {
                evse: None,
                connector: 9,
            },
        );
        assert!(s.connector(9).is_some());
    }

    #[test]
    fn ut_conn_edit_field_maps_rows_and_bounds() {
        assert!(matches!(
            <V1_6 as ClientVersion>::conn_edit_field(0),
            Some(EditField::ConnectorId)
        ));
        assert!(matches!(
            <V1_6 as ClientVersion>::conn_edit_field(12),
            Some(EditField::Status)
        ));
        assert!(matches!(
            <V1_6 as ClientVersion>::conn_edit_field(13),
            Some(EditField::Rfid)
        ));
        assert!(<V1_6 as ClientVersion>::conn_edit_field(14).is_none()); // Charge Limit is read-only
    }

    #[test]
    fn ut_edit_kind_picks_widget_per_field() {
        let s = state_with(&[1]);
        let sc = Scope::connector(1);
        assert!(matches!(
            <V1_6 as ClientVersion>::edit_kind(&s, sc, false, EditField::Status),
            Some(EditKind::Choice(_))
        ));
        assert!(matches!(
            <V1_6 as ClientVersion>::edit_kind(&s, sc, false, EditField::Voltage),
            Some(EditKind::Number(_))
        ));
        assert!(matches!(
            <V1_6 as ClientVersion>::edit_kind(&s, sc, true, EditField::Model),
            Some(EditKind::Text(_))
        ));
        // 1.6 has no EVSE id field.
        assert!(<V1_6 as ClientVersion>::edit_kind(&s, sc, false, EditField::EvseId).is_none());
    }

    #[test]
    /// OC-R-059 — 1.6 state-driven request payloads are assembled entirely from observed state.
    fn ut_state_payload_built_from_state() {
        let s = state_with(&[1]);
        let sc = Scope::connector(1);
        let payload = |n| <V1_6 as ClientVersion>::state_payload(&s, n, sc);
        assert_eq!(
            payload("BootNotification")["chargePointModel"],
            "Ferrowl-EVSE"
        );
        assert_eq!(payload("Heartbeat"), serde_json::json!({}));
        assert_eq!(payload("MeterValues")["connectorId"], 1);
        assert_eq!(payload("StartTransaction")["connectorId"], 1);
        assert_eq!(payload("StatusNotification")["errorCode"], "NoError");
        assert_eq!(payload("Unknown"), serde_json::json!({}));
    }

    #[test]
    /// OC-R-142 — the four optional meter/modem identity fields are omitted from
    /// `BootNotification` when unset and included under their wire names when set, and the
    /// resulting payload still decodes as a valid 1.6 BootNotification request.
    fn ut_boot_notification_omits_empty_meter_fields() {
        use ferrowl_ocpp::{V1_6 as Codec, Version};

        let s = state_with(&[1]);
        let sc = Scope::connector(1);
        let empty = <V1_6 as ClientVersion>::state_payload(&s, "BootNotification", sc);
        for key in ["iccid", "imsi", "meterSerialNumber", "meterType"] {
            assert!(empty.get(key).is_none(), "{key} should be omitted");
        }
        assert!(Codec::decode_call("BootNotification", empty).is_ok());

        let mut s = state_with(&[1]);
        s.iccid = "8912".to_string();
        s.imsi = "2901".to_string();
        s.meter_serial_number = "MTR-1".to_string();
        s.meter_type = "MT-X".to_string();
        let filled = <V1_6 as ClientVersion>::state_payload(&s, "BootNotification", sc);
        assert_eq!(filled["iccid"], "8912");
        assert_eq!(filled["imsi"], "2901");
        assert_eq!(filled["meterSerialNumber"], "MTR-1");
        assert_eq!(filled["meterType"], "MT-X");
        assert!(Codec::decode_call("BootNotification", filled).is_ok());
    }

    #[test]
    /// OC-R-070 — a StartTransaction response records the transaction id and enters the in-use status.
    fn ut_apply_post_send_start_transaction() {
        let mut s = state_with(&[1]);
        <V1_6 as ClientVersion>::apply_post_send(
            &mut s,
            "StartTransaction",
            Scope::connector(1),
            None,
            &serde_json::json!({ "transactionId": 42 }),
        );
        assert_eq!(s.connectors[0].transaction_id, Some(42));
        assert_eq!(s.connectors[0].status, "Charging");
    }

    /// A profile with the given ID that is valid from time 0 on. Connector 1's transaction 42
    /// owns it when `purpose` is `TxProfile`.
    fn profile(id: i64, purpose: Purpose, connector: i64) -> ChargingProfile {
        ChargingProfile {
            id,
            assignment: Assignment::resolve(
                purpose,
                connector,
                None,
                &[(connector, "42".to_string())],
            )
            .expect("assignable"),
            stack_level: 0,
            start_ms: 0,
            duration_s: None,
            valid_from_ms: None,
            valid_to_ms: None,
            limit: Limit {
                value: 16.0,
                unit: Default::default(),
            },
        }
    }

    fn store(profiles: &[ChargingProfile]) -> ProfileStore {
        let mut store = ProfileStore::default();
        for p in profiles {
            store.install(p.clone());
        }
        store
    }

    fn post_send(s: &mut CsState, name: &str, response: serde_json::Value) {
        <V1_6 as ClientVersion>::apply_post_send(s, name, Scope::connector(1), None, &response);
    }

    #[test]
    /// OC-R-072 — StopTransaction clears the transaction and removes its `TxProfile` profiles,
    /// returning to available.
    fn ut_apply_post_send_stop_transaction() {
        let default = profile(2, Purpose::TxDefaultProfile, 1);
        let mut s = state_with(&[1]);
        s.connectors[0].transaction_id = Some(42);
        s.connectors[0].status = "Charging".to_string();
        s.profiles = store(&[profile(1, Purpose::TxProfile, 1), default.clone()]);
        post_send(&mut s, "StopTransaction", serde_json::json!({}));
        assert_eq!(s.connectors[0].transaction_id, None);
        assert_eq!(s.connectors[0].status, "Available");
        assert_eq!(s.profiles, store(&[default]));
    }

    #[test]
    /// OC-E-139 — a transaction started over a running one removes the older `TxProfile` profiles.
    fn ut_new_transaction_drops_the_older_tx_profiles() {
        let default = profile(2, Purpose::TxDefaultProfile, 1);
        let mut s = state_with(&[1]);
        s.connectors[0].transaction_id = Some(42);
        s.profiles = store(&[profile(1, Purpose::TxProfile, 1), default.clone()]);
        post_send(
            &mut s,
            "StartTransaction",
            serde_json::json!({ "transactionId": 43 }),
        );
        assert_eq!(s.connectors[0].transaction_id, Some(43));
        assert_eq!(s.profiles, store(&[default]));
    }

    #[test]
    /// OC-E-137 — a removed connector takes its profiles along, those for connector 0 stay.
    fn ut_removed_connector_takes_its_profiles_along() {
        let station = profile(3, Purpose::ChargingStationMaxProfile, 0);
        let other = profile(4, Purpose::TxDefaultProfile, 2);
        let mut s = state_with(&[1, 2]);
        s.connectors[0].transaction_id = Some(42);
        s.profiles = store(&[
            profile(1, Purpose::TxProfile, 1),
            profile(2, Purpose::TxDefaultProfile, 1),
            station.clone(),
            other.clone(),
        ]);
        s.remove_connector_at(0);
        assert_eq!(s.profiles, store(&[station, other]));
    }

    #[test]
    /// OC-E-137 — while another connector has the ID, only the removed one's `TxProfile` goes.
    fn ut_removed_connector_with_a_shared_id_drops_only_its_tx_profiles() {
        let default = profile(2, Purpose::TxDefaultProfile, 1);
        let mut s = state_with(&[1, 2]);
        s.connectors[0].transaction_id = Some(42);
        s.connectors[1].connector_id = 1;
        s.profiles = store(&[profile(1, Purpose::TxProfile, 1), default.clone()]);
        s.remove_connector_at(0);
        assert_eq!(s.profiles, store(&[default]));
    }

    #[test]
    /// OC-R-061 — auto MeterValues target only connectors with a live transaction.
    fn ut_active_meter_scopes_only_live_tx() {
        let mut s = state_with(&[1, 2]);
        s.connectors[0].transaction_id = Some(1);
        assert_eq!(
            <V1_6 as ClientVersion>::active_meter_scopes(&s),
            vec![Scope::connector(1)]
        );
    }

    #[test]
    fn ut_track_meter_reset_on_tx_start() {
        let mut s = state_with(&[1]);
        let mut was_active = false;
        let mut tick = 50;
        <V1_6 as ClientVersion>::track_meter_reset(&s, &mut was_active, &mut tick);
        assert!(!was_active); // no tx yet, tick untouched
        assert_eq!(tick, 50);
        s.connectors[0].transaction_id = Some(1);
        <V1_6 as ClientVersion>::track_meter_reset(&s, &mut was_active, &mut tick);
        assert!(was_active);
        assert_eq!(tick, 0); // reset on transition to active
    }

    #[test]
    /// The status payload is built from the connector with the given ID.
    fn ut_connector_status_payload_by_connector_id() {
        let mut s = state_with(&[1, 2]);
        s.connector_mut(2).expect("connector exists").status = "Charging".to_string();
        let payload = V1_6::connector_status_payload(&s, 2).expect("connector 2 exists");
        assert_eq!(payload["connectorId"], 2);
        assert_eq!(payload["status"], "Charging");
        assert_eq!(V1_6::connector_status_payload(&s, 9), None);
    }
}
