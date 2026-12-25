//! Shared OCPP 2.x charging-station bindings, used by both 2.0.1 and 2.1.
//!
//! 2.1 is a strict superset of 2.0.1 and the simulator answers the same core Calls the same way, so
//! the `ClientVersion` body lives here once as plain free functions and each version's
//! `impl ClientVersion for V…` (in `v2_0_1/version.rs` / `v2_1/version.rs`) delegates to them —
//! only the action-spec module actually differs per version, and that seam stays in each version's
//! own `impl` block. Both versions share the one
//! [`crate::module::ocpp::client::v2_0_1::state::CsState`].
//!
//! The inbound (CSMS→CS) handler's *plumbing* is shared: the single generic `CsStateHandler` in
//! [`crate::module::ocpp::client::handler`] records each Call/reply, tags scope, and runs the
//! unknown-EVSE guard, then delegates to `V::respond`. The decision logic itself is fully typed and
//! **not** shared — it lives per version in `v2_0_1/inbound.rs` / `v2_1/inbound.rs` (the `Inbound`
//! impls), which read typed request fields and build typed `rust_ocpp` responses. The
//! version-independent helpers those impls and the plumbing call (`unknown_evse`, `inbound_scope`,
//! …) live here.

use crate::module::ocpp::client::backend::rfc3339_now;
use crate::module::ocpp::client::charging::ClearCriteria;
use crate::module::ocpp::client::config::ConfigKey;
use crate::module::ocpp::client::lua_sim::merge_overrides;
use crate::module::ocpp::client::registration::Registration;
use crate::module::ocpp::client::v2_0_1::state::{ChargingState, ConnectorState, CsState};
use crate::module::ocpp::client::view::{
    ClientState, EditField, EditKind, EditOverlay, NvRowData, PHASE_CHOICES, ResolvedEdit, choice,
    number, parse_id, text_input,
};
use crate::module::ocpp::config::device::ConnectorRef;
use crate::module::ocpp::scope::{Scope, evse_id};
use ferrowl_lua::module::ValueType;
use ferrowl_ocpp::Version;

/// The EVSE id an inbound Call targets, from a nested `evse.id` or a top-level `evseId`. A bare
/// `connectorId` is ignored: in 2.0.1 messages are addressed by EVSE only.
pub(crate) fn inbound_evse(request: &serde_json::Value) -> Option<i64> {
    evse_id(request)
}

/// Scope an inbound CSMS→CS Call belongs to, for the message log: keyed by EVSE id (connector kept
/// `None`), or CS-level when no EVSE is addressed.
pub(crate) fn inbound_scope(request: &serde_json::Value) -> Scope {
    match inbound_evse(request) {
        Some(e) => Scope::evse(e, None),
        None => Scope::CS,
    }
}

/// An addressed EVSE id this charging station does not have, if any. EVSE `0` is the charge point
/// itself and is always valid; an absent EVSE is CS-level.
pub(crate) fn unknown_evse(request: &serde_json::Value, state: &CsState) -> Option<i64> {
    let e = inbound_evse(request)?;
    if e == 0 || state.connectors.iter().any(|c| c.evse_id == e) {
        None
    } else {
        Some(e)
    }
}

// Shared concrete `ClientState` over `CsState` (defined once; both versions reuse it).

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
        let id = removed.evse_id;
        if id != 0 && !self.connectors.iter().any(|c| c.evse_id == id) {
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

// Shared `ClientVersion` body (both 2.0.1 and 2.1's `impl` blocks delegate to these).

const STATUS_CHOICES: [&str; 5] = [
    "Available",
    "Occupied",
    "Reserved",
    "Unavailable",
    "Faulted",
];

const CHARGING_STATE_CHOICES: [&str; 5] = [
    "Charging",
    "EVConnected",
    "SuspendedEV",
    "SuspendedEVSE",
    "Idle",
];

/// State-driven real actions: built straight from state, no dialog.
pub(crate) const STATE_DRIVEN: [&str; 5] = [
    "Authorize",
    "BootNotification",
    "Heartbeat",
    "MeterValues",
    "StatusNotification",
];

pub(crate) fn config_title() -> &'static str {
    "Variables"
}

pub(crate) fn add_connector_placeholder() -> &'static str {
    "Add evse/connector"
}

pub(crate) fn has_tx_shortcuts() -> bool {
    true
}

pub(crate) fn scope_of(s: &CsState, idx: usize) -> Scope {
    Scope::evse(s.connectors[idx].evse_id, None)
}

/// Resolve the connector index targeted by `scope` (the connector on its EVSE, else the first).
pub(crate) fn connector_index(s: &CsState, scope: Scope) -> Option<usize> {
    scope
        .evse
        .and_then(|e| s.connectors.iter().position(|c| c.evse_id == e))
        .or((!s.connectors.is_empty()).then_some(0))
}

pub(crate) fn connector_index_for_state(s: &CsState, scope: Scope) -> Option<usize> {
    scope
        .evse
        .and_then(|e| s.connectors.iter().position(|c| c.evse_id == e))
}

pub(crate) fn add_connector(s: &mut CsState, raw: &str) -> Option<i64> {
    let (evse, connector) = match raw.split_once('/') {
        Some((e, c)) => (parse_id(e).unwrap_or(1), parse_id(c)),
        None => (1, parse_id(raw)),
    };
    let connector = connector?;
    s.add_connector(evse, connector).then_some(connector)
}

pub(crate) fn seed_connector(s: &mut CsState, c: &ConnectorRef) {
    s.add_connector(c.evse.unwrap_or(1), c.connector);
}

