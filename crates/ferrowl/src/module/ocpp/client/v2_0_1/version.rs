//! OCPP 2.0.1 binding for the generic charging-station view. The `ClientState` surface over
//! `CsState` and the `ClientVersion` method bodies are shared with 2.1 as plain free functions in
//! [`v2_common`](crate::module::ocpp::client::v2_common); this `impl` wires in the 2.0.1 inbound
//! handler and action specs (the two seams that actually differ per version).

use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use parking_lot::RwLock;

use crate::module::ocpp::action_dialog::ActionSpec;
use crate::module::ocpp::client::backend::{Messages, OcppSender, rfc3339_now};
use crate::module::ocpp::client::handler::CsStateHandler;
use crate::module::ocpp::client::v2_0_1::state::CsState;
use crate::module::ocpp::client::v2_common as common;
use crate::module::ocpp::client::view::{
    ClientVersion, EditField, EditKind, EditOverlay, ResolvedEdit,
};
use crate::module::ocpp::config::device::ConnectorRef;
use crate::module::ocpp::scope::Scope;
use ferrowl_ocpp::v2_0_1::datatypes::meter_value::MeterValueType;
use ferrowl_ocpp::v2_0_1::datatypes::transaction::TransactionType;
use ferrowl_ocpp::v2_0_1::enumerations::boot_reason::BootReasonEnumType;
use ferrowl_ocpp::v2_0_1::enumerations::reading_context::ReadingContextEnumType;
use ferrowl_ocpp::v2_0_1::enumerations::transaction_event::TransactionEventEnumType;
use ferrowl_ocpp::v2_0_1::enumerations::trigger_reason::TriggerReasonEnumType;
use ferrowl_ocpp::v2_0_1::messages::transaction_event::TransactionEventRequest;
use ferrowl_ocpp::{Action201, V2_0_1, Version};

fn mark_samples(meter_value: &mut [MeterValueType]) {
    for value in meter_value {
        for sample in &mut value.sampled_value {
            sample.context = Some(ReadingContextEnumType::Trigger);
        }
    }
}

impl ClientVersion for V2_0_1 {
    type Cs = CsState;
    type Handler = CsStateHandler<V2_0_1>;

    fn handler(
        online: Arc<AtomicBool>,
        messages: Messages,
        state: Arc<RwLock<CsState>>,
        sender: OcppSender<V2_0_1>,
    ) -> CsStateHandler<V2_0_1> {
        CsStateHandler::new(online, messages, state, sender)
    }

