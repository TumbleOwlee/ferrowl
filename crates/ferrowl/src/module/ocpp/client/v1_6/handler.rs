//! OCPP 1.6 inbound (CSMS→CS) handler, answered from [`CsState`]. GetConfiguration is built from
//! the config store, ChangeConfiguration writes it, Reset mutates state. Connector-scoped Calls are
//! simulated against the targeted connector (or charge-point-wide for connectorId 0): ReserveNow /
//! CancelReservation (matched by reservationId), ChangeAvailability (status), Remote Start/Stop
//! (transaction), SetChargingProfile / ClearChargingProfile (the stored charging profiles),
//! UnlockConnector. Every other inbound Call is default-accepted (OC-R-064). Each inbound Call and
//! our reply are recorded.
//! A Remote Stop or Reset also reports each transaction it ends to the CSMS.
//! A `TriggerMessage` sends the requested messages after its answer.

use std::future::Future;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

use parking_lot::RwLock;

use ferrowl_ocpp::cs::{CsActionHandler, FollowUp};
use ferrowl_ocpp::v1_6::messages::change_configuration::ChangeConfigurationResponse;
use ferrowl_ocpp::v1_6::messages::clear_charging_profile::ClearChargingProfileResponse;
use ferrowl_ocpp::v1_6::messages::get_configuration::GetConfigurationResponse;
use ferrowl_ocpp::v1_6::messages::reset::ResetResponse;
use ferrowl_ocpp::v1_6::messages::set_charging_profile::{
    SetChargingProfileRequest, SetChargingProfileResponse,
};
use ferrowl_ocpp::v1_6::messages::stop_transaction::StopTransactionRequest;
use ferrowl_ocpp::v1_6::messages::trigger_message::TriggerMessageResponse;
use ferrowl_ocpp::v1_6::types::{
    AvailabilityType, ChargingProfilePurposeType, ChargingProfileStatus, ChargingRateUnitType,
    ClearChargingProfileStatus, ConfigurationStatus, KeyValue, MessageTrigger, Reason,
    ResetRequestStatus, ResetResponseStatus, TriggerMessageStatus,
};
use ferrowl_ocpp::v2_1::enumerations::charging_profile_purpose::ChargingProfilePurposeEnumType;
use ferrowl_ocpp::v2_1::enumerations::charging_rate_unit::ChargingRateUnitEnumType;
use ferrowl_ocpp::{Action16, CallError, CallErrorCode, Response16, V1_6, Version};

use crate::module::ocpp::client::backend::{
    AfterAnswer, Dir, Messages, OcppMessage, OcppSender, StopReport, push_capped, rfc3339_now,
    send_after_answer,
};
use crate::module::ocpp::client::charging::{
    Assignment, ChargingProfile, ClearCriteria, Limit, ProfileStore,
};
use crate::module::ocpp::client::trigger::TriggeredMessage;
use crate::module::ocpp::client::v1_6::state::{ConnectorState, CsState};
use crate::module::ocpp::lock::HasState;
use crate::module::ocpp::scope::Scope;
use crate::module::ocpp::wire_log::{encode_action_or_log, encode_response_or_log};

/// Scope an inbound CSMS→CS Call belongs to, for the message log: a top-level `connectorId` targets
/// that connector, otherwise it is CS-level.
fn inbound_scope(request: &serde_json::Value) -> Scope {
    match request["connectorId"].as_i64() {
        Some(c) => Scope::connector(c),
        None => Scope::CS,
    }
}

/// Ends the connector's transaction, if any, and builds its stop report from the meter reading
/// before that.
fn stop_report(
    c: &mut ConnectorState,
    profiles: &mut ProfileStore,
    reason: Reason,
) -> Option<StopReport<V1_6>> {
    c.transaction_id?;
    let meter_stop = i32::try_from(c.meter_wh()).unwrap_or(i32::MAX);
    let tx = c.end_tx(profiles)?;
    Some(StopReport {
        scope: Scope::connector(c.connector_id),
        connector_id: c.connector_id,
        stop: Action16::StopTransaction(Box::new(StopTransactionRequest {
            id_tag: None,
            meter_stop,
            timestamp: rfc3339_now().parse().expect("rfc3339_now returns RFC 3339"),
            transaction_id: tx as i32,
            reason: Some(reason),
            transaction_data: None,
        })),
    })
}

fn purpose(p: &ChargingProfilePurposeType) -> ChargingProfilePurposeEnumType {
    match p {
        ChargingProfilePurposeType::ChargePointMaxProfile => {
            ChargingProfilePurposeEnumType::ChargingStationMaxProfile
        }
        ChargingProfilePurposeType::TxDefaultProfile => {
            ChargingProfilePurposeEnumType::TxDefaultProfile
        }
        ChargingProfilePurposeType::TxProfile => ChargingProfilePurposeEnumType::TxProfile,
    }
}

/// `None` when the profile carries no limit.
fn stored_profile(
    req: &SetChargingProfileRequest,
    assignment: Assignment,
    received_ms: i64,
) -> Option<ChargingProfile> {
    let profile = &req.cs_charging_profiles;
    let schedule = &profile.charging_schedule;
    let period = schedule.charging_schedule_period.first()?;
    Some(ChargingProfile {
        id: profile.charging_profile_id.into(),
        assignment,
        stack_level: profile.stack_level.into(),
        start_ms: schedule
            .start_schedule
            .map_or(received_ms, |t| t.as_millisecond()),
        duration_s: schedule.duration.map(i64::from),
        valid_from_ms: profile.valid_from.map(|t| t.as_millisecond()),
        valid_to_ms: profile.valid_to.map(|t| t.as_millisecond()),
        limit: Limit {
            value: period.limit.to_string().parse().unwrap_or(0.0),
            unit: match schedule.charging_rate_unit {
                ChargingRateUnitType::A => ChargingRateUnitEnumType::A,
                ChargingRateUnitType::W => ChargingRateUnitEnumType::W,
            },
        },
    })
}

/// Stores the profile of a SetChargingProfile, unless it is rejected or carries no limit.
fn install_profile(
    state: &mut CsState,
    req: &SetChargingProfileRequest,
) -> (ChargingProfileStatus, String) {
    let profile = &req.cs_charging_profiles;
    // Without a numeric ChargeProfileMaxStackLevel key there is no ceiling.
    let max_stack = state
        .config
        .iter()
        .find(|c| c.key == "ChargeProfileMaxStackLevel")
        .and_then(|c| c.value.parse::<i64>().ok());
    let stack = i64::from(profile.stack_level);
    if let Some(max) = max_stack
        && stack > max
    {
        return (
            ChargingProfileStatus::Rejected,
            format!("rejected: stackLevel {stack} > max {max}"),
        );
    }
    let transaction = profile.transaction_id.map(|id| id.to_string());
    let Some(assignment) = Assignment::resolve(
        purpose(&profile.charging_profile_purpose),
        req.connector_id.into(),
        transaction.as_deref(),
        &state.running_transactions(),
    ) else {
        return (
            ChargingProfileStatus::Rejected,
            "rejected: TxProfile fits no running transaction".to_string(),
        );
    };
    let received_ms = crate::time::now_unix_ms() as i64;
    let Some(stored) = stored_profile(req, assignment, received_ms) else {
        return (
            ChargingProfileStatus::Accepted,
            "no limit in profile".to_string(),
        );
    };
    let context = format!(
        "{:?} limit {} {}",
        profile.charging_profile_purpose,
        stored.limit.value,
        stored.limit.unit_str()
    );
    state.profiles.install(stored);
    (ChargingProfileStatus::Accepted, context)
}

/// A top-level `connectorId` that this charging station does not have, if any. Connector `0` is the
/// charge point itself in OCPP 1.6 and is always valid; an absent `connectorId` is CS-level.
fn unknown_connector(request: &serde_json::Value, state: &CsState) -> Option<i64> {
    let id = request["connectorId"].as_i64()?;
    if id == 0 || state.connector(id).is_some() {
        None
    } else {
        Some(id)
    }
}

/// Inbound handler for an OCPP 1.6 charging station, backed by shared [`CsState`]. `sender` lets an
/// accepted remote-start (OC-R-070) dispatch a `StartTransaction` through the same send path the
/// RFID/operator flow uses — see `spawn_remote_transaction_start`.
pub struct CsStateHandler {
    online: Arc<AtomicBool>,
    messages: Messages,
    state: Arc<RwLock<CsState>>,
    sender: OcppSender<V1_6>,
}

impl CsStateHandler {
    pub fn new(
        online: Arc<AtomicBool>,
        messages: Messages,
        state: Arc<RwLock<CsState>>,
        sender: OcppSender<V1_6>,
    ) -> Self {
        Self {
            online,
            messages,
            state,
            sender,
        }
    }
}

impl HasState for CsStateHandler {
    type State = CsState;

    fn state(&self) -> &Arc<RwLock<CsState>> {
        &self.state
    }
}