pub(crate) fn connector_ref(s: &CsState, idx: usize) -> ConnectorRef {
    let c = &s.connectors[idx];
    ConnectorRef {
        evse: Some(c.evse_id),
        connector: c.connector_id,
    }
}

/// Map a connector state-table row (see `ConnectorState::rows`). Charge Limit (row 16) is
/// read-only.
pub(crate) fn conn_edit_field(row: usize) -> Option<EditField> {
    Some(match row {
        0 => EditField::EvseId,
        1 => EditField::ConnectorId,
        2 => EditField::Phases,
        3 => EditField::Voltage,
        4 => EditField::Current(0),
        5 => EditField::Current(1),
        6 => EditField::Current(2),
        7 => EditField::Power,
        8 => EditField::Frequency,
        9 => EditField::TotalEnergy,
        10 => EditField::SessionEnergy,
        11 => EditField::Soc,
        12 => EditField::Temperature,
        13 => EditField::Status,
        14 => EditField::ChargingState,
        15 => EditField::Rfid,
        _ => return None,
    })
}

pub(crate) fn edit_kind(s: &CsState, scope: Scope, cs: bool, field: EditField) -> Option<EditKind> {
    let evse = if cs { None } else { scope.evse };
    let conn = evse
        .and_then(|e| s.connector_by_evse(e))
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
        EditField::ChargingState => EditKind::Choice(choice(
            &CHARGING_STATE_CHOICES,
            conn.map_or("", |c| c.charging_state.as_str()),
        )),
        EditField::EvseId => EditKind::Number(number(conn.map_or(1.0, |c| c.evse_id as f64))),
        EditField::ConnectorId => {
            EditKind::Number(number(conn.map_or(0.0, |c| c.connector_id as f64)))
        }
        EditField::Voltage => EditKind::Number(number(conn.map_or(0.0, |c| c.voltage))),
        EditField::Current(i) => EditKind::Number(number(conn.map_or(0.0, |c| c.current[i]))),
        EditField::Power => EditKind::Number(number(conn.map_or(0.0, |c| c.power))),
        EditField::Frequency => EditKind::Number(number(conn.map_or(0.0, |c| c.frequency))),
        EditField::TotalEnergy => EditKind::Number(number(conn.map_or(0.0, |c| c.total_energy))),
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
        // OC-R-104's meter/modem identity fields are 1.6-only; the row map never produces them
        // for 2.0.1/2.1.
        EditField::Iccid
        | EditField::Imsi
        | EditField::MeterSerialNumber
        | EditField::MeterType => {
            return None;
        }
    })
}