    fn state_driven() -> &'static [&'static str] {
        &common::STATE_DRIVEN
    }

    fn config_title() -> &'static str {
        common::config_title()
    }

    fn add_connector_placeholder() -> &'static str {
        common::add_connector_placeholder()
    }

    fn has_tx_shortcuts() -> bool {
        common::has_tx_shortcuts()
    }

    fn action_spec(name: &str) -> Option<ActionSpec> {
        crate::module::ocpp::spec::v2_0_1::action_spec(name)
    }

    fn json_actions() -> &'static [&'static str] {
        crate::module::ocpp::spec::v2_0_1::json_actions()
    }

    fn json_template(name: &str) -> Option<serde_json::Value> {
        crate::module::ocpp::spec::v2_0_1::json_template(name)
    }

    fn prefill_from_state(
        s: &CsState,
        name: &str,
        scope: Scope,
        payload: serde_json::Value,
    ) -> serde_json::Value {
        if name != "TransactionEvent" {
            return payload;
        }
        let Some(i) = common::connector_index(s, scope) else {
            return payload;
        };
        match V2_0_1::decode_call(name, payload.clone()) {
            Ok(ferrowl_ocpp::Action201::TransactionEvent(mut req)) => {
                req.transaction_info.charging_state = Some(s.connectors[i].charging_state.into());
                V2_0_1::encode_action(&ferrowl_ocpp::Action201::TransactionEvent(req))
                    .unwrap_or(payload)
            }
            _ => payload,
        }
    }

    fn scope_of(s: &CsState, idx: usize) -> Scope {
        common::scope_of(s, idx)
    }

    fn connector_index(s: &CsState, scope: Scope) -> Option<usize> {
        common::connector_index(s, scope)
    }

    fn connector_index_for_state(s: &CsState, scope: Scope) -> Option<usize> {
        common::connector_index_for_state(s, scope)
    }

    fn add_connector(s: &mut CsState, raw: &str) -> Option<i64> {
        common::add_connector(s, raw)
    }

    fn seed_connector(s: &mut CsState, c: &ConnectorRef) {
        common::seed_connector(s, c)
    }

    fn connector_ref(s: &CsState, idx: usize) -> ConnectorRef {
        common::connector_ref(s, idx)
    }

    fn conn_edit_field(row: usize) -> Option<EditField> {
        common::conn_edit_field(row)
    }

    fn edit_kind(s: &CsState, scope: Scope, cs: bool, field: EditField) -> Option<EditKind> {
        common::edit_kind(s, scope, cs, field)
    }

    fn apply_edit(s: &mut CsState, edit: &EditOverlay, value: ResolvedEdit) {
        common::apply_edit(s, edit, value)
    }

    fn connector_status_payload(s: &CsState, connector_id: i64) -> Option<serde_json::Value> {
        common::connector_status_payload(s, connector_id)
    }

    fn mark_triggered(action: &mut Self::Action) {
        match action {
            Action201::BootNotification(req) => req.reason = BootReasonEnumType::Triggered,
            Action201::MeterValues(req) => mark_samples(&mut req.meter_value),
            Action201::TransactionEvent(req) => {
                mark_samples(req.meter_value.as_deref_mut().unwrap_or_default())
            }
            _ => {}
        }
    }

    fn triggered_transaction_event(
        s: &mut CsState,
        transaction_id: &str,
    ) -> Option<(Scope, Action201)> {
        let c = s
            .connectors
            .iter_mut()
            .find(|c| c.transaction_id.as_deref() == Some(transaction_id))?;
        let seq_no = c.next_seq();
        let meter_value = serde_json::from_value(c.meter_value_json()).ok();
        let event = Action201::TransactionEvent(Box::new(TransactionEventRequest {
            event_type: TransactionEventEnumType::Updated,
            meter_value,
            seq_no,
            timestamp: rfc3339_now().parse().expect("rfc3339_now returns RFC 3339"),
            trigger_reason: TriggerReasonEnumType::Trigger,
            transaction_info: TransactionType {
                charging_state: Some(c.charging_state.into()),
                transaction_id: transaction_id.to_string(),
                ..Default::default()
            },
            ..Default::default()
        }));
        Some((Scope::evse(c.evse_id, None), event))
    }

    fn state_payload(s: &CsState, name: &str, scope: Scope) -> serde_json::Value {
        common::state_payload(s, name, scope)
    }

    fn start_event(s: &mut CsState, scope: Scope) -> serde_json::Value {
        common::start_event(s, scope)
    }

    fn stop_event(s: &mut CsState, scope: Scope) -> Option<serde_json::Value> {
        common::stop_event(s, scope)
    }

    fn script_transaction_event(
        s: &mut CsState,
        scope: Scope,
        overrides: serde_json::Value,
    ) -> Result<serde_json::Value, String> {
        common::script_transaction_event::<V2_0_1>(s, scope, overrides)
    }

    fn apply_post_send(
        s: &mut CsState,
        name: &str,
        scope: Scope,
        started_tx: Option<&str>,
        response: &serde_json::Value,
    ) {
        common::apply_post_send(s, name, scope, started_tx, response)
    }

    fn rollback_tx(s: &mut CsState, scope: Scope, started_tx: Option<&str>) {
        common::rollback_tx(s, scope, started_tx)
    }

    fn active_meter_scopes(s: &CsState) -> Vec<Scope> {
        common::active_meter_scopes(s)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn state() -> CsState {
        let mut s = CsState::default();
        s.connectors.clear();
        assert!(s.add_connector(1, 1));
        s
    }

    #[test]
    /// OC-R-059 — the 2.0.1 binding exposes the shared state-driven set and per-version specs.
    fn ut_static_seams() {
        assert!(<V2_0_1 as ClientVersion>::state_driven().contains(&"BootNotification"));
        assert_eq!(<V2_0_1 as ClientVersion>::config_title(), "Variables");
        assert!(<V2_0_1 as ClientVersion>::has_tx_shortcuts());
        assert!(!<V2_0_1 as ClientVersion>::json_actions().is_empty());
        assert!(<V2_0_1 as ClientVersion>::action_spec("GetVariables").is_some());
    }

    #[test]
    /// OC-R-058 — connector-addressing seams delegate to the shared 2.x logic.
    fn ut_connector_seams_delegate() {
        let mut s = state();
        let sc = Scope::evse(1, None);
        assert_eq!(<V2_0_1 as ClientVersion>::connector_index(&s, sc), Some(0));
        assert_eq!(<V2_0_1 as ClientVersion>::scope_of(&s, 0), sc);
        assert_eq!(
            <V2_0_1 as ClientVersion>::add_connector(&mut s, "2/4"),
            Some(4)
        );
        assert!(matches!(
            <V2_0_1 as ClientVersion>::conn_edit_field(0),
            Some(EditField::EvseId)
        ));
        assert!(matches!(
            <V2_0_1 as ClientVersion>::edit_kind(&s, sc, false, EditField::Voltage),
            Some(EditKind::Number(_))
        ));
    }

    #[test]
    /// OC-R-070 — the transaction-shortcut seams (start/stop/rollback) delegate to shared 2.x logic.
    fn ut_transaction_seams_delegate() {
        let mut s = state();
        let sc = Scope::evse(1, None);
        let ev = <V2_0_1 as ClientVersion>::start_event(&mut s, sc);
        assert_eq!(ev["eventType"], "Started");
        assert_eq!(
            <V2_0_1 as ClientVersion>::state_payload(&s, "Heartbeat", sc),
            serde_json::json!({})
        );
        assert!(<V2_0_1 as ClientVersion>::stop_event(&mut s, sc).is_some());
        assert!(<V2_0_1 as ClientVersion>::active_meter_scopes(&s).is_empty());
    }

    #[test]
    /// OC-R-207 — the prefill sets `transactionInfo.chargingState` from the connector, on the template and on the skeleton, and the result still decodes.
    fn ut_prefill_sets_charging_state_from_connector() {
        use crate::module::ocpp::client::v2_0_1::state::ChargingState;
        let mut s = state();
        s.connectors[0].charging_state = ChargingState::SuspendedEV;
        let sc = Scope::evse(1, None);
        let template = <V2_0_1 as ClientVersion>::json_template("TransactionEvent")
            .expect("TransactionEvent has a template");
        let skeleton = <V2_0_1 as ferrowl_ocpp::Version>::default_action("TransactionEvent")
            .and_then(|a| <V2_0_1 as ferrowl_ocpp::Version>::encode_action(&a).ok())
            .expect("TransactionEvent has a skeleton");
        for base in [template, skeleton] {
            let out =
                <V2_0_1 as ClientVersion>::prefill_from_state(&s, "TransactionEvent", sc, base);
            assert_eq!(out["transactionInfo"]["chargingState"], "SuspendedEV");
            assert!(
                <V2_0_1 as ferrowl_ocpp::Version>::decode_call("TransactionEvent", out).is_ok()
            );
        }
    }

    #[test]
    /// OC-R-207 — the charge-point scope reads the first connector, an EVSE scope reads its own.
    fn ut_prefill_charge_point_scope_reads_first_connector() {
        use crate::module::ocpp::client::v2_0_1::state::ChargingState;
        let mut s = state();
        assert!(s.add_connector(2, 2));
        s.connectors[0].charging_state = ChargingState::Charging;
        s.connectors[1].charging_state = ChargingState::SuspendedEVSE;
        let t = <V2_0_1 as ClientVersion>::json_template("TransactionEvent").expect("template");
        let at = |sc| {
            <V2_0_1 as ClientVersion>::prefill_from_state(&s, "TransactionEvent", sc, t.clone())
                ["transactionInfo"]["chargingState"]
                .clone()
        };
        assert_eq!(at(Scope::CS), "Charging");
        assert_eq!(at(Scope::evse(2, None)), "SuspendedEVSE");
    }

    #[test]
    /// OC-E-100 — with no connector the template keeps its fixed `chargingState`.
    fn ut_prefill_without_connector_keeps_template() {
        let mut s = state();
        s.connectors.clear();
        let t = <V2_0_1 as ClientVersion>::json_template("TransactionEvent").expect("template");
        let out = <V2_0_1 as ClientVersion>::prefill_from_state(
            &s,
            "TransactionEvent",
            Scope::evse(1, None),
            t.clone(),
        );
        assert_eq!(out, t);
        assert_eq!(out["transactionInfo"]["chargingState"], "Charging");
    }

    #[test]
    fn ut_prefill_unknown_evse_reads_first_connector() {
        let s = state();
        let t = <V2_0_1 as ClientVersion>::json_template("TransactionEvent").expect("template");
        let out = <V2_0_1 as ClientVersion>::prefill_from_state(
            &s,
            "TransactionEvent",
            Scope::evse(9, Some(9)),
            t,
        );
        assert_eq!(out["transactionInfo"]["chargingState"], "Idle");
    }

    #[test]
    /// OC-E-102 — on an EVSE with several connectors the prefill and the transaction events use the first connector's charging state.
    fn ut_shared_evse_uses_first_connector() {
        use crate::module::ocpp::client::lua_sim::ClientFields;
        use crate::module::ocpp::client::v2_0_1::state::ChargingState;
        use ferrowl_lua::module::ValueType;
        let mut s = state();
        assert!(s.add_connector(1, 2));
        assert!(s.conn_set(2, "Charging State", ValueType::String("Charging".into())));
        assert_eq!(s.connectors[0].charging_state, ChargingState::Idle);
        let sc = Scope::evse(1, Some(2));
        let t = <V2_0_1 as ClientVersion>::json_template("TransactionEvent").expect("template");
        let out = <V2_0_1 as ClientVersion>::prefill_from_state(&s, "TransactionEvent", sc, t);
        assert_eq!(out["transactionInfo"]["chargingState"], "Idle");
        let start = <V2_0_1 as ClientVersion>::start_event(&mut s, sc);
        assert_eq!(start["transactionInfo"]["chargingState"], "Idle");
        assert!(s.connectors[0].transaction_id.is_some());
        assert!(s.connectors[1].transaction_id.is_none());
        s.connectors[0].charging_state = ChargingState::SuspendedEV;
        let stop = <V2_0_1 as ClientVersion>::stop_event(&mut s, sc).expect("connector 1 ends");
        assert_eq!(stop["transactionInfo"]["chargingState"], "Idle");
        assert_eq!(s.connectors[0].charging_state, ChargingState::Idle);
        assert_eq!(s.connectors[1].charging_state, ChargingState::Charging);
    }
}