impl CsStateHandler {
    /// Build the response for an inbound action from state (or default-accept), and a log context.
    fn respond(
        &self,
        action: &Action16,
        after: &mut Vec<AfterAnswer<V1_6>>,
    ) -> (Result<Response16, CallError>, String) {
        match action {
            Action16::GetConfiguration(req) => self.with_state(|state| {
                let wanted = req.key.as_deref();
                let mut keys = Vec::new();
                let mut unknown = Vec::new();
                match wanted {
                    Some(list) => {
                        for k in list {
                            match state.config.iter().find(|c| &c.key == k) {
                                Some(c) => keys.push(key_value(c)),
                                None => unknown.push(k.clone()),
                            }
                        }
                    }
                    None => keys = state.config.iter().map(key_value).collect(),
                }
                let resp = GetConfigurationResponse {
                    configuration_key: (!keys.is_empty()).then_some(keys),
                    unknown_key: (!unknown.is_empty()).then_some(unknown),
                };
                (
                    Ok(Response16::GetConfiguration(Box::new(resp))),
                    "answered from config".to_string(),
                )
            }),
            Action16::ChangeConfiguration(req) => self.with_state_mut(|state| {
                let status = match state.config.iter_mut().find(|c| c.key == req.key) {
                    Some(c) if c.readonly => ConfigurationStatus::Rejected,
                    Some(c) => {
                        c.value.clone_from(&req.value);
                        ConfigurationStatus::Accepted
                    }
                    None => {
                        state.config.push(super::state::ConfigKey {
                            key: req.key.clone(),
                            value: req.value.clone(),
                            readonly: false,
                        });
                        ConfigurationStatus::Accepted
                    }
                };
                (
                    Ok(Response16::ChangeConfiguration(Box::new(
                        ChangeConfigurationResponse { status },
                    ))),
                    format!("{} = {}", req.key, req.value),
                )
            }),
            Action16::Reset(req) => {
                let reason = match req.kind {
                    ResetRequestStatus::Hard => Reason::HardReset,
                    ResetRequestStatus::Soft => Reason::SoftReset,
                };
                self.with_state_mut(|state| {
                    let CsState {
                        connectors,
                        profiles,
                        ..
                    } = state;
                    for c in connectors {
                        after.extend(
                            stop_report(c, profiles, reason.clone()).map(AfterAnswer::Stop),
                        );
                        c.status = "Available".to_string();
                        c.session_energy = 0.0;
                    }
                    (
                        Ok(Response16::Reset(Box::new(ResetResponse {
                            status: ResetResponseStatus::Accepted,
                        }))),
                        "state reset".to_string(),
                    )
                })
            }
            Action16::SetChargingProfile(req) => self.with_state_mut(|state| {
                let (status, context) = install_profile(state, req);
                (
                    Ok(Response16::SetChargingProfile(Box::new(
                        SetChargingProfileResponse { status },
                    ))),
                    context,
                )
            }),
            Action16::ReserveNow(req) => {
                let id = req.reservation_id as i64;
                self.with_state_mut(|state| {
                    // connectorId 0 reserves the charge point itself (CS-level); any other id
                    // targets that connector.
                    let context = if req.connector_id == 0 {
                        state.reserved_rfid = Some(req.id_tag.clone());
                        state.reservation_id = Some(id);
                        format!("reserved CS for {}", req.id_tag)
                    } else if let Some(c) = state.connector_mut(req.connector_id as i64) {
                        c.reserved_rfid = Some(req.id_tag.clone());
                        c.reservation_id = Some(id);
                        format!("reserved connector {} for {}", req.connector_id, req.id_tag)
                    } else {
                        format!("unknown connector {}", req.connector_id)
                    };
                    let resp =
                        V1_6::default_response("ReserveNow").expect("ReserveNow is a known action");
                    (Ok(resp), context)
                })
            }
            Action16::CancelReservation(req) => {
                let id = req.reservation_id as i64;
                self.with_state_mut(|state| {
                    // Clear whichever level holds the matching reservationId.
                    let context = if state.reservation_id == Some(id) {
                        state.reserved_rfid = None;
                        state.reservation_id = None;
                        format!("cancelled CS reservation {id}")
                    } else if let Some(c) = state
                        .connectors
                        .iter_mut()
                        .find(|c| c.reservation_id == Some(id))
                    {
                        c.reserved_rfid = None;
                        c.reservation_id = None;
                        format!("cancelled connector {} reservation {id}", c.connector_id)
                    } else {
                        format!("no reservation {id}")
                    };
                    let resp = V1_6::default_response("CancelReservation")
                        .expect("CancelReservation is a known action");
                    (Ok(resp), context)
                })
            }
            Action16::ChangeAvailability(req) => {
                let status = match req.kind {
                    AvailabilityType::Operative => "Available",
                    AvailabilityType::Inoperative => "Unavailable",
                };
                self.with_state_mut(|state| {
                    // connectorId 0 targets the whole charge point (every connector).
                    if req.connector_id == 0 {
                        for c in &mut state.connectors {
                            c.status = status.to_string();
                        }
                    } else if let Some(c) = state.connector_mut(req.connector_id as i64) {
                        c.status = status.to_string();
                    }
                    let resp = V1_6::default_response("ChangeAvailability")
                        .expect("ChangeAvailability is a known action");
                    (
                        Ok(resp),
                        format!("connector {} -> {status}", req.connector_id),
                    )
                })
            }
            Action16::RemoteStartTransaction(req) => {
                // OC-R-070 — the response is still built synchronously (Accepted, from the
                // resolved connector), but the actual `StartTransaction` + coupled
                // `StatusNotification` (OC-R-122) are sent asynchronously through the same send
                // path the RFID/operator flow uses, so the CSMS observes them as real Calls
                // rather than a state mutation invisible to the wire.
                let (context, has_target) = self.with_state(|state| {
                    let idx = req
                        .connector_id
                        .and_then(|t| {
                            state
                                .connectors
                                .iter()
                                .position(|c| c.connector_id == t as i64)
                        })
                        .or((!state.connectors.is_empty()).then_some(0));
                    match idx {
                        Some(i) => (
                            format!(
                                "starting tx on connector {}",
                                state.connectors[i].connector_id
                            ),
                            true,
                        ),
                        None => ("no connector to start".to_string(), false),
                    }
                });
                if has_target {
                    let scope = req
                        .connector_id
                        .map_or(Scope::CS, |c| Scope::connector(c as i64));
                    drop(
                        crate::module::ocpp::client::backend::spawn_remote_transaction_start(
                            self.sender.clone(),
                            self.state.clone(),
                            scope,
                        ),
                    );
                }
                let resp = V1_6::default_response("RemoteStartTransaction")
                    .expect("RemoteStartTransaction is a known action");
                (Ok(resp), context)
            }
            Action16::RemoteStopTransaction(req) => {
                let tx = req.transaction_id as i64;
                self.with_state_mut(|state| {
                    let CsState {
                        connectors,
                        profiles,
                        ..
                    } = state;
                    let context = match connectors.iter_mut().find(|c| c.transaction_id == Some(tx))
                    {
                        Some(c) => {
                            after.extend(
                                stop_report(c, profiles, Reason::Remote).map(AfterAnswer::Stop),
                            );
                            format!("stopped tx {tx} on connector {}", c.connector_id)
                        }
                        None => format!("no active tx {tx}"),
                    };
                    let resp = V1_6::default_response("RemoteStopTransaction")
                        .expect("RemoteStopTransaction is a known action");
                    (Ok(resp), context)
                })
            }
            Action16::ClearChargingProfile(req) => {
                let criteria = ClearCriteria {
                    profile_id: req.id.map(i64::from),
                    target_id: req.connector_id.map(i64::from),
                    purpose: req.charging_profile_purpose.as_ref().map(purpose),
                    stack_level: req.stack_level.map(i64::from),
                };
                self.with_state_mut(|state| {
                    let removed = state.profiles.clear(&criteria);
                    let status = if removed > 0 {
                        ClearChargingProfileStatus::Accepted
                    } else {
                        ClearChargingProfileStatus::Unknown
                    };
                    (
                        Ok(Response16::ClearChargingProfile(Box::new(
                            ClearChargingProfileResponse { status },
                        ))),
                        format!("{removed} charging profiles removed"),
                    )
                })
            }
            Action16::UnlockConnector(req) => self.with_state_mut(|state| {
                if let Some(c) = state.connector_mut(req.connector_id as i64) {
                    c.status = "Available".to_string();
                }
                let resp = V1_6::default_response("UnlockConnector")
                    .expect("UnlockConnector is a known action");
                (Ok(resp), format!("connector {} unlocked", req.connector_id))
            }),
            Action16::TriggerMessage(req) => {
                let targets = || {
                    let connector = req.connector_id.map(i64::from);
                    self.with_state(|s| TriggeredMessage::targets::<V1_6>(s, None, connector))
                };
                let messages: Option<Vec<_>> = match req.requested_message {
                    MessageTrigger::BootNotification => {
                        Some(vec![TriggeredMessage::BootNotification])
                    }
                    MessageTrigger::Heartbeat => Some(vec![TriggeredMessage::Heartbeat]),
                    MessageTrigger::MeterValues => Some(
                        targets()
                            .into_iter()
                            .map(TriggeredMessage::MeterValues)
                            .collect(),
                    ),
                    MessageTrigger::StatusNotification => Some(
                        targets()
                            .into_iter()
                            .map(TriggeredMessage::StatusNotification)
                            .collect(),
                    ),
                    MessageTrigger::DiagnosticsStatusNotification
                    | MessageTrigger::FirmwareStatusNotification => None,
                };
                let (status, context) = match &messages {
                    None => (
                        TriggerMessageStatus::NotImplemented,
                        "trigger not implemented",
                    ),
                    Some(m) if m.is_empty() => {
                        (TriggerMessageStatus::Rejected, "nothing to trigger")
                    }
                    Some(_) => (TriggerMessageStatus::Accepted, "trigger accepted"),
                };
                after.extend(messages.into_iter().flatten().map(AfterAnswer::Trigger));
                (
                    Ok(Response16::TriggerMessage(Box::new(
                        TriggerMessageResponse { status },
                    ))),
                    context.to_string(),
                )
            }
            other => {
                let name = V1_6::action_name(other);
                match V1_6::default_response(name) {
                    Some(resp) => (Ok(resp), "default-accepted".to_string()),
                    None => (
                        Err(CallError::new(
                            CallErrorCode::NotImplemented,
                            "action not handled by the charging-station simulator",
                        )),
                        "not implemented".to_string(),
                    ),
                }
            }
        }
    }
}