pub(crate) fn apply_edit(s: &mut CsState, edit: &EditOverlay, value: ResolvedEdit) {
    // Resolve the targeted connector for connector-level fields.
    let conn_idx = edit
        .scope
        .evse
        .and_then(|e| s.connectors.iter().position(|c| c.evse_id == e))
        .or((!s.connectors.is_empty()).then_some(0));
    match value {
        ResolvedEdit::Choice(value) => {
            if let Some(i) = conn_idx {
                let c = &mut s.connectors[i];
                match edit.field {
                    EditField::Phases => c.phases = value,
                    EditField::Status => c.status = value,
                    EditField::ChargingState => {
                        if let Some(cs) = ChargingState::parse(&value) {
                            c.charging_state = cs;
                        }
                    }
                    _ => {}
                }
            }
        }
        ResolvedEdit::Number(value) => {
            if let Some(i) = conn_idx {
                let c = &mut s.connectors[i];
                match edit.field {
                    EditField::EvseId => c.evse_id = value as i64,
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
            _ => {}
        },
    }
}

fn status_notification(evse_id: i64, connector_id: i64, status: &str) -> serde_json::Value {
    serde_json::json!({
        "timestamp": rfc3339_now(),
        "connectorStatus": status,
        "evseId": evse_id,
        "connectorId": connector_id,
    })
}

pub(crate) fn connector_status_payload(
    s: &CsState,
    connector_id: i64,
) -> Option<serde_json::Value> {
    s.connector(connector_id)
        .map(|c| status_notification(c.evse_id, c.connector_id, &c.status))
}

pub(crate) fn state_payload(s: &CsState, name: &str, scope: Scope) -> serde_json::Value {
    let conn = scope
        .evse
        .and_then(|e| {
            scope
                .connector
                .and_then(|c| {
                    s.connectors
                        .iter()
                        .find(|x| x.evse_id == e && x.connector_id == c)
                })
                .or_else(|| s.connector_by_evse(e))
        })
        .or_else(|| s.connectors.first());
    let evse = conn.map_or(1, |c| c.evse_id);
    let cid = conn.map_or(1, |c| c.connector_id);
    let rfid = conn.map_or_default(|c| c.rfid.clone());
    match name {
        "Authorize" => serde_json::json!({
            "idToken": { "idToken": rfid, "type": "Central" },
        }),
        "BootNotification" => serde_json::json!({
            "reason": "PowerUp",
            "chargingStation": {
                "model": s.model,
                "vendorName": s.vendor,
                "serialNumber": s.serial_number,
                "firmwareVersion": s.firmware_version,
            },
        }),
        "Heartbeat" => serde_json::json!({}),
        "MeterValues" => serde_json::json!({
            "evseId": evse,
            "meterValue": conn.map(super::v2_0_1::state::ConnectorState::meter_value_json).unwrap_or(serde_json::json!([])),
        }),
        "StatusNotification" => {
            status_notification(evse, cid, conn.map_or("", |c| c.status.as_str()))
        }
        _ => serde_json::json!({}),
    }
}

/// Build a `TransactionEvent(Started)` for the connector resolved from `scope`, minting a tx id.
pub(crate) fn start_event(s: &mut CsState, scope: Scope) -> serde_json::Value {
    let idx = connector_index(s, scope);
    let Some(i) = idx else {
        return serde_json::json!({});
    };
    let CsState {
        connectors,
        profiles,
        ..
    } = s;
    let tx = connectors[i].start_tx(profiles);
    let seq = s.connectors[i].next_seq();
    s.connectors[i].status = "Occupied".to_string();
    s.connectors[i].session_energy = 0.0;
    let c = &s.connectors[i];
    serde_json::json!({
        "eventType": "Started",
        "timestamp": rfc3339_now(),
        "triggerReason": "Authorized",
        "seqNo": seq,
        "transactionInfo": { "transactionId": tx, "chargingState": c.charging_state.as_str() },
        "idToken": { "idToken": c.rfid, "type": "Central" },
        "evse": { "id": c.evse_id, "connectorId": c.connector_id },
    })
}

/// Build a `TransactionEvent(Ended)` for the connector resolved from `scope`, or `None` if idle.
pub(crate) fn stop_event(s: &mut CsState, scope: Scope) -> Option<serde_json::Value> {
    let i = connector_index(s, scope)?;
    let CsState {
        connectors,
        profiles,
        ..
    } = s;
    let c = &mut connectors[i];
    c.transaction_id.as_ref()?;
    let seq = c.next_seq();
    let tx = c.end_tx(profiles)?;
    Some(serde_json::json!({
        "eventType": "Ended",
        "timestamp": rfc3339_now(),
        "triggerReason": "StopAuthorized",
        "seqNo": seq,
        "transactionInfo": { "transactionId": tx, "chargingState": c.charging_state.as_str() },
        "idToken": { "idToken": c.rfid, "type": "Central" },
    }))
}

/// Builds a script's raw `TransactionEvent` for the running transaction of the connector `scope`
/// resolves to. Changes `s` only when it returns `Ok`. The error says why nothing is sent.
pub(crate) fn script_transaction_event<V: Version>(
    s: &mut CsState,
    scope: Scope,
    overrides: serde_json::Value,
) -> Result<serde_json::Value, String> {
    let index = connector_index(s, scope);
    let id = index
        .map(|i| s.connectors[i].connector_id)
        .or(scope.connector);
    let CsState {
        connectors,
        profiles,
        ..
    } = s;
    let running = index.and_then(|i| {
        let tx = connectors[i].transaction_id.clone()?;
        Some((&mut connectors[i], tx))
    });
    let name = id.map_or_else(String::new, |id| id.to_string());
    let Some((c, tx)) = running else {
        return Err(format!(
            "not sent: connector {name} has no running transaction"
        ));
    };

    let mut payload = V::default_action("TransactionEvent")
        .and_then(|a| V::encode_action(&a).ok())
        .unwrap_or_else(|| serde_json::json!({}));
    merge_overrides(
        &mut payload,
        serde_json::json!({
            "eventType": "Updated",
            "timestamp": rfc3339_now(),
            "seqNo": c.seq_no,
            "transactionInfo": { "transactionId": tx, "chargingState": c.charging_state.as_str() },
            "evse": { "id": c.evse_id, "connectorId": c.connector_id },
        }),
    );
    merge_overrides(&mut payload, overrides);
    V::decode_call("TransactionEvent", payload.clone())
        .map_err(|e| format!("invalid payload: {e}"))?;
    if payload["eventType"] == "Started" {
        return Err(format!(
            "not sent: connector {name} has a running transaction, use StartTransaction to start one"
        ));
    }

    c.next_seq();
    if payload["eventType"] == "Ended" {
        c.end_tx(profiles);
        payload["transactionInfo"]["chargingState"] = c.charging_state.as_str().into();
    }
    Ok(payload)
}

pub(crate) fn apply_post_send(
    s: &mut CsState,
    _name: &str,
    scope: Scope,
    started_tx: Option<&str>,
    _response: &serde_json::Value,
) {
    if let Some(tx_id) = started_tx
        && let Some(c) = scope.evse.and_then(|e| s.connector_mut_by_evse(e))
        && c.transaction_id.as_deref() == Some(tx_id)
    {
        c.tx_confirmed = true;
    }
}

pub(crate) fn rollback_tx(s: &mut CsState, scope: Scope, started_tx: Option<&str>) {
    let CsState {
        connectors,
        profiles,
        ..
    } = s;
    if let Some(tx_id) = started_tx
        && let Some(c) = scope
            .evse
            .and_then(|e| connectors.iter_mut().find(|c| c.evse_id == e))
        && c.transaction_id.as_deref() == Some(tx_id)
    {
        profiles.remove_tx(tx_id);
        c.transaction_id = None;
        c.tx_confirmed = false;
        c.status = "Available".to_string();
    }
}

pub(crate) fn active_meter_scopes(s: &CsState) -> Vec<Scope> {
    s.connectors
        .iter()
        .filter(|c| has_live_tx(c))
        .map(|c| Scope::evse(c.evse_id, None))
        .collect()
}

fn has_live_tx(c: &ConnectorState) -> bool {
    c.transaction_id.is_some() && c.tx_confirmed
}

/// The IDs of the live transactions on `connectors`, in that order.
pub(crate) fn live_transactions(s: &CsState, connectors: &[ConnectorRef]) -> Vec<String> {
    connectors
        .iter()
        .filter_map(|r| {
            s.connectors
                .iter()
                .find(|c| Some(c.evse_id) == r.evse && c.connector_id == r.connector)
        })
        .filter(|c| has_live_tx(c))
        .filter_map(|c| c.transaction_id.clone())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::module::ocpp::client::charging::{Assignment, ChargingProfile, Limit, ProfileStore};
    use crate::module::ocpp::client::view::ClientVersion;
    use ferrowl_ocpp::v2_1::enumerations::charging_profile_purpose::ChargingProfilePurposeEnumType as Purpose;

    /// A CS with the given EVSE ids seeded via `add_connector` at connector ids 1..=n.
    fn state_with(evses: &[i64]) -> CsState {
        let mut s = CsState::default();
        s.connectors.clear();
        for (i, &e) in evses.iter().enumerate() {
            assert!(s.add_connector(e, i as i64 + 1));
        }
        s
    }

    #[test]
    fn ut_inbound_evse_reads_nested_and_top_level() {
        assert_eq!(
            inbound_evse(&serde_json::json!({ "evse": { "id": 7 } })),
            Some(7)
        );
        assert_eq!(inbound_evse(&serde_json::json!({ "evseId": 4 })), Some(4));
        assert_eq!(inbound_evse(&serde_json::json!({ "connectorId": 2 })), None);
    }

    #[test]
    fn ut_inbound_scope_keys_by_evse_else_cs() {
        assert_eq!(
            inbound_scope(&serde_json::json!({ "evseId": 3 })),
            Scope::evse(3, None)
        );
        assert_eq!(inbound_scope(&serde_json::json!({})), Scope::CS);
    }

    #[test]
    /// OC-R-063 — an addressed EVSE the station lacks is reported; id 0 and absent are always valid.
    fn ut_unknown_evse_flags_missing_only() {
        let s = state_with(&[1, 2]);
        assert_eq!(
            unknown_evse(&serde_json::json!({ "evseId": 9 }), &s),
            Some(9)
        );
        assert_eq!(unknown_evse(&serde_json::json!({ "evseId": 2 }), &s), None);
        assert_eq!(unknown_evse(&serde_json::json!({ "evseId": 0 }), &s), None);
        assert_eq!(unknown_evse(&serde_json::json!({}), &s), None);
    }

    #[test]
    /// OC-R-058 — the generic view sees each connector's own state through `ClientState`.
    fn ut_client_state_surface_over_connectors() {
        let mut s = state_with(&[1, 2]);
        assert_eq!(s.connector_count(), 2);
        assert_eq!(s.connector_position(2), Some(1));
        assert_eq!(s.connector_position(99), None);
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
    /// OC-R-059 — the 2.x state-driven action set (built from state, no dialog).
    fn ut_state_driven_set_and_flags() {
        assert!(STATE_DRIVEN.contains(&"BootNotification"));
        assert!(STATE_DRIVEN.contains(&"Heartbeat"));
        assert!(!STATE_DRIVEN.contains(&"RequestStartTransaction"));
        assert!(has_tx_shortcuts());
        assert_eq!(config_title(), "Variables");
        assert_eq!(add_connector_placeholder(), "Add evse/connector");
    }

    #[test]
    fn ut_connector_index_resolves_scope_or_first() {
        let s = state_with(&[1, 5]);
        assert_eq!(connector_index(&s, Scope::evse(5, None)), Some(1));
        assert_eq!(connector_index(&s, Scope::CS), Some(0));
        assert_eq!(connector_index_for_state(&s, Scope::CS), None);
        assert_eq!(connector_index(&state_with(&[]), Scope::CS), None);
        assert_eq!(scope_of(&s, 1), Scope::evse(5, None));
    }

    #[test]
    fn ut_add_connector_parses_evse_slash_connector() {
        let mut s = state_with(&[]);
        assert_eq!(add_connector(&mut s, "2/3"), Some(3));
        assert_eq!(add_connector(&mut s, "7"), Some(7));
        assert_eq!(add_connector(&mut s, "bad"), None);
        assert_eq!(add_connector(&mut s, "2/3"), None); // duplicate connector id
        // Connectors sort by (evse, connector): (1,7) then (2,3).
        let r = connector_ref(&s, 1);
        assert_eq!((r.evse, r.connector), (Some(2), 3));
    }

    #[test]
    fn ut_seed_connector_defaults_evse_to_one() {
        let mut s = state_with(&[]);
        seed_connector(
            &mut s,
            &ConnectorRef {
                evse: None,
                connector: 4,
            },
        );
        assert_eq!(s.connectors[0].evse_id, 1);
        assert_eq!(s.connectors[0].connector_id, 4);
    }

    #[test]
    fn ut_conn_edit_field_maps_rows_and_bounds() {
        assert!(matches!(conn_edit_field(0), Some(EditField::EvseId)));
        assert!(matches!(conn_edit_field(4), Some(EditField::Current(0))));
        assert!(matches!(conn_edit_field(13), Some(EditField::Status)));
        assert!(matches!(
            conn_edit_field(14),
            Some(EditField::ChargingState)
        ));
        assert!(matches!(conn_edit_field(15), Some(EditField::Rfid)));
        assert!(conn_edit_field(16).is_none()); // Charge Limit row is read-only
    }

    #[test]
    /// OC-R-198 — the charging state edit offers exactly the five OCPP names.
    fn ut_charging_state_choices_are_the_five_names() {
        assert_eq!(
            CHARGING_STATE_CHOICES,
            [
                "Charging",
                "EVConnected",
                "SuspendedEV",
                "SuspendedEVSE",
                "Idle"
            ]
        );
        for n in CHARGING_STATE_CHOICES {
            assert!(ChargingState::parse(n).is_some());
        }
    }

    #[test]
    /// OC-R-198 — the charging state is edited through a choice list like the status.
    fn ut_charging_state_edit_is_a_choice() {
        let s = state_with(&[1]);
        assert!(matches!(
            edit_kind(&s, Scope::evse(1, None), false, EditField::ChargingState),
            Some(EditKind::Choice(_))
        ));
    }

    #[test]
    fn ut_edit_kind_picks_widget_per_field() {
        let s = state_with(&[1]);
        let sc = Scope::evse(1, None);
        assert!(matches!(
            edit_kind(&s, sc, false, EditField::Status),
            Some(EditKind::Choice(_))
        ));
        assert!(matches!(
            edit_kind(&s, sc, false, EditField::Voltage),
            Some(EditKind::Number(_))
        ));
        assert!(matches!(
            edit_kind(&s, sc, true, EditField::Model),
            Some(EditKind::Text(_))
        ));
    }

    #[test]
    /// OC-R-059 — state-driven request payloads are assembled entirely from observed state.
    fn ut_state_payload_built_from_state() {
        let s = state_with(&[1]);
        let sc = Scope::evse(1, None);
        assert_eq!(
            state_payload(&s, "BootNotification", sc)["chargingStation"]["model"],
            "Ferrowl-EVSE"
        );
        assert_eq!(state_payload(&s, "Heartbeat", sc), serde_json::json!({}));
        assert_eq!(state_payload(&s, "MeterValues", sc)["evseId"], 1);
        assert_eq!(
            state_payload(&s, "StatusNotification", sc)["connectorStatus"],
            "Available"
        );
        assert_eq!(
            state_payload(&s, "Authorize", sc)["idToken"]["idToken"],
            "DEADBEEF"
        );
        assert_eq!(state_payload(&s, "Unknown", sc), serde_json::json!({}));
    }

    #[test]
    /// OC-R-070 — a started transaction mints an id and puts the connector into the in-use status.
    fn ut_start_event_mints_tx_and_occupies() {
        let mut s = state_with(&[1]);
        let ev = start_event(&mut s, Scope::evse(1, None));
        assert_eq!(ev["eventType"], "Started");
        assert!(ev["transactionInfo"]["transactionId"].is_string());
        assert_eq!(s.connectors[0].status, "Occupied");
        assert_eq!(s.connectors[0].session_energy, 0.0);
        assert!(s.connectors[0].transaction_id.is_some());
    }

    #[test]
    /// OC-R-203, OC-R-204 — a started transaction reports the connector's charging state and leaves it unchanged.
    fn ut_start_event_reports_and_keeps_charging_state() {
        let mut s = state_with(&[1]);
        s.connectors[0].charging_state = ChargingState::EVConnected;
        let ev = start_event(&mut s, Scope::evse(1, None));
        assert_eq!(ev["transactionInfo"]["chargingState"], "EVConnected");
        assert_eq!(s.connectors[0].charging_state, ChargingState::EVConnected);
    }

    #[test]
    /// OC-R-203, OC-R-205, OC-R-206 — ending a transaction sets the charging state to `Idle` before the event is built, so the event reports `Idle`.
    fn ut_stop_event_sets_idle_before_building() {
        let mut s = state_with(&[1]);
        start_event(&mut s, Scope::evse(1, None));
        s.connectors[0].charging_state = ChargingState::Charging;
        let ev = stop_event(&mut s, Scope::evse(1, None)).expect("an active transaction ends");
        assert_eq!(ev["transactionInfo"]["chargingState"], "Idle");
        assert_eq!(s.connectors[0].charging_state, ChargingState::Idle);
    }

    #[test]
    /// OC-R-203 — start and stop events with a charging state decode against both 2.x request types.
    fn ut_start_stop_events_decode_with_charging_state() {
        use ferrowl_ocpp::v2_0_1::enumerations::ChargingStateEnumType as E0;
        use ferrowl_ocpp::v2_1::enumerations::ChargingStateEnumType as E1;
        use ferrowl_ocpp::{Action21, Action201, V2_0_1, V2_1, Version};
        let mut s = state_with(&[1]);
        s.connectors[0].charging_state = ChargingState::EVConnected;
        let start = start_event(&mut s, Scope::evse(1, None));
        let stop = stop_event(&mut s, Scope::evse(1, None)).expect("an active transaction ends");
        let (Action201::TransactionEvent(a), Action201::TransactionEvent(b)) = (
            V2_0_1::decode_call("TransactionEvent", start.clone()).expect("2.0.1 start decodes"),
            V2_0_1::decode_call("TransactionEvent", stop.clone()).expect("2.0.1 stop decodes"),
        ) else {
            panic!("TransactionEvent expected");
        };
        assert_eq!(a.transaction_info.charging_state, Some(E0::EVConnected));
        assert_eq!(b.transaction_info.charging_state, Some(E0::Idle));
        let (Action21::TransactionEvent(a), Action21::TransactionEvent(b)) = (
            V2_1::decode_call("TransactionEvent", start).expect("2.1 start decodes"),
            V2_1::decode_call("TransactionEvent", stop).expect("2.1 stop decodes"),
        ) else {
            panic!("TransactionEvent expected");
        };
        assert_eq!(a.transaction_info.charging_state, Some(E1::EVConnected));
        assert_eq!(b.transaction_info.charging_state, Some(E1::Idle));
    }

    /// A profile with the given ID that is valid from time 0 on. The transaction `transaction`
    /// owns it when `purpose` is `TxProfile`.
    fn profile(id: i64, purpose: Purpose, evse: i64, transaction: &str) -> ChargingProfile {
        ChargingProfile {
            id,
            assignment: Assignment::resolve(
                purpose,
                evse,
                None,
                &[(evse, transaction.to_string())],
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

    #[test]
    /// OC-R-072 — ending a transaction removes its `TxProfile` profiles only.
    fn ut_stop_event_clears_tx_and_tx_scoped_limit() {
        let mut s = state_with(&[1]);
        start_event(&mut s, Scope::evse(1, None));
        let tx = s.connectors[0].transaction_id.clone().expect("started");
        let default = profile(2, Purpose::TxDefaultProfile, 1, "");
        s.profiles = store(&[profile(1, Purpose::TxProfile, 1, &tx), default.clone()]);
        let ev = stop_event(&mut s, Scope::evse(1, None)).unwrap();
        assert_eq!(ev["eventType"], "Ended");
        assert_eq!(s.connectors[0].status, "Available");
        assert_eq!(s.connectors[0].transaction_id, None);
        assert_eq!(s.profiles, store(&[default]));
    }

    #[test]
    /// OC-E-139 — a transaction started over a running one removes the older `TxProfile` profiles.
    fn ut_new_transaction_drops_the_older_tx_profiles() {
        let mut s = state_with(&[1]);
        start_event(&mut s, Scope::evse(1, None));
        let tx = s.connectors[0].transaction_id.clone().expect("started");
        let default = profile(2, Purpose::TxDefaultProfile, 1, "");
        s.profiles = store(&[profile(1, Purpose::TxProfile, 1, &tx), default.clone()]);
        start_event(&mut s, Scope::evse(1, None));
        assert_ne!(s.connectors[0].transaction_id, Some(tx));
        assert_eq!(s.profiles, store(&[default]));
    }

    #[test]
    /// OC-E-137 — a removed connector takes its profiles along, those for EVSE 0 stay.
    fn ut_removed_connector_takes_its_profiles_along() {
        let station = profile(3, Purpose::ChargingStationMaxProfile, 0, "");
        let other = profile(4, Purpose::TxDefaultProfile, 2, "");
        let mut s = state_with(&[1, 2]);
        s.connectors[0].transaction_id = Some("tx-1".into());
        let evse = s.connectors[0].evse_id;
        assert_eq!(evse, 1);
        s.connectors[1].evse_id = 2;
        s.profiles = store(&[
            profile(1, Purpose::TxProfile, 1, "tx-1"),
            profile(2, Purpose::TxDefaultProfile, 1, ""),
            station.clone(),
            other.clone(),
        ]);
        s.remove_connector_at(0);
        assert_eq!(s.profiles, store(&[station, other]));
    }

    #[test]
    /// OC-E-137 — while another connector has the EVSE ID, only the removed one's `TxProfile` goes.
    fn ut_removed_connector_with_a_shared_id_drops_only_its_tx_profiles() {
        let default = profile(2, Purpose::TxDefaultProfile, 1, "");
        let mut s = state_with(&[1, 2]);
        s.connectors[0].transaction_id = Some("tx-1".into());
        s.connectors[1].evse_id = 1;
        s.profiles = store(&[profile(1, Purpose::TxProfile, 1, "tx-1"), default.clone()]);
        s.remove_connector_at(0);
        assert_eq!(s.profiles, store(&[default]));
    }

    #[test]
    fn ut_stop_event_none_when_idle() {
        let mut s = state_with(&[1]);
        assert!(stop_event(&mut s, Scope::evse(1, None)).is_none());
    }

    #[test]
    fn ut_apply_post_send_confirms_started_tx() {
        let mut s = state_with(&[1]);
        let tx = s.connectors[0].start_tx(&mut s.profiles);
        apply_post_send(
            &mut s,
            "TransactionEvent",
            Scope::evse(1, None),
            Some(&tx),
            &serde_json::json!({}),
        );
        assert!(s.connectors[0].tx_confirmed);
    }

    #[test]
    /// OC-R-070, OC-E-140 — a failed start rolls the connector back to available with no transaction
    /// and removes its `TxProfile`.
    fn ut_rollback_tx_reverts_started_connector() {
        let mut s = state_with(&[1]);
        let tx = s.connectors[0].start_tx(&mut s.profiles);
        s.profiles = store(&[profile(1, Purpose::TxProfile, 1, &tx)]);
        s.connectors[0].status = "Occupied".to_string();
        rollback_tx(&mut s, Scope::evse(1, None), Some(&tx));
        assert_eq!(s.connectors[0].transaction_id, None);
        assert_eq!(s.profiles, ProfileStore::default());
        assert!(!s.connectors[0].tx_confirmed);
        assert_eq!(s.connectors[0].status, "Available");
    }

    #[test]
    /// OC-R-061 — auto MeterValues target only connectors with a live, confirmed transaction.
    fn ut_active_meter_scopes_only_confirmed_tx() {
        let mut s = state_with(&[1, 2]);
        s.connectors[0].start_tx(&mut s.profiles);
        s.connectors[0].tx_confirmed = true;
        s.connectors[1].start_tx(&mut s.profiles); // unconfirmed
        assert_eq!(active_meter_scopes(&s), vec![Scope::evse(1, None)]);
    }

    /// A CS whose first connector runs a transaction, with the ID its `Started` event carried.
    fn started(evses: &[i64]) -> (CsState, serde_json::Value) {
        let mut s = state_with(evses);
        let start = start_event(&mut s, Scope::evse(evses[0], None));
        (s, start["transactionInfo"]["transactionId"].clone())
    }

    #[test]
    /// OC-R-270, OC-R-271, OC-R-272, OC-R-273, OC-R-278, OC-R-209 — a script's event carries the running transaction's ID and next sequence number, the current time, the EVSE and connector, the charging state and the type `Updated`.
    fn ut_script_event_describes_the_running_transaction() {
        fn check<V: Version>() {
            let (mut s, tx) = started(&[1]);
            s.connectors[0].charging_state = ChargingState::SuspendedEVSE;
            let at = Scope::evse(1, Some(1));
            let before = rfc3339_now();
            let ev = script_transaction_event::<V>(&mut s, at, serde_json::json!({}))
                .expect("the transaction runs");
            let after = rfc3339_now();
            assert_eq!(ev["eventType"], "Updated");
            assert_eq!(ev["transactionInfo"]["transactionId"], tx);
            assert_eq!(ev["transactionInfo"]["chargingState"], "SuspendedEVSE");
            assert_eq!(ev["seqNo"], 1);
            assert_eq!(ev["evse"], serde_json::json!({ "id": 1, "connectorId": 1 }));
            let stamp = ev["timestamp"].as_str().expect("a timestamp");
            assert!(
                before.as_str() <= stamp && stamp <= after.as_str(),
                "{stamp}"
            );
            assert!(V::decode_call("TransactionEvent", ev).is_ok());
            let next = script_transaction_event::<V>(&mut s, at, serde_json::json!({}))
                .expect("the transaction runs");
            assert_eq!(next["seqNo"], 2);
        }
        check::<ferrowl_ocpp::V2_0_1>();
        check::<ferrowl_ocpp::V2_1>();
    }

    #[test]
    /// OC-E-148 — without an override the event carries the first trigger reason of its version.
    fn ut_script_event_default_trigger_reason() {
        fn check<V: Version>(expected: &str) {
            let (mut s, _) = started(&[1]);
            let ev =
                script_transaction_event::<V>(&mut s, Scope::evse(1, None), serde_json::json!({}))
                    .expect("the transaction runs");
            assert_eq!(ev["triggerReason"], expected);
        }
        check::<ferrowl_ocpp::V2_0_1>("Authorized");
        check::<ferrowl_ocpp::V2_1>("AbnormalCondition");
    }

    #[test]
    /// OC-R-274, OC-E-143 — an override replaces the filled-in value, and the transaction's own count goes on as without it.
    fn ut_script_event_overrides_win() {
        fn check<V: Version>() {
            let (mut s, _) = started(&[1]);
            let at = Scope::evse(1, None);
            let overrides = serde_json::json!({
                "seqNo": 99,
                "timestamp": "2026-01-01T00:00:00Z",
                "triggerReason": "ChargingStateChanged",
            });
            let ev =
                script_transaction_event::<V>(&mut s, at, overrides).expect("the transaction runs");
            assert_eq!(ev["seqNo"], 99);
            assert_eq!(ev["timestamp"], "2026-01-01T00:00:00Z");
            assert_eq!(ev["triggerReason"], "ChargingStateChanged");
            let next = script_transaction_event::<V>(&mut s, at, serde_json::json!({}))
                .expect("the transaction runs");
            assert_eq!(next["seqNo"], 2);
        }
        check::<ferrowl_ocpp::V2_0_1>();
        check::<ferrowl_ocpp::V2_1>();
    }

    #[test]
    /// OC-R-275, OC-R-072, OC-R-205, OC-R-206 — a script's `Ended` removes the transaction and its `TxProfile` profiles, sets `Available` and `Idle`, and reports `Idle`.
    fn ut_script_ended_ends_the_transaction() {
        fn check<V: Version>() {
            let (mut s, tx) = started(&[1]);
            let default = profile(2, Purpose::TxDefaultProfile, 1, "");
            let running = tx.as_str().expect("a started transaction");
            s.profiles = store(&[profile(1, Purpose::TxProfile, 1, running), default.clone()]);
            s.connectors[0].charging_state = ChargingState::Charging;
            let ev = script_transaction_event::<V>(
                &mut s,
                Scope::evse(1, None),
                serde_json::json!({
                    "eventType": "Ended",
                    "triggerReason": "EnergyLimitReached",
                }),
            )
            .expect("the transaction runs");
            assert_eq!(ev["triggerReason"], "EnergyLimitReached");
            assert_eq!(ev["transactionInfo"]["transactionId"], tx);
            assert_eq!(ev["transactionInfo"]["chargingState"], "Idle");
            let c = &s.connectors[0];
            assert_eq!(c.transaction_id, None);
            assert_eq!(c.status, "Available");
            assert_eq!(c.charging_state, ChargingState::Idle);
            assert_eq!(s.profiles, store(&[default]));
        }
        check::<ferrowl_ocpp::V2_0_1>();
        check::<ferrowl_ocpp::V2_1>();
    }

    #[test]
    /// OC-R-276 — without a running transaction no event of any type is built.
    fn ut_script_event_without_transaction_is_refused() {
        fn check<V: Version>() {
            let mut s = state_with(&[1]);
            for overrides in [
                serde_json::json!({}),
                serde_json::json!({ "eventType": "Started" }),
                serde_json::json!({ "eventType": "Updated" }),
                serde_json::json!({ "eventType": "Ended" }),
            ] {
                assert_eq!(
                    script_transaction_event::<V>(&mut s, Scope::evse(1, None), overrides),
                    Err("not sent: connector 1 has no running transaction".to_string())
                );
            }
            assert_eq!(s.connectors[0].seq_no, 0);
            s.connectors.clear();
            assert_eq!(
                script_transaction_event::<V>(
                    &mut s,
                    Scope::evse(1, Some(7)),
                    serde_json::json!({}),
                ),
                Err("not sent: connector 7 has no running transaction".to_string())
            );
        }
        check::<ferrowl_ocpp::V2_0_1>();
        check::<ferrowl_ocpp::V2_1>();
    }

    #[test]
    /// OC-E-101, OC-E-144 — overrides that make the payload invalid build no event and change neither the count nor the transaction.
    fn ut_script_event_invalid_payload_changes_nothing() {
        fn check<V: Version>() {
            let (mut s, tx) = started(&[1]);
            for overrides in [
                serde_json::json!({ "transactionInfo": "x" }),
                serde_json::json!({ "evse": "x" }),
                serde_json::json!({ "eventType": "Ended", "seqNo": "x" }),
            ] {
                let refused =
                    script_transaction_event::<V>(&mut s, Scope::evse(1, None), overrides)
                        .expect_err("the payload does not decode");
                assert!(refused.starts_with("invalid payload: "), "{refused}");
            }
            let c = &s.connectors[0];
            assert_eq!(c.seq_no, 1);
            assert_eq!(c.transaction_id.as_deref(), tx.as_str());
            assert_eq!(c.status, "Occupied");
        }
        check::<ferrowl_ocpp::V2_0_1>();
        check::<ferrowl_ocpp::V2_1>();
    }

    #[test]
    /// OC-R-271 — a script event takes the number after the one a triggered event of the same transaction took.
    fn ut_script_event_follows_a_triggered_one() {
        fn check<V: ClientVersion<Cs = CsState>>() {
            let (mut s, tx) = started(&[1]);
            let id = tx.as_str().expect("a started transaction");
            let (_, triggered) =
                V::triggered_transaction_event(&mut s, id).expect("the transaction runs");
            let triggered = V::encode_action(&triggered).expect("action encodes");
            let ev =
                script_transaction_event::<V>(&mut s, Scope::evse(1, None), serde_json::json!({}))
                    .expect("the transaction runs");
            assert_eq!(triggered["seqNo"], 1);
            assert_eq!(ev["seqNo"], 2);
        }
        check::<ferrowl_ocpp::V2_0_1>();
        check::<ferrowl_ocpp::V2_1>();
    }

    #[test]
    /// OC-E-146 — a `Started` during a running transaction is refused and uses no sequence number.
    fn ut_script_started_is_refused() {
        fn check<V: Version>() {
            let (mut s, tx) = started(&[1]);
            assert_eq!(
                script_transaction_event::<V>(
                    &mut s,
                    Scope::evse(1, None),
                    serde_json::json!({ "eventType": "Started" }),
                ),
                Err("not sent: connector 1 has a running transaction, use StartTransaction to start one".to_string())
            );
            assert_eq!(s.connectors[0].seq_no, 1);
            assert_eq!(s.connectors[0].transaction_id.as_deref(), tx.as_str());
        }
        check::<ferrowl_ocpp::V2_0_1>();
        check::<ferrowl_ocpp::V2_1>();
    }

    #[test]
    /// OC-E-147 — a connector ID the station does not have resolves as it does for the start shortcut.
    fn ut_script_event_unknown_connector_uses_the_first() {
        fn check<V: Version>() {
            for (evses, evse) in [([1, 2], 1), ([2, 3], 2)] {
                let mut s = state_with(&evses);
                let at = Scope::evse(1, Some(99));
                let start = start_event(&mut s, at);
                let ev = script_transaction_event::<V>(&mut s, at, serde_json::json!({}))
                    .expect("the transaction runs");
                assert_eq!(
                    ev["transactionInfo"]["transactionId"],
                    start["transactionInfo"]["transactionId"]
                );
                assert_eq!(
                    ev["evse"],
                    serde_json::json!({ "id": evse, "connectorId": 1 })
                );
            }
        }
        check::<ferrowl_ocpp::V2_0_1>();
        check::<ferrowl_ocpp::V2_1>();
    }

    #[test]
    /// OC-E-102 — an event for any connector of an EVSE uses the first connector's transaction, sequence number, connector ID and charging state.
    fn ut_script_event_shared_evse_uses_the_first_connector() {
        fn check<V: Version>() {
            let (mut s, tx) = started(&[1, 1]);
            s.connectors[0].charging_state = ChargingState::SuspendedEV;
            s.connectors[1].charging_state = ChargingState::Charging;
            let second = (s.connectors[1].seq_no, s.connectors[1].status.clone());
            let ev = script_transaction_event::<V>(
                &mut s,
                Scope::evse(1, Some(2)),
                serde_json::json!({}),
            )
            .expect("the transaction runs");
            assert_eq!(ev["transactionInfo"]["transactionId"], tx);
            assert_eq!(ev["transactionInfo"]["chargingState"], "SuspendedEV");
            assert_eq!(ev["seqNo"], 1);
            assert_eq!(ev["evse"]["connectorId"], 1);
            let c = &s.connectors[1];
            assert_eq!((c.seq_no, c.status.clone()), second);
            assert_eq!(c.transaction_id, None);
            assert_eq!(c.charging_state, ChargingState::Charging);
        }
        check::<ferrowl_ocpp::V2_0_1>();
        check::<ferrowl_ocpp::V2_1>();
    }
}