impl CsActionHandler<V1_6> for CsStateHandler {
    fn handle_call(
        &self,
        action: Action16,
    ) -> impl Future<Output = Result<Response16, CallError>> + Send {
        let answer = self.handle_call_with_follow_up(action);
        async move { answer.await.0 }
    }

    fn handle_call_with_follow_up(
        &self,
        action: Action16,
    ) -> impl Future<Output = (Result<Response16, CallError>, Option<FollowUp>)> + Send {
        let name = V1_6::action_name(&action).to_string();
        let request = encode_action_or_log::<V1_6>(&action);
        // Reject Calls targeting a connector this station does not have. `with_state` drops the
        // read guard before `respond()` runs (which takes its own write lock) — holding both
        // deadlocks.
        let unknown = self.with_state(|s| unknown_connector(&request, s));
        let mut after = Vec::new();
        let (result, context) = match unknown {
            Some(id) => (
                Err(CallError::new(
                    CallErrorCode::PropertyConstraintViolation,
                    "unknown connectorId",
                )),
                format!("unknown connector {id}"),
            ),
            None => self.respond(&action, &mut after),
        };
        let reply_payload = match &result {
            Ok(resp) => encode_response_or_log::<V1_6>(resp),
            Err(_) => serde_json::Value::Null,
        };
        let ok = result.is_ok();
        let scope = inbound_scope(&request);
        let messages = self.messages.clone();
        let follow_up = (!after.is_empty()).then(|| {
            Box::pin(send_after_answer(
                self.sender.clone(),
                self.state.clone(),
                after,
            )) as FollowUp
        });
        async move {
            // Record the inbound Call, then our reply, both tagged with the connector scope.
            let mut guard = messages.write().await;
            push_capped(
                &mut guard,
                OcppMessage::new_scoped(
                    scope,
                    Dir::In,
                    name.clone(),
                    request,
                    None,
                    "inbound call",
                ),
            );
            push_capped(
                &mut guard,
                OcppMessage::new_scoped(scope, Dir::Out, name, reply_payload, Some(ok), context),
            );
            drop(guard);
            (result, follow_up)
        }
    }

    fn on_connected(&self) -> impl Future<Output = ()> + Send {
        let online = self.online.clone();
        let state = self.state.clone();
        async move {
            state.write().registration.connected(Instant::now());
            online.store(true, Ordering::Relaxed);
        }
    }

    fn on_disconnected(&self) -> impl Future<Output = ()> + Send {
        let online = self.online.clone();
        let state = self.state.clone();
        async move {
            online.store(false, Ordering::Relaxed);
            state.write().registration.disconnected();
        }
    }
}

/// Map a stored config key to the wire `KeyValue`.
fn key_value(c: &super::state::ConfigKey) -> KeyValue {
    KeyValue {
        key: c.key.clone(),
        readonly: c.readonly,
        value: Some(c.value.clone()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::module::ocpp::client::backend::rfc3339;
    use crate::module::ocpp::client::backend::testing::{Calls, Fault, start_csms};
    use crate::module::ocpp::client::charging::{
        Assignment, ChargingProfile, ConnectorLimits, Limit,
    };
    use ferrowl_ocpp::v2_1::enumerations::charging_profile_purpose::ChargingProfilePurposeEnumType;
    use ferrowl_ocpp::v2_1::enumerations::charging_rate_unit::ChargingRateUnitEnumType;
    use ferrowl_test_support::wait_until;
    use serde_json::json;

    #[test]
    /// OC-R-063 — an inbound Call naming a connector this CS does not have is rejected with PropertyConstraintViolation.
    fn ut_unknown_connector_rejected() {
        let mut s = CsState::default();
        s.connectors.clear();
        s.add_connector(1);
        // A present connector, the charge point itself (0) and CS-level Calls are accepted.
        assert_eq!(unknown_connector(&json!({ "connectorId": 1 }), &s), None);
        assert_eq!(unknown_connector(&json!({ "connectorId": 0 }), &s), None);
        assert_eq!(unknown_connector(&json!({}), &s), None);
        // An unknown connector id is reported for rejection.
        assert_eq!(unknown_connector(&json!({ "connectorId": 7 }), &s), Some(7));
    }

    #[test]
    fn ut_write_arm_action_does_not_deadlock() {
        use std::sync::atomic::AtomicBool;
        use std::sync::mpsc;
        use std::time::Duration;

        // Reset hits the `None` (accept) arm and takes a write lock in `respond()`. If the inbound
        // read guard is still held there, the std RwLock self-deadlocks. Run on a thread and bound
        // the wait so a regression fails the test instead of hanging CI.
        let messages = Arc::new(tokio::sync::RwLock::new(Vec::<OcppMessage>::new()));
        let handler = CsStateHandler::new(
            Arc::new(AtomicBool::new(false)),
            messages.clone(),
            Arc::new(RwLock::new(CsState::default())),
            OcppSender::<V1_6>::detached(messages),
        );
        let action = V1_6::default_action("Reset").expect("Reset is a known action");
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            // Building the response is the synchronous part that deadlocked; dropping the future is fine.
            drop(handler.handle_call(action));
            let _ = tx.send(());
        });
        assert!(
            rx.recv_timeout(Duration::from_secs(5)).is_ok(),
            "handle_call deadlocked on a write-arm inbound action"
        );
    }

    fn handler_with(state: CsState) -> CsStateHandler {
        handler_over(Arc::new(RwLock::new(state)))
    }

    /// A `CsStateHandler` sharing `state` with the caller (a `RemoteStopTransaction` drive doesn't
    /// need a live sender — it's a synchronous state mutation, unlike `RemoteStartTransaction`).
    fn handler_over(state: Arc<RwLock<CsState>>) -> CsStateHandler {
        use std::sync::atomic::AtomicBool;
        let messages = Arc::new(tokio::sync::RwLock::new(Vec::<OcppMessage>::new()));
        CsStateHandler::new(
            Arc::new(AtomicBool::new(false)),
            messages.clone(),
            state,
            OcppSender::<V1_6>::detached(messages),
        )
    }

    /// Build an action, drive it through `respond`, and assert it was accepted.
    fn drive(h: &CsStateHandler, name: &str, payload: serde_json::Value) {
        let action = V1_6::decode_call(name, payload).expect("action decodes");
        assert!(
            h.respond(&action, &mut Vec::new()).0.is_ok(),
            "{name} rejected"
        );
    }

    fn two_connectors() -> CsState {
        let mut s = CsState::default();
        s.connectors.clear();
        s.add_connector(1);
        s.add_connector(2);
        s
    }

    #[test]
    /// OC-R-069 — a reservation is recorded at the connector level the request targets.
    fn ut_reserve_now_targets_connector_not_cs() {
        let h = handler_with(two_connectors());
        drive(
            &h,
            "ReserveNow",
            json!({ "connectorId": 2, "expiryDate": "2030-01-01T00:00:00Z",
                    "idTag": "TAG1", "reservationId": 42 }),
        );
        let st = h.state.read();
        assert_eq!(
            st.connector(2).unwrap().reserved_rfid.as_deref(),
            Some("TAG1")
        );
        assert_eq!(st.connector(2).unwrap().reservation_id, Some(42));
        // The CS level and the untargeted connector are untouched.
        assert!(st.reserved_rfid.is_none());
        assert!(st.connector(1).unwrap().reserved_rfid.is_none());
    }

    #[test]
    /// OC-R-069 — connector id 0 records the reservation at the charge-point level (OC-R-063: id 0 is the charge point).
    fn ut_reserve_now_connector_zero_is_cs_level() {
        let h = handler_with(CsState::default());
        drive(
            &h,
            "ReserveNow",
            json!({ "connectorId": 0, "expiryDate": "2030-01-01T00:00:00Z",
                    "idTag": "CP", "reservationId": 1 }),
        );
        let st = h.state.read();
        assert_eq!(st.reserved_rfid.as_deref(), Some("CP"));
        assert_eq!(st.reservation_id, Some(1));
        assert!(st.connector(1).unwrap().reserved_rfid.is_none());
    }

    #[test]
    /// OC-R-069 — a cancellation carrying the same reservation id clears the reservation at whichever level holds it.
    fn ut_cancel_reservation_clears_matching_connector() {
        let h = handler_with(two_connectors());
        drive(
            &h,
            "ReserveNow",
            json!({ "connectorId": 2, "expiryDate": "2030-01-01T00:00:00Z",
                    "idTag": "T", "reservationId": 7 }),
        );
        drive(&h, "CancelReservation", json!({ "reservationId": 7 }));
        let st = h.state.read();
        assert!(st.connector(2).unwrap().reserved_rfid.is_none());
        assert!(st.connector(2).unwrap().reservation_id.is_none());
    }

    #[test]
    /// OC-R-063 — connector id 0 means the charge point itself, so ChangeAvailability at 0 targets every connector.
    fn ut_change_availability_status_and_zero_targets_all() {
        let h = handler_with(two_connectors());
        drive(
            &h,
            "ChangeAvailability",
            json!({ "connectorId": 2, "type": "Inoperative" }),
        );
        assert_eq!(h.state.read().connector(2).unwrap().status, "Unavailable");
        drive(
            &h,
            "ChangeAvailability",
            json!({ "connectorId": 0, "type": "Operative" }),
        );
        let st = h.state.read();
        assert!(st.connectors.iter().all(|c| c.status == "Available"));
    }

    // --- OC-R-070 / OC-R-122: remote-start is visible to the CSMS -----------------------------
    //
    // A real websocket loopback (mirrors `ferrowl-ocpp/tests/ws_loopback_v16.rs`): the CSMS side
    // sends the inbound `RemoteStartTransaction` Call and records every Call it receives back
    // from the CS in order, notifying once it has seen `StatusNotification`.

    /// No-op log sink for the CSMS side.
    fn sink() -> impl ferrowl_ocpp::LogFn + Clone {
        |_level: ferrowl_ocpp::Level, _s: String| async move {}
    }

    /// CSMS handler answering `StartTransaction`/`StatusNotification`, recording the ordered list
    /// of Call names it receives into `calls` and notifying `notify` once it sees
    /// `StatusNotification`. Any other action is left unanswered by `notify`, letting a caller
    /// that only cares about the send-failure path leave the send hanging (never Ok, never
    /// recorded) by simply not spawning this handler at all.
    struct RecordingCsms {
        calls: Arc<parking_lot::Mutex<Vec<String>>>,
        notify: Arc<tokio::sync::Notify>,
    }

    impl ferrowl_ocpp::csms::CsmsActionHandler<V1_6> for RecordingCsms {
        async fn handle_call(
            &self,
            _conn: ferrowl_ocpp::csms::ConnectionId,
            action: Action16,
        ) -> Result<Response16, CallError> {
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
                    serde_json::from_value(json!({
                        "idTagInfo": { "status": "Accepted" },
                        "transactionId": 42,
                    }))
                    .unwrap(),
                )),
                Action16::StatusNotification(_) => Ok(Response16::StatusNotification(
                    serde_json::from_value(json!({})).unwrap(),
                )),
                _ => Err(CallError::new(CallErrorCode::NotImplemented, "unsupported")),
            }
        }
    }

    /// Spawn a CSMS server on an OS-assigned port, recording Calls into `calls`/`notify`.
    async fn start_server(
        calls: Arc<parking_lot::Mutex<Vec<String>>>,
        notify: Arc<tokio::sync::Notify>,
    ) -> ferrowl_ocpp::csms::Server<V1_6> {
        ferrowl_ocpp::csms::ServerBuilder::<V1_6>::new(
            ferrowl_ocpp::csms::Config {
                host: "127.0.0.1".to_owned(),
                port: 0,
                timeout_ms: 2000,
                reconnect: true,
                basic_auth: None,
                tls: Default::default(),
            },
            ferrowl_ocpp::new_self_signed_cache(),
        )
        .spawn(RecordingCsms { calls, notify }, sink())
        .await
        .expect("server failed to bind")
    }

    /// Connect a real `OcppClient<V1_6>` to `server`, backed by `state`. The handler's `sender`
    /// is captured before `start()`, so the returned client is usable straight away.
    async fn connected_client(
        server: &ferrowl_ocpp::csms::Server<V1_6>,
        state: Arc<RwLock<CsState>>,
        timeout_ms: Option<u64>,
    ) -> crate::module::ocpp::client::backend::OcppClient<V1_6> {
        use crate::module::ocpp::client::backend::OcppClient;
        use crate::module::ocpp::config::device::OcppDeviceConfig;
        use crate::module::ocpp::config::session::{OcppProtocol, OcppRole, OcppSpec, OcppVersion};

        let addr = wait_until(
            "CSMS listener bind",
            std::time::Duration::from_millis(20),
            std::time::Duration::from_secs(10),
            || server.local_addr(),
        )
        .await;
        let spec = OcppSpec {
            name: "cs".into(),
            version: OcppVersion::V1_6,
            role: OcppRole::Client,
            protocol: OcppProtocol::Ws,
            ip: "127.0.0.1".into(),
            port: addr.port(),
            path: String::new(),
            timeout_ms,
            reconnect: None,
            auto_boot: None,
            security: Default::default(),
        };
        let device = OcppDeviceConfig::default();
        let log: crate::module::view::SharedLog =
            Arc::new(tokio::sync::RwLock::new(crate::app::LogRing::init()));
        let mut client = OcppClient::<V1_6>::new();
        let sender = client.sender();
        let handler = CsStateHandler::new(
            client.online_handle(),
            client.messages_handle(),
            state,
            sender,
        );
        client
            .start(&spec, &device, &log, handler)
            .await
            .expect("client failed to connect");
        wait_until(
            "client comes online",
            std::time::Duration::from_millis(20),
            std::time::Duration::from_secs(10),
            || client.is_online().then_some(()),
        )
        .await;
        client
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    /// OC-R-070 — a remote start mints a transaction id and sets the connector charging, sending a
    /// real `StartTransaction` to the CSMS (not just a local state mutation).
    /// OC-R-122 — the `StartTransaction` is followed by a coupled `StatusNotification`.
    /// OC-R-136 — a remote stop clears the transaction and returns the connector to available.
    async fn ut_remote_start_then_stop_transaction() {
        let calls = Arc::new(parking_lot::Mutex::new(Vec::new()));
        let notify = Arc::new(tokio::sync::Notify::new());
        let server = start_server(calls.clone(), notify.clone()).await;
        let state = Arc::new(RwLock::new(two_connectors()));
        let mut client = connected_client(&server, state.clone(), None).await;

        let conn = wait_until(
            "CS connection",
            std::time::Duration::from_millis(20),
            std::time::Duration::from_secs(10),
            || server.registry().connection_ids().first().copied(),
        )
        .await;
        let remote_start = Action16::RemoteStartTransaction(
            serde_json::from_value(json!({ "connectorId": 1, "idTag": "T" })).unwrap(),
        );
        let resp = server
            .call(conn, remote_start)
            .await
            .expect("remote start call failed");
        assert!(matches!(resp, Response16::RemoteStartTransaction(_)));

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
        let tx = {
            let st = state.read();
            let c = st.connector(1).unwrap();
            assert_eq!(c.status, "Charging");
            c.transaction_id.expect("transaction assigned")
        };

        drive(
            &handler_over(state.clone()),
            "RemoteStopTransaction",
            json!({ "transactionId": tx }),
        );
        {
            let st = state.read();
            assert!(st.connector(1).unwrap().transaction_id.is_none());
            assert_eq!(st.connector(1).unwrap().status, "Available");
        }

        client.stop().await.expect("client stop");
        server.terminate().await.expect("server terminate");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    /// OC-R-070 — a remote start with no `connectorId` targets the first connector, matching
    /// `ClientVersion::state_payload`'s existing "no scope → first connector" fallback.
    async fn ut_remote_start_with_no_target_uses_first_connector() {
        let calls = Arc::new(parking_lot::Mutex::new(Vec::new()));
        let notify = Arc::new(tokio::sync::Notify::new());
        let server = start_server(calls.clone(), notify.clone()).await;
        let state = Arc::new(RwLock::new(two_connectors()));
        let mut client = connected_client(&server, state.clone(), None).await;

        let conn = wait_until(
            "CS connection",
            std::time::Duration::from_millis(20),
            std::time::Duration::from_secs(10),
            || server.registry().connection_ids().first().copied(),
        )
        .await;
        let remote_start = Action16::RemoteStartTransaction(
            serde_json::from_value(json!({ "idTag": "T" })).unwrap(),
        );
        let resp = server
            .call(conn, remote_start)
            .await
            .expect("remote start call failed");
        assert!(matches!(resp, Response16::RemoteStartTransaction(_)));

        tokio::time::timeout(std::time::Duration::from_secs(5), notify.notified())
            .await
            .expect("StatusNotification never sent");
        {
            let st = state.read();
            assert_eq!(st.connector(1).unwrap().status, "Charging");
            assert!(st.connector(1).unwrap().transaction_id.is_some());
            assert_eq!(st.connector(2).unwrap().status, "Available");
        }

        client.stop().await.expect("client stop");
        server.terminate().await.expect("server terminate");
    }

    /// CSMS handler that rejects `StartTransaction` (simulating a send failure), recording it and
    /// notifying immediately — there is no coupled `StatusNotification` to wait for, since the
    /// transaction-start itself failed.
    struct FailingStartCsms {
        calls: Arc<parking_lot::Mutex<Vec<String>>>,
        notify: Arc<tokio::sync::Notify>,
    }

    impl ferrowl_ocpp::csms::CsmsActionHandler<V1_6> for FailingStartCsms {
        async fn handle_call(
            &self,
            _conn: ferrowl_ocpp::csms::ConnectionId,
            action: Action16,
        ) -> Result<Response16, CallError> {
            if let Action16::StartTransaction(_) = &action {
                self.calls.lock().push("StartTransaction".to_string());
                self.notify.notify_one();
            }
            Err(CallError::new(CallErrorCode::InternalError, "refused"))
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    /// OC-R-070 — when the CSMS rejects the resulting `StartTransaction`, the connector is left
    /// exactly as it was (1.6 never optimistically mutates state before the response, unlike 2.x's
    /// `started_tx` fast-path, so there is nothing for `rollback_tx` to undo here — this proves the
    /// negative: no stale `transaction_id`/`"Charging"` status is left behind).
    async fn ut_remote_start_send_failure_does_not_leave_stale_transaction() {
        let calls = Arc::new(parking_lot::Mutex::new(Vec::new()));
        let notify = Arc::new(tokio::sync::Notify::new());
        let server = ferrowl_ocpp::csms::ServerBuilder::<V1_6>::new(
            ferrowl_ocpp::csms::Config {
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
            FailingStartCsms {
                calls: calls.clone(),
                notify: notify.clone(),
            },
            sink(),
        )
        .await
        .expect("server failed to bind");
        let state = Arc::new(RwLock::new(two_connectors()));
        let mut client = connected_client(&server, state.clone(), None).await;

        let conn = wait_until(
            "CS connection",
            std::time::Duration::from_millis(20),
            std::time::Duration::from_secs(10),
            || server.registry().connection_ids().first().copied(),
        )
        .await;
        let remote_start = Action16::RemoteStartTransaction(
            serde_json::from_value(json!({ "connectorId": 1, "idTag": "T" })).unwrap(),
        );
        let resp = server
            .call(conn, remote_start)
            .await
            .expect("remote start call failed");
        assert!(matches!(resp, Response16::RemoteStartTransaction(_)));

        tokio::time::timeout(std::time::Duration::from_secs(5), notify.notified())
            .await
            .expect("StartTransaction attempt never observed");
        assert_eq!(*calls.lock(), vec!["StartTransaction".to_string()]);

        // Give the failed send's rollback a moment to run before asserting nothing changed.
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        {
            let st = state.read();
            assert!(st.connector(1).unwrap().transaction_id.is_none());
            assert_eq!(st.connector(1).unwrap().status, "Available");
        }

        client.stop().await.expect("client stop");
        server.terminate().await.expect("server terminate");
    }

    #[test]
    /// OC-R-068, OC-E-071 — clearing charging profiles without a criterion removes them all.
    fn ut_clear_profile_and_unlock_connector() {
        let mut s = two_connectors();
        s.connector_mut(1).unwrap().status = "Unavailable".to_string();
        let h = handler_with(s);
        install(&h, set_profile(1, 1, "TxDefaultProfile", 0, 16.0));
        assert_eq!(limits(&h, 1).default, amps(16.0));
        drive(&h, "ClearChargingProfile", json!({}));
        assert_eq!(h.state.read().profiles, ProfileStore::default());
        drive(&h, "UnlockConnector", json!({ "connectorId": 1 }));
        assert_eq!(h.state.read().connector(1).unwrap().status, "Available");
    }

    #[test]
    /// OC-R-068 — clearing charging profiles by purpose removes only the profiles of that purpose.
    fn ut_clear_profile_erases_only_named_purpose() {
        let h = handler_with(live_two_connectors());
        install(&h, set_profile(1, 1, "TxProfile", 0, 16.0));
        install(&h, set_profile(2, 1, "TxDefaultProfile", 0, 10.0));
        install(&h, set_profile(3, 1, "ChargePointMaxProfile", 0, 32.0));
        drive(
            &h,
            "ClearChargingProfile",
            json!({ "chargingProfilePurpose": "TxDefaultProfile" }),
        );
        let got = limits(&h, 1);
        assert_eq!(got.tx, amps(16.0));
        assert_eq!(got.default, None);
        assert_eq!(got.max, amps(32.0));
    }

    /// A SetChargingProfile wire payload with a limit in A.
    fn set_profile(
        id: i64,
        connector: i64,
        purpose: &str,
        stack: i64,
        limit: f64,
    ) -> serde_json::Value {
        json!({
            "connectorId": connector,
            "csChargingProfiles": {
                "chargingProfileId": id,
                "stackLevel": stack,
                "chargingProfilePurpose": purpose,
                "chargingProfileKind": "Absolute",
                "chargingSchedule": {
                    "chargingRateUnit": "A",
                    "chargingSchedulePeriod": [{ "startPeriod": 0, "limit": limit }],
                },
            },
        })
    }

    /// `payload` with a fixed `startSchedule`, so that two installations store the same profile.
    fn dated(mut payload: serde_json::Value) -> serde_json::Value {
        payload["csChargingProfiles"]["chargingSchedule"]["startSchedule"] =
            json!("2020-01-01T00:00:00Z");
        payload
    }

    /// The store that accepting exactly these payloads gives, with transaction 42 on connector 1.
    fn store_of(payloads: &[serde_json::Value]) -> ProfileStore {
        let h = handler_with(live_two_connectors());
        for payload in payloads {
            install(&h, payload.clone());
        }
        let store = h.state.read().profiles.clone();
        store
    }

    fn live_two_connectors() -> CsState {
        let mut s = two_connectors();
        s.connector_mut(1).unwrap().transaction_id = Some(42);
        s
    }

    fn answer(h: &CsStateHandler, name: &str, payload: serde_json::Value) -> serde_json::Value {
        let action = V1_6::decode_call(name, payload).expect("action decodes");
        let response = h
            .respond(&action, &mut Vec::new())
            .0
            .expect("response built");
        V1_6::encode_response(&response).expect("response encodes")
    }

    fn install(h: &CsStateHandler, payload: serde_json::Value) {
        assert_eq!(
            answer(h, "SetChargingProfile", payload)["status"],
            "Accepted"
        );
    }

    fn clear(h: &CsStateHandler, payload: serde_json::Value) -> serde_json::Value {
        answer(h, "ClearChargingProfile", payload)["status"].clone()
    }

    fn now_ms() -> i64 {
        crate::time::now_unix_ms() as i64
    }

    fn limits_at(h: &CsStateHandler, connector: i64, at_ms: i64) -> ConnectorLimits {
        let st = h.state.read();
        st.limits(st.connector(connector).expect("connector exists"), at_ms)
    }

    fn limits(h: &CsStateHandler, connector: i64) -> ConnectorLimits {
        limits_at(h, connector, now_ms())
    }

    fn amps(value: f64) -> Option<Limit> {
        Some(Limit {
            value,
            unit: ChargingRateUnitEnumType::A,
        })
    }

    #[test]
    /// OC-R-067 — a charging-profile installation whose stack level exceeds the configured maximum is rejected.
    fn ut_set_charging_profile_rejects_above_max_stack() {
        // Default config seeds ChargeProfileMaxStackLevel = 10.
        let h = handler_with(two_connectors());
        let payload = set_profile(1, 1, "TxDefaultProfile", 11, 16.0);
        assert_eq!(
            answer(&h, "SetChargingProfile", payload)["status"],
            "Rejected"
        );
        assert_eq!(h.state.read().profiles, ProfileStore::default());
    }

    #[test]
    /// OC-R-254 — each limit of a connector comes from the profile of its purpose.
    fn ut_set_charging_profile_routes_by_purpose() {
        let h = handler_with(live_two_connectors());
        install(&h, set_profile(1, 1, "TxProfile", 0, 16.0));
        install(&h, set_profile(2, 1, "TxDefaultProfile", 0, 10.0));
        install(&h, set_profile(3, 1, "ChargePointMaxProfile", 0, 32.0));
        let got = limits(&h, 1);
        assert_eq!(got.tx, amps(16.0));
        assert_eq!(got.default, amps(10.0));
        assert_eq!(got.max, amps(32.0));
    }

    #[test]
    /// OC-R-250 — every field of an accepted profile is stored, the time of receipt as the start
    /// when `startSchedule` is absent.
    fn ut_set_charging_profile_stores_every_field() {
        let mut payload = set_profile(7, 2, "TxDefaultProfile", 2, 16.5);
        let profile = &mut payload["csChargingProfiles"];
        profile["validFrom"] = json!("2030-01-01T00:00:00Z");
        profile["validTo"] = json!("2031-01-01T00:00:00Z");
        profile["chargingSchedule"]["duration"] = json!(60);
        profile["chargingSchedule"]["chargingRateUnit"] = json!("W");
        let expected = |start_ms| {
            let mut store = ProfileStore::default();
            store.install(ChargingProfile {
                id: 7,
                assignment: Assignment::General {
                    purpose: ChargingProfilePurposeEnumType::TxDefaultProfile,
                    id: 2,
                },
                stack_level: 2,
                start_ms,
                duration_s: Some(60),
                valid_from_ms: Some(1_893_456_000_000),
                valid_to_ms: Some(1_924_992_000_000),
                limit: Limit {
                    value: 16.5,
                    unit: ChargingRateUnitEnumType::W,
                },
            });
            store
        };

        let h = handler_with(two_connectors());
        let before = now_ms();
        install(&h, payload.clone());
        let after = now_ms();
        let stored = h.state.read().profiles.clone();
        assert!(
            (before..=after).any(|ms| expected(ms) == stored),
            "{stored:?}"
        );

        payload["csChargingProfiles"]["chargingSchedule"]["startSchedule"] =
            json!("2030-06-01T00:00:00Z");
        install(&h, payload);
        assert_eq!(h.state.read().profiles, expected(1_906_502_400_000));
    }

    #[test]
    /// OC-R-261 — a `TxProfile` is rejected without a running transaction, with another
    /// transaction ID and for connector 0.
    fn ut_tx_profile_without_fitting_transaction_is_rejected() {
        let with_tx = |connector, tx: i64| {
            let mut payload = set_profile(1, connector, "TxProfile", 0, 16.0);
            payload["csChargingProfiles"]["transactionId"] = json!(tx);
            payload
        };
        for (state, payload) in [
            (two_connectors(), set_profile(1, 1, "TxProfile", 0, 16.0)),
            (live_two_connectors(), with_tx(1, 7)),
            (live_two_connectors(), with_tx(0, 42)),
        ] {
            let h = handler_with(state);
            assert_eq!(
                answer(&h, "SetChargingProfile", payload)["status"],
                "Rejected"
            );
            assert_eq!(h.state.read().profiles, ProfileStore::default());
        }
        let h = handler_with(live_two_connectors());
        install(&h, with_tx(1, 42));
        assert_eq!(limits(&h, 1).tx, amps(16.0));
    }

    #[test]
    /// OC-E-142, OC-R-261 — a `TxProfile` is rejected until the CS has stored the transaction ID of
    /// the `StartTransaction` answer, and accepted from then on.
    fn ut_tx_profile_before_the_transaction_id_is_stored_is_rejected() {
        let h = handler_with(two_connectors());
        let payload = set_profile(1, 1, "TxProfile", 0, 16.0);
        assert_eq!(
            answer(&h, "SetChargingProfile", payload.clone())["status"],
            "Rejected"
        );
        <V1_6 as crate::module::ocpp::client::view::ClientVersion>::apply_post_send(
            &mut h.state.write(),
            "StartTransaction",
            Scope::connector(1),
            None,
            &json!({ "transactionId": 42 }),
        );
        install(&h, payload);
        assert_eq!(limits(&h, 1).tx, amps(16.0));
    }

    #[test]
    /// OC-R-264 — clearing answers `Accepted` when it removed a profile, else `Unknown`.
    fn ut_clear_answers_accepted_or_unknown() {
        let h = handler_with(two_connectors());
        assert_eq!(clear(&h, json!({})), "Unknown");
        install(&h, set_profile(1, 1, "TxDefaultProfile", 0, 16.0));
        assert_eq!(clear(&h, json!({ "id": 9 })), "Unknown");
        assert_eq!(clear(&h, json!({ "id": 1 })), "Accepted");
    }

    #[test]
    /// OC-R-068, OC-R-264 — only the profiles that match every given criterion are removed.
    fn ut_clear_matches_id_target_purpose_and_level() {
        let first = dated(set_profile(1, 1, "TxDefaultProfile", 0, 1.0));
        let second = dated(set_profile(2, 1, "TxDefaultProfile", 1, 2.0));
        let third = dated(set_profile(3, 1, "ChargePointMaxProfile", 0, 3.0));
        let fourth = dated(set_profile(4, 2, "TxDefaultProfile", 0, 4.0));
        let all = [first, second, third, fourth];
        let h = handler_with(two_connectors());
        for payload in &all {
            install(&h, payload.clone());
        }
        let stored = |keep: &[usize]| {
            let payloads: Vec<_> = keep.iter().map(|i| all[*i].clone()).collect();
            store_of(&payloads)
        };

        assert_eq!(clear(&h, json!({ "id": 1, "connectorId": 2 })), "Unknown");
        assert_eq!(h.state.read().profiles, stored(&[0, 1, 2, 3]));
        let every = json!({ "id": 1, "connectorId": 1,
            "chargingProfilePurpose": "TxDefaultProfile", "stackLevel": 0 });
        assert_eq!(clear(&h, every), "Accepted");
        assert_eq!(h.state.read().profiles, stored(&[1, 2, 3]));
        assert_eq!(clear(&h, json!({ "connectorId": 2 })), "Accepted");
        assert_eq!(h.state.read().profiles, stored(&[1, 2]));
        let max = json!({ "chargingProfilePurpose": "ChargePointMaxProfile" });
        assert_eq!(clear(&h, max), "Accepted");
        assert_eq!(h.state.read().profiles, stored(&[1]));
        assert_eq!(clear(&h, json!({ "stackLevel": 1 })), "Accepted");
        assert_eq!(h.state.read().profiles, ProfileStore::default());
    }

    #[test]
    /// OC-R-072 — ending a transaction removes only its `TxProfile` profiles.
    fn ut_stop_clears_only_tx_limit() {
        let default = dated(set_profile(2, 1, "TxDefaultProfile", 0, 10.0));
        let max = dated(set_profile(3, 1, "ChargePointMaxProfile", 0, 32.0));
        let h = handler_with(live_two_connectors());
        install(&h, set_profile(1, 1, "TxProfile", 0, 16.0));
        install(&h, default.clone());
        install(&h, max.clone());
        assert_eq!(limits(&h, 1).tx, amps(16.0));
        drive(&h, "RemoteStopTransaction", json!({ "transactionId": 42 }));
        assert_eq!(h.state.read().profiles, store_of(&[default, max]));
    }

    #[test]
    /// OC-E-069 — a profile without a limit is accepted and replaces nothing, not even the one
    /// with its ID.
    fn ut_profile_without_limit_keeps_the_stored_one() {
        let stored = dated(set_profile(1, 1, "TxDefaultProfile", 0, 16.0));
        let h = handler_with(two_connectors());
        install(&h, stored.clone());
        let mut empty = set_profile(1, 1, "TxDefaultProfile", 0, 6.0);
        empty["csChargingProfiles"]["chargingSchedule"]["chargingSchedulePeriod"] = json!([]);
        install(&h, empty);
        assert_eq!(limits(&h, 1).default, amps(16.0));
        assert_eq!(h.state.read().profiles, store_of(&[stored]));
    }

    #[test]
    /// OC-E-071 — a clear request without any criterion removes every stored profile.
    fn ut_clear_without_criteria_removes_everything() {
        let h = handler_with(live_two_connectors());
        install(&h, set_profile(1, 1, "TxProfile", 0, 16.0));
        install(&h, set_profile(2, 2, "TxDefaultProfile", 0, 10.0));
        install(&h, set_profile(3, 0, "ChargePointMaxProfile", 0, 32.0));
        assert_eq!(limits(&h, 1).max, amps(32.0));
        assert_eq!(clear(&h, json!({})), "Accepted");
        assert_eq!(h.state.read().profiles, ProfileStore::default());
    }

    #[test]
    /// OC-E-129 — the first period's limit holds for the whole duration.
    fn ut_first_period_holds_for_the_whole_duration() {
        let mut payload = set_profile(1, 1, "TxDefaultProfile", 0, 16.0);
        let schedule = &mut payload["csChargingProfiles"]["chargingSchedule"];
        schedule["duration"] = json!(60);
        schedule["chargingSchedulePeriod"] = json!([
            { "startPeriod": 0, "limit": 16.0 },
            { "startPeriod": 30, "limit": 6.0 },
        ]);
        let h = handler_with(two_connectors());
        let before = now_ms();
        install(&h, payload);
        assert_eq!(limits_at(&h, 1, before + 45_000).default, amps(16.0));
        assert_eq!(limits_at(&h, 1, now_ms() + 61_000).default, None);
    }

    #[test]
    /// OC-E-130 — a `Recurring` profile runs once.
    fn ut_recurring_profile_runs_once() {
        let mut payload = set_profile(1, 1, "TxDefaultProfile", 0, 16.0);
        payload["csChargingProfiles"]["chargingProfileKind"] = json!("Recurring");
        payload["csChargingProfiles"]["recurrencyKind"] = json!("Daily");
        payload["csChargingProfiles"]["chargingSchedule"]["duration"] = json!(60);
        let h = handler_with(two_connectors());
        install(&h, payload);
        let after = now_ms();
        assert_eq!(limits_at(&h, 1, after).default, amps(16.0));
        assert_eq!(limits_at(&h, 1, after + 86_401_000).default, None);
    }

    #[test]
    /// OC-E-133 — a `TxProfile` without a transaction ID belongs to the running transaction.
    fn ut_tx_profile_without_transaction_id_uses_the_running_one() {
        let h = handler_with(live_two_connectors());
        install(&h, set_profile(1, 1, "TxProfile", 0, 16.0));
        assert_eq!(limits(&h, 1).tx, amps(16.0));
        drive(&h, "RemoteStopTransaction", json!({ "transactionId": 42 }));
        assert_eq!(h.state.read().profiles, ProfileStore::default());
    }

    #[test]
    /// OC-R-254 — a lower stack level does not replace the limit of a higher one.
    fn ut_scenario_higher_stack_level_wins() {
        let h = handler_with(two_connectors());
        install(&h, set_profile(1, 1, "TxDefaultProfile", 1, 16.0));
        install(&h, set_profile(2, 1, "TxDefaultProfile", 0, 6.0));
        assert_eq!(limits(&h, 1).default, amps(16.0));
    }

    #[test]
    /// OC-R-252, OC-R-254 — when a profile's duration is over, the next level applies.
    fn ut_scenario_ended_profile_hands_over() {
        let mut short = set_profile(1, 1, "TxDefaultProfile", 1, 16.0);
        short["csChargingProfiles"]["chargingSchedule"]["duration"] = json!(60);
        let h = handler_with(two_connectors());
        install(&h, short);
        install(&h, set_profile(2, 1, "TxDefaultProfile", 0, 6.0));
        assert_eq!(limits(&h, 1).default, amps(16.0));
        assert_eq!(limits_at(&h, 1, now_ms() + 61_000).default, amps(6.0));
    }

    #[test]
    /// OC-R-252, OC-R-254 — a profile with a later `startSchedule` counts from then on.
    fn ut_scenario_future_profile_waits_for_its_start() {
        let mut later = set_profile(2, 1, "TxDefaultProfile", 1, 16.0);
        later["csChargingProfiles"]["chargingSchedule"]["startSchedule"] =
            json!(rfc3339(crate::time::now_unix_ms() + 300_000));
        let h = handler_with(two_connectors());
        install(&h, set_profile(1, 1, "TxDefaultProfile", 0, 6.0));
        install(&h, later);
        assert_eq!(limits(&h, 1).default, amps(6.0));
        assert_eq!(limits_at(&h, 1, now_ms() + 360_000).default, amps(16.0));
    }

    #[test]
    /// OC-R-068, OC-R-264 — clearing by ID removes that profile once.
    fn ut_scenario_clear_one_profile_by_id() {
        let second = dated(set_profile(2, 1, "TxDefaultProfile", 1, 6.0));
        let h = handler_with(two_connectors());
        install(&h, set_profile(1, 1, "TxDefaultProfile", 0, 16.0));
        install(&h, second.clone());
        assert_eq!(clear(&h, json!({ "id": 1 })), "Accepted");
        assert_eq!(h.state.read().profiles, store_of(&[second]));
        assert_eq!(clear(&h, json!({ "id": 1 })), "Unknown");
    }

    #[test]
    /// OC-R-261 — a `TxProfile` without a transaction is rejected and changes no limit.
    fn ut_scenario_tx_profile_without_transaction() {
        let h = handler_with(two_connectors());
        install(&h, set_profile(1, 1, "TxDefaultProfile", 0, 6.0));
        let before = limits(&h, 1);
        let payload = set_profile(2, 1, "TxProfile", 0, 16.0);
        assert_eq!(
            answer(&h, "SetChargingProfile", payload)["status"],
            "Rejected"
        );
        assert_eq!(limits(&h, 1), before);
    }

    /// A state whose connectors 1 to 3 read 12.5, 7 and 3 kWh. Each named one holds a transaction
    /// with its ID and a transaction-scoped limit.
    fn three_connectors(live: &[(i64, i64)]) -> CsState {
        let mut s = two_connectors();
        s.add_connector(3);
        for (id, energy) in [(1, 12.5), (2, 7.0), (3, 3.0)] {
            let c = s.connector_mut(id).expect("connector exists");
            c.total_energy = energy;
            c.session_energy = 1.5;
            c.status = "Charging".to_string();
        }
        for &(id, tx) in live {
            let c = s.connector_mut(id).expect("connector exists");
            c.transaction_id = Some(tx);
            s.profiles.install(ChargingProfile {
                id,
                assignment: Assignment::Tx {
                    id,
                    transaction: tx.to_string(),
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
            });
        }
        s
    }

    /// Drive `name` through `respond` and return each stop report as connector, scope and payload.
    fn reports(
        h: &CsStateHandler,
        name: &str,
        payload: serde_json::Value,
    ) -> Vec<(i64, Scope, serde_json::Value)> {
        let action = V1_6::decode_call(name, payload).expect("action decodes");
        let mut stops = Vec::new();
        assert!(h.respond(&action, &mut stops).0.is_ok(), "{name} rejected");
        stops
            .into_iter()
            .map(|item| {
                let AfterAnswer::Stop(r) = item else {
                    panic!("expected a stop report");
                };
                assert_eq!(V1_6::action_name(&r.stop), "StopTransaction");
                let payload = V1_6::encode_action(&r.stop).expect("stop encodes");
                (r.connector_id, r.scope, payload)
            })
            .collect()
    }

    /// Assert a stop report's wire fields.
    fn assert_stop(payload: &serde_json::Value, tx: i64, meter_stop: i64, reason: &str) {
        assert_eq!(payload["transactionId"], tx);
        assert_eq!(payload["meterStop"], meter_stop);
        assert_eq!(payload["reason"], reason);
        assert!(payload.get("idTag").is_none(), "{payload}");
    }

    #[test]
    /// OC-R-210, OC-R-212, OC-R-214, OC-R-218 — a remote stop reports the ended transaction with
    /// its ID, the meter reading, the reason `Remote` and no ID token.
    fn ut_remote_stop_reports_the_transaction() {
        let h = handler_with(three_connectors(&[(1, 42)]));
        let stops = reports(&h, "RemoteStopTransaction", json!({ "transactionId": 42 }));
        assert_eq!(stops.len(), 1);
        assert_eq!((stops[0].0, stops[0].1), (1, Scope::connector(1)));
        assert_stop(&stops[0].2, 42, 12_500, "Remote");
    }

    #[test]
    /// OC-R-071, OC-R-072, OC-R-211, OC-R-212, OC-R-214, OC-R-218, OC-E-104 — a reset reports each
    /// live transaction with the reason of its type and the meter reading from before the reset,
    /// reports nothing for an idle connector, and resets every connector.
    fn ut_reset_reports_each_live_transaction() {
        for (kind, reason) in [("Soft", "SoftReset"), ("Hard", "HardReset")] {
            let h = handler_with(three_connectors(&[(1, 41), (2, 42)]));
            let stops = reports(&h, "Reset", json!({ "type": kind }));
            assert_eq!(stops.len(), 2, "{kind}");
            assert_eq!((stops[0].0, stops[0].1), (1, Scope::connector(1)));
            assert_eq!((stops[1].0, stops[1].1), (2, Scope::connector(2)));
            assert_stop(&stops[0].2, 41, 12_500, reason);
            assert_stop(&stops[1].2, 42, 7_000, reason);
            let st = h.state.read();
            for c in &st.connectors {
                assert_eq!(c.status, "Available");
                assert_eq!(c.session_energy, 0.0);
                assert_eq!(c.transaction_id, None);
            }
            assert_eq!(st.profiles, ProfileStore::default());
        }
    }

    #[test]
    /// OC-E-074 — a remote stop for a transaction that is not live succeeds and reports nothing.
    fn ut_remote_stop_of_unknown_transaction_reports_nothing() {
        let h = handler_with(three_connectors(&[(1, 42)]));
        let stops = reports(&h, "RemoteStopTransaction", json!({ "transactionId": 7 }));
        assert!(stops.is_empty());
        assert_eq!(
            h.state.read().connector(1).unwrap().transaction_id,
            Some(42)
        );
    }

    #[tokio::test]
    /// OC-E-105 — a follow-up dropped before it runs leaves the transaction cleared and sends no
    /// stop message.
    async fn ut_dropped_follow_up_leaves_transaction_cleared() {
        let messages = Arc::new(tokio::sync::RwLock::new(Vec::<OcppMessage>::new()));
        let state = Arc::new(RwLock::new(three_connectors(&[(1, 42)])));
        let handler = CsStateHandler::new(
            Arc::new(AtomicBool::new(false)),
            messages.clone(),
            state.clone(),
            OcppSender::<V1_6>::detached(messages.clone()),
        );
        let action = V1_6::decode_call("RemoteStopTransaction", json!({ "transactionId": 42 }))
            .expect("action decodes");
        let (answer, follow_up) = handler.handle_call_with_follow_up(action).await;
        assert!(answer.is_ok());
        drop(follow_up.expect("a follow-up for the ended transaction"));
        assert_eq!(state.read().connector(1).unwrap().transaction_id, None);
        assert!(
            messages
                .read()
                .await
                .iter()
                .all(|m| m.name != "StopTransaction")
        );
    }

    /// Start a recording CSMS and a client over `state`, deliver `action` to the client, and wait
    /// for `expected` Calls from it.
    async fn calls_after(
        state: CsState,
        action: Action16,
        fault: Fault,
        timeout_ms: Option<u64>,
        expected: usize,
    ) -> (Response16, Vec<(String, serde_json::Value)>) {
        let calls = Calls::default();
        let server = start_csms::<V1_6>(calls.clone(), fault).await;
        let mut client = connected_client(&server, Arc::new(RwLock::new(state)), timeout_ms).await;
        let conn = wait_until(
            "CS connection",
            std::time::Duration::from_millis(20),
            std::time::Duration::from_secs(10),
            || server.registry().connection_ids().first().copied(),
        )
        .await;
        let response = server.call(conn, action).await.expect("call failed");
        wait_until(
            "the client's Calls",
            std::time::Duration::from_millis(20),
            std::time::Duration::from_secs(10),
            || (calls.lock().len() >= expected).then_some(()),
        )
        .await;
        // Lets a surplus Call arrive before the assertions.
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        let seen = calls.lock().clone();
        client.stop().await.expect("client stop");
        server.terminate().await.expect("server terminate");
        (response, seen)
    }

    fn remote_stop(tx: i64) -> Action16 {
        V1_6::decode_call("RemoteStopTransaction", json!({ "transactionId": tx }))
            .expect("action decodes")
    }

    fn names(calls: &[(String, serde_json::Value)]) -> Vec<&str> {
        calls.iter().map(|(n, _)| n.as_str()).collect()
    }

    fn assert_available(call: &(String, serde_json::Value), connector: i64) {
        assert_eq!(call.0, "StatusNotification");
        assert_eq!(call.1["connectorId"], connector);
        assert_eq!(call.1["status"], "Available");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    /// OC-R-210, OC-R-212, OC-R-214, OC-R-215, OC-R-218 — the CSMS receives the `StopTransaction`
    /// of a remote stop, then the connector's `StatusNotification`.
    async fn it_remote_stop_is_reported_to_the_csms() {
        let (response, calls) = calls_after(
            three_connectors(&[(1, 42)]),
            remote_stop(42),
            Fault::None,
            None,
            2,
        )
        .await;
        let response = V1_6::encode_response(&response).expect("response encodes");
        assert_eq!(response["status"], "Accepted");
        assert_eq!(names(&calls), ["StopTransaction", "StatusNotification"]);
        assert_stop(&calls[0].1, 42, 12_500, "Remote");
        assert_available(&calls[1], 1);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    /// OC-R-211, OC-R-212, OC-R-214, OC-R-215, OC-E-104 — a reset reports each live transaction
    /// followed by its connector's `StatusNotification`, and nothing for an idle connector.
    async fn it_reset_is_reported_per_transaction() {
        let reset = V1_6::decode_call("Reset", json!({ "type": "Hard" })).expect("action decodes");
        let (_, calls) = calls_after(
            three_connectors(&[(1, 41), (2, 42)]),
            reset,
            Fault::None,
            None,
            4,
        )
        .await;
        assert_eq!(
            names(&calls),
            [
                "StopTransaction",
                "StatusNotification",
                "StopTransaction",
                "StatusNotification"
            ]
        );
        assert_stop(&calls[0].1, 41, 12_500, "HardReset");
        assert_available(&calls[1], 1);
        assert_stop(&calls[2].1, 42, 7_000, "HardReset");
        assert_available(&calls[3], 2);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    /// OC-R-215, OC-E-106 — a rejected stop message is still followed by the status.
    async fn it_rejected_stop_is_followed_by_a_status() {
        let (_, calls) = calls_after(
            three_connectors(&[(1, 42)]),
            remote_stop(42),
            Fault::Reject("StopTransaction"),
            None,
            2,
        )
        .await;
        assert_eq!(names(&calls), ["StopTransaction", "StatusNotification"]);
        assert_available(&calls[1], 1);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    /// OC-R-215, OC-E-106 — a stop message the CSMS never answers is still followed by the status.
    async fn it_unanswered_stop_is_followed_by_a_status() {
        let (_, calls) = calls_after(
            three_connectors(&[(1, 42)]),
            remote_stop(42),
            Fault::NoAnswer("StopTransaction"),
            Some(200),
            2,
        )
        .await;
        assert_eq!(names(&calls), ["StopTransaction", "StatusNotification"]);
        assert_available(&calls[1], 1);
    }

    #[test]
    /// OC-R-072, OC-R-263 — a reset keeps the profiles that are not scoped to a transaction.
    fn ut_reset_keeps_other_profiles() {
        let mut s = three_connectors(&[(1, 41)]);
        let default = ChargingProfile {
            id: 2,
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
        };
        s.profiles.install(default.clone());
        let h = handler_with(s);
        reports(&h, "Reset", json!({ "type": "Hard" }));
        let mut expected = ProfileStore::default();
        expected.install(default);
        assert_eq!(h.state.read().profiles, expected);
    }

    fn trigger(payload: serde_json::Value) -> Action16 {
        V1_6::decode_call("TriggerMessage", payload).expect("action decodes")
    }

    /// The answered status and the messages to send after it.
    fn trigger_answer(h: &CsStateHandler, requested: &str) -> (String, Vec<TriggeredMessage>) {
        let mut after = Vec::new();
        let response = h
            .respond(
                &trigger(json!({ "requestedMessage": requested })),
                &mut after,
            )
            .0
            .expect("answered");
        let response = V1_6::encode_response(&response).expect("response encodes");
        let messages = after
            .into_iter()
            .map(|item| {
                let AfterAnswer::Trigger(message) = item else {
                    panic!("expected a triggered message");
                };
                message
            })
            .collect();
        (
            response["status"].as_str().expect("status").to_string(),
            messages,
        )
    }

    #[test]
    /// OC-R-232, OC-R-237, OC-R-242, OC-E-118 — the four supported messages are `Accepted`, the
    /// others `NotImplemented`, no target covers every connector, and without one there is nothing
    /// to report.
    fn ut_trigger_answers() {
        use TriggeredMessage::{BootNotification, Heartbeat, MeterValues, StatusNotification};

        let connector = |connector| crate::module::ocpp::config::device::ConnectorRef {
            evse: None,
            connector,
        };
        let h = handler_with(two_connectors());
        for (requested, messages) in [
            ("BootNotification", vec![BootNotification]),
            ("Heartbeat", vec![Heartbeat]),
            (
                "MeterValues",
                vec![MeterValues(connector(1)), MeterValues(connector(2))],
            ),
            (
                "StatusNotification",
                vec![
                    StatusNotification(connector(1)),
                    StatusNotification(connector(2)),
                ],
            ),
        ] {
            assert_eq!(
                trigger_answer(&h, requested),
                ("Accepted".to_string(), messages),
                "{requested}"
            );
        }
        for requested in [
            "DiagnosticsStatusNotification",
            "FirmwareStatusNotification",
        ] {
            assert_eq!(
                trigger_answer(&h, requested),
                ("NotImplemented".to_string(), vec![]),
                "{requested}"
            );
        }

        let mut empty = CsState::default();
        empty.connectors.clear();
        let h = handler_with(empty);
        for requested in ["MeterValues", "StatusNotification"] {
            assert_eq!(
                trigger_answer(&h, requested),
                ("Rejected".to_string(), vec![]),
                "{requested}"
            );
        }
    }

    #[tokio::test]
    /// OC-E-120 — a follow-up dropped before it runs sends none of the triggered messages.
    async fn ut_dropped_trigger_follow_up_sends_nothing() {
        let messages = Arc::new(tokio::sync::RwLock::new(Vec::<OcppMessage>::new()));
        let handler = CsStateHandler::new(
            Arc::new(AtomicBool::new(false)),
            messages.clone(),
            Arc::new(RwLock::new(two_connectors())),
            OcppSender::<V1_6>::detached(messages.clone()),
        );
        let (answer, follow_up) = handler
            .handle_call_with_follow_up(trigger(json!({ "requestedMessage": "MeterValues" })))
            .await;
        assert!(answer.is_ok());
        drop(follow_up.expect("a follow-up for the triggered messages"));
        assert!(
            messages
                .read()
                .await
                .iter()
                .all(|m| m.name != "MeterValues")
        );
    }

    fn trigger_status(response: &Response16) -> serde_json::Value {
        V1_6::encode_response(response).expect("response encodes")["status"].clone()
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    /// OC-R-230, OC-R-231, OC-R-242, OC-R-245 — a trigger for one connector's status sends that
    /// status and no other Call.
    async fn it_trigger_reports_one_connector() {
        let mut state = two_connectors();
        state.connector_mut(1).expect("connector exists").status = "Faulted".to_string();
        let (response, calls) = calls_after(
            state,
            trigger(json!({ "requestedMessage": "StatusNotification", "connectorId": 1 })),
            Fault::None,
            None,
            1,
        )
        .await;
        assert_eq!(trigger_status(&response), "Accepted");
        assert_eq!(names(&calls), ["StatusNotification"]);
        assert_eq!(calls[0].1["connectorId"], 1);
        assert_eq!(calls[0].1["status"], "Faulted");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    /// OC-R-230, OC-R-232, OC-R-233, OC-R-238, OC-R-239, OC-R-242, OC-R-245 — a trigger naming no
    /// connector sends one `MeterValues` per connector in list order, without a transaction.
    async fn it_trigger_sends_meter_values_per_connector() {
        let (response, calls) = calls_after(
            two_connectors(),
            trigger(json!({ "requestedMessage": "MeterValues" })),
            Fault::None,
            None,
            2,
        )
        .await;
        assert_eq!(trigger_status(&response), "Accepted");
        assert_eq!(names(&calls), ["MeterValues", "MeterValues"]);
        assert_eq!(calls[0].1["connectorId"], 1);
        assert_eq!(calls[1].1["connectorId"], 2);
        for (_, payload) in &calls {
            let samples = payload["meterValue"][0]["sampledValue"]
                .as_array()
                .expect("samples");
            assert!(!samples.is_empty());
            assert!(samples.iter().all(|s| s["context"] == "Trigger"));
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    /// OC-E-125 — a rejected or unanswered triggered message does not stop the rest.
    async fn it_failed_triggered_message_does_not_stop_the_rest() {
        for (fault, timeout_ms) in [
            (Fault::Reject("MeterValues"), None),
            (Fault::NoAnswer("MeterValues"), Some(200)),
        ] {
            let (_, calls) = calls_after(
                two_connectors(),
                trigger(json!({ "requestedMessage": "MeterValues" })),
                fault,
                timeout_ms,
                2,
            )
            .await;
            assert_eq!(names(&calls), ["MeterValues", "MeterValues"]);
        }
    }
}
