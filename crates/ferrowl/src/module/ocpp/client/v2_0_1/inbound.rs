//! OCPP 2.0.1 inbound (CSMS→CS) decision logic — the fully-typed [`Inbound`] impl the generic
//! [`CsStateHandler`](crate::module::ocpp::client::handler) delegates to. It matches the typed
//! `Action201` enum, reads typed request fields, mutates the shared [`CsState`], and builds typed
//! `rust_ocpp::v2_0_1` responses; no `serde_json::Value` is touched, except that the meter samples
//! of a stop report come from the connector's `meter_value_json`. GetVariables is answered from
//! the variable store, SetVariables writes it, Reset mutates state, a TriggerMessage sends the
//! requested messages after its answer, EVSE-scoped Calls are simulated against the connector on
//! the targeted EVSE, and every other inbound Call is default-accepted (OC-R-064). The
//! 2.1 twin (`v2_1/inbound.rs`) is a deliberate near-copy — identical decision logic over the 2.1
//! types.

use std::sync::Arc;

use parking_lot::RwLock;

use ferrowl_ocpp::v2_0_1::datatypes::get_variable_result::GetVariableResultType;
use ferrowl_ocpp::v2_0_1::datatypes::set_variable_result::SetVariableResultType;
use ferrowl_ocpp::v2_0_1::datatypes::transaction::TransactionType;
use ferrowl_ocpp::v2_0_1::enumerations::charging_profile_purpose::ChargingProfilePurposeEnumType;
use ferrowl_ocpp::v2_0_1::enumerations::charging_profile_status::ChargingProfileStatusEnumType;
use ferrowl_ocpp::v2_0_1::enumerations::charging_rate_unit::ChargingRateUnitEnumType;
use ferrowl_ocpp::v2_0_1::enumerations::clear_charging_profile_status::ClearChargingProfileStatusEnumType;
use ferrowl_ocpp::v2_0_1::enumerations::get_variable_status::GetVariableStatusEnumType;
use ferrowl_ocpp::v2_0_1::enumerations::message_trigger::MessageTriggerEnumType;
use ferrowl_ocpp::v2_0_1::enumerations::operational_status::OperationalStatusEnumType;
use ferrowl_ocpp::v2_0_1::enumerations::reason::ReasonEnumType;
use ferrowl_ocpp::v2_0_1::enumerations::reset_status::ResetStatusEnumType;
use ferrowl_ocpp::v2_0_1::enumerations::set_variable_status::SetVariableStatusEnumType;
use ferrowl_ocpp::v2_0_1::enumerations::transaction_event::TransactionEventEnumType;
use ferrowl_ocpp::v2_0_1::enumerations::trigger_message_status::TriggerMessageStatusEnumType;
use ferrowl_ocpp::v2_0_1::enumerations::trigger_reason::TriggerReasonEnumType;
use ferrowl_ocpp::v2_0_1::messages::clear_charging_profile::ClearChargingProfileResponse;
use ferrowl_ocpp::v2_0_1::messages::get_variables::GetVariablesResponse;
use ferrowl_ocpp::v2_0_1::messages::reset::ResetResponse;
use ferrowl_ocpp::v2_0_1::messages::set_charging_profile::{
    SetChargingProfileRequest, SetChargingProfileResponse,
};
use ferrowl_ocpp::v2_0_1::messages::set_variables::SetVariablesResponse;
use ferrowl_ocpp::v2_0_1::messages::transaction_event::TransactionEventRequest;
use ferrowl_ocpp::v2_0_1::messages::trigger_message::TriggerMessageResponse;
use ferrowl_ocpp::v2_1::enumerations::charging_profile_purpose::ChargingProfilePurposeEnumType as CommonPurpose;
use ferrowl_ocpp::v2_1::enumerations::charging_rate_unit::ChargingRateUnitEnumType as CommonRateUnit;
use ferrowl_ocpp::{Action201, CallError, CallErrorCode, Response201, V2_0_1, Version};

use crate::module::ocpp::client::backend::{AfterAnswer, OcppSender, StopReport, rfc3339_now};
use crate::module::ocpp::client::charging::{
    Assignment, ChargingProfile, ClearCriteria, Limit, ProfileStore,
};
use crate::module::ocpp::client::config::ConfigKey;
use crate::module::ocpp::client::handler::Inbound;
use crate::module::ocpp::client::trigger::TriggeredMessage;
use crate::module::ocpp::client::v2_0_1::state::{ChargingState, ConnectorState, CsState};
use crate::module::ocpp::client::v2_common::live_transactions;
use crate::module::ocpp::lock::{with_state, with_state_mut};
use crate::module::ocpp::scope::Scope;

fn purpose(p: &ChargingProfilePurposeEnumType) -> CommonPurpose {
    match p {
        ChargingProfilePurposeEnumType::TxProfile => CommonPurpose::TxProfile,
        ChargingProfilePurposeEnumType::TxDefaultProfile => CommonPurpose::TxDefaultProfile,
        ChargingProfilePurposeEnumType::ChargingStationMaxProfile => {
            CommonPurpose::ChargingStationMaxProfile
        }
        ChargingProfilePurposeEnumType::ChargingStationExternalConstraints => {
            CommonPurpose::ChargingStationExternalConstraints
        }
    }
}

/// `None` when the profile carries no limit.
fn stored_profile(
    req: &SetChargingProfileRequest,
    assignment: Assignment,
    received_ms: i64,
) -> Option<ChargingProfile> {
    let profile = &req.charging_profile;
    let schedule = profile.charging_schedule.first()?;
    let period = schedule.charging_schedule_period.first()?;
    Some(ChargingProfile {
        id: profile.id.into(),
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
                ChargingRateUnitEnumType::A => CommonRateUnit::A,
                ChargingRateUnitEnumType::W => CommonRateUnit::W,
            },
        },
    })
}

/// Stores the profile of a SetChargingProfile, unless it is rejected or carries no limit.
fn install_profile(
    s: &mut CsState,
    req: &SetChargingProfileRequest,
) -> (ChargingProfileStatusEnumType, String) {
    let profile = &req.charging_profile;
    // Without a numeric ChargeProfileMaxStackLevel key there is no ceiling.
    let max_stack = s
        .config
        .iter()
        .find(|c| c.key == "ChargeProfileMaxStackLevel")
        .and_then(|c| c.value.parse::<i64>().ok());
    let stack = i64::from(profile.stack_level);
    if let Some(max) = max_stack
        && stack > max
    {
        return (
            ChargingProfileStatusEnumType::Rejected,
            format!("rejected: stackLevel {stack} > max {max}"),
        );
    }
    let Some(assignment) = Assignment::resolve(
        purpose(&profile.charging_profile_purpose),
        req.evse_id.into(),
        profile.transaction_id.as_deref(),
        &s.running_transactions(),
    ) else {
        return (
            ChargingProfileStatusEnumType::Rejected,
            "rejected: TxProfile fits no running transaction".to_string(),
        );
    };
    let received_ms = crate::time::now_unix_ms() as i64;
    let Some(stored) = stored_profile(req, assignment, received_ms) else {
        return (
            ChargingProfileStatusEnumType::Accepted,
            "no limit in profile".to_string(),
        );
    };
    let context = format!(
        "{:?} limit {} {}",
        profile.charging_profile_purpose,
        stored.limit.value,
        stored.limit.unit_str()
    );
    s.profiles.install(stored);
    (ChargingProfileStatusEnumType::Accepted, context)
}

/// Ends the connector's transaction, if any, and builds its stop report from the meter reading
/// before that.
fn stop_report(
    c: &mut ConnectorState,
    profiles: &mut ProfileStore,
    trigger_reason: TriggerReasonEnumType,
    stopped_reason: ReasonEnumType,
) -> Option<StopReport<V2_0_1>> {
    c.transaction_id.as_ref()?;
    let seq_no = c.next_seq();
    let meter_value = serde_json::from_value(c.meter_value_json()).ok();
    let transaction_id = c.end_tx(profiles)?;
    Some(StopReport {
        scope: Scope::evse(c.evse_id, None),
        connector_id: c.connector_id,
        stop: Action201::TransactionEvent(Box::new(TransactionEventRequest {
            event_type: TransactionEventEnumType::Ended,
            meter_value,
            seq_no,
            timestamp: rfc3339_now().parse().expect("rfc3339_now returns RFC 3339"),
            trigger_reason,
            transaction_info: TransactionType {
                charging_state: Some(c.charging_state.into()),
                stopped_reason: Some(stopped_reason),
                transaction_id,
                ..Default::default()
            },
            ..Default::default()
        })),
    })
}

impl Inbound for V2_0_1 {
    fn respond(
        state: &Arc<RwLock<CsState>>,
        sender: &OcppSender<V2_0_1>,
        action: &Action201,
        after: &mut Vec<AfterAnswer<V2_0_1>>,
    ) -> (Result<Response201, CallError>, String) {
        match action {
            Action201::GetVariables(req) => with_state(state, |s| {
                let get_variable_result = req
                    .get_variable_data
                    .iter()
                    .map(|d| {
                        let found = s.config.iter().find(|c| c.key == d.variable.name);
                        GetVariableResultType {
                            attribute_status: match found {
                                Some(_) => GetVariableStatusEnumType::Accepted,
                                None => GetVariableStatusEnumType::UnknownVariable,
                            },
                            attribute_type: d.attribute_type.clone(),
                            attribute_value: found.map(|c| c.value.clone()),
                            component: d.component.clone(),
                            variable: d.variable.clone(),
                            attribute_status_info: None,
                            custom_data: None,
                        }
                    })
                    .collect();
                (
                    Ok(Response201::GetVariables(Box::new(GetVariablesResponse {
                        get_variable_result,
                        custom_data: None,
                    }))),
                    "answered from variables".to_string(),
                )
            }),
            Action201::SetVariables(req) => with_state_mut(state, |s| {
                let set_variable_result = req
                    .set_variable_data
                    .iter()
                    .map(|d| {
                        let attribute_status =
                            match s.config.iter_mut().find(|c| c.key == d.variable.name) {
                                Some(c) if c.readonly => SetVariableStatusEnumType::Rejected,
                                Some(c) => {
                                    c.value.clone_from(&d.attribute_value);
                                    SetVariableStatusEnumType::Accepted
                                }
                                None => {
                                    s.config.push(ConfigKey {
                                        key: d.variable.name.clone(),
                                        value: d.attribute_value.clone(),
                                        readonly: false,
                                    });
                                    SetVariableStatusEnumType::Accepted
                                }
                            };
                        SetVariableResultType {
                            attribute_status,
                            attribute_type: d.attribute_type.clone(),
                            component: d.component.clone(),
                            variable: d.variable.clone(),
                            attribute_status_info: None,
                            custom_data: None,
                        }
                    })
                    .collect();
                (
                    Ok(Response201::SetVariables(Box::new(SetVariablesResponse {
                        set_variable_result,
                        custom_data: None,
                    }))),
                    "variables updated".to_string(),
                )
            }),
            // OC-E-103: the reset type is ignored, every type ends the transaction at once.
            Action201::Reset(req) => with_state_mut(state, |s| {
                let evse = req.evse_id.map(i64::from).filter(|&e| e != 0);
                let CsState {
                    connectors,
                    profiles,
                    ..
                } = s;
                for c in connectors
                    .iter_mut()
                    .filter(|c| evse.is_none_or(|e| c.evse_id == e))
                {
                    after.extend(
                        stop_report(
                            c,
                            profiles,
                            TriggerReasonEnumType::ResetCommand,
                            ReasonEnumType::ImmediateReset,
                        )
                        .map(AfterAnswer::Stop),
                    );
                    c.status = "Available".to_string();
                    c.session_energy = 0.0;
                    c.charging_state = ChargingState::Idle;
                }
                (
                    Ok(Response201::Reset(Box::new(ResetResponse {
                        status: ResetStatusEnumType::Accepted,
                        status_info: None,
                        custom_data: None,
                    }))),
                    "state reset".to_string(),
                )
            }),
            Action201::SetChargingProfile(req) => with_state_mut(state, |s| {
                let (status, context) = install_profile(s, req);
                (
                    Ok(Response201::SetChargingProfile(Box::new(
                        SetChargingProfileResponse {
                            status,
                            status_info: None,
                            custom_data: None,
                        },
                    ))),
                    context,
                )
            }),
            Action201::ReserveNow(req) => {
                let tag = req.id_token.id_token.clone();
                let id = Some(req.id as i64);
                with_state_mut(state, |s| {
                    // An evseId-less (or evseId 0) ReserveNow reserves the station itself
                    // (CS-level); otherwise it targets the connector on that EVSE (entries are
                    // addressed by EVSE id).
                    let context = match req.evse_id.filter(|&e| e != 0) {
                        Some(e) => match s.connector_mut_by_evse(e as i64) {
                            Some(c) => {
                                c.reserved_rfid = Some(tag.clone());
                                c.reservation_id = id;
                                format!("reserved evse {e} for {tag}")
                            }
                            None => format!("unknown evse {e}"),
                        },
                        None => {
                            s.reserved_rfid = Some(tag.clone());
                            s.reservation_id = id;
                            format!("reserved CS for {tag}")
                        }
                    };
                    let resp = V2_0_1::default_response("ReserveNow")
                        .expect("ReserveNow is a known action");
                    (Ok(resp), context)
                })
            }
            Action201::CancelReservation(req) => with_state_mut(state, |s| {
                // Clear whichever level holds the matching reservationId.
                let rid = req.reservation_id as i64;
                let context = if s.reservation_id == Some(rid) {
                    s.reserved_rfid = None;
                    s.reservation_id = None;
                    format!("cancelled CS reservation {rid}")
                } else if let Some(c) = s
                    .connectors
                    .iter_mut()
                    .find(|c| c.reservation_id == Some(rid))
                {
                    c.reserved_rfid = None;
                    c.reservation_id = None;
                    format!("cancelled evse {} reservation {rid}", c.evse_id)
                } else {
                    "no matching reservation".to_string()
                };
                let resp = V2_0_1::default_response("CancelReservation")
                    .expect("CancelReservation is a known action");
                (Ok(resp), context)
            }),
            Action201::ChangeAvailability(req) => {
                let status = match req.operational_status {
                    OperationalStatusEnumType::Inoperative => "Unavailable",
                    _ => "Available",
                };
                with_state_mut(state, |s| {
                    // An evseId-less (or evseId 0) ChangeAvailability targets the whole station.
                    let context = match req.evse.as_ref().map(|e| e.id as i64).filter(|&e| e != 0) {
                        Some(e) => {
                            if let Some(c) = s.connector_mut_by_evse(e) {
                                c.status = status.to_string();
                            }
                            format!("evse {e} -> {status}")
                        }
                        None => {
                            for c in &mut s.connectors {
                                c.status = status.to_string();
                            }
                            format!("all -> {status}")
                        }
                    };
                    let resp = V2_0_1::default_response("ChangeAvailability")
                        .expect("ChangeAvailability is a known action");
                    (Ok(resp), context)
                })
            }
            Action201::RequestStartTransaction(req) => {
                // OC-R-070 — the response is still built synchronously (Accepted, from the
                // resolved connector), but the actual `TransactionEvent(Started)` + coupled
                // `StatusNotification` (OC-R-122) are sent asynchronously through the same send
                // path the RFID/operator flow uses, so the CSMS observes them as real Calls
                // rather than a local state mutation. The send path's
                // `V::start_event`/`apply_post_send` write `"Occupied"`;
                // `ConnectorStatusEnumType` has no `"Charging"` variant.
                let has_target = with_state(state, |s| {
                    req.evse_id
                        .filter(|&e| e != 0)
                        .and_then(|e| s.connectors.iter().position(|c| c.evse_id == e as i64))
                        .or((!s.connectors.is_empty()).then_some(0))
                        .is_some()
                });
                let context = if has_target {
                    let scope = req
                        .evse_id
                        .filter(|&e| e != 0)
                        .map_or(crate::module::ocpp::scope::Scope::CS, |e| {
                            crate::module::ocpp::scope::Scope::evse(e as i64, None)
                        });
                    drop(
                        crate::module::ocpp::client::backend::spawn_remote_transaction_start(
                            sender.clone(),
                            state.clone(),
                            scope,
                        ),
                    );
                    "starting tx".to_string()
                } else {
                    "no connector to start".to_string()
                };
                let resp = V2_0_1::default_response("RequestStartTransaction")
                    .expect("RequestStartTransaction is a known action");
                (Ok(resp), context)
            }
            Action201::RequestStopTransaction(req) => {
                let tx = req.transaction_id.clone();
                with_state_mut(state, |s| {
                    let CsState {
                        connectors,
                        profiles,
                        ..
                    } = s;
                    let context = match connectors
                        .iter_mut()
                        .find(|c| c.transaction_id.as_deref() == Some(tx.as_str()))
                    {
                        Some(c) => {
                            after.extend(
                                stop_report(
                                    c,
                                    profiles,
                                    TriggerReasonEnumType::RemoteStop,
                                    ReasonEnumType::Remote,
                                )
                                .map(AfterAnswer::Stop),
                            );
                            format!("stopped tx {tx} on evse {}", c.evse_id)
                        }
                        None => format!("no active tx {tx}"),
                    };
                    let resp = V2_0_1::default_response("RequestStopTransaction")
                        .expect("RequestStopTransaction is a known action");
                    (Ok(resp), context)
                })
            }
            Action201::ClearChargingProfile(req) => {
                let criteria = req.charging_profile_criteria.as_ref();
                let criteria = ClearCriteria {
                    profile_id: req.charging_profile_id.map(i64::from),
                    target_id: criteria.and_then(|c| c.evse_id).map(i64::from),
                    purpose: criteria
                        .and_then(|c| c.charging_profile_purpose.as_ref())
                        .map(purpose),
                    stack_level: criteria.and_then(|c| c.stack_level).map(i64::from),
                };
                with_state_mut(state, |s| {
                    let removed = s.profiles.clear(&criteria);
                    let status = if removed > 0 {
                        ClearChargingProfileStatusEnumType::Accepted
                    } else {
                        ClearChargingProfileStatusEnumType::Unknown
                    };
                    (
                        Ok(Response201::ClearChargingProfile(Box::new(
                            ClearChargingProfileResponse {
                                status,
                                status_info: None,
                                custom_data: None,
                            },
                        ))),
                        format!("{removed} charging profiles removed"),
                    )
                })
            }
            Action201::UnlockConnector(req) => with_state_mut(state, |s| {
                let context = match Some(req.evse_id as i64).filter(|&e| e != 0) {
                    Some(e) => {
                        if let Some(c) = s.connector_mut_by_evse(e) {
                            c.status = "Available".to_string();
                        }
                        format!("evse {e} unlocked")
                    }
                    None => "no evse to unlock".to_string(),
                };
                let resp = V2_0_1::default_response("UnlockConnector")
                    .expect("UnlockConnector is a known action");
                (Ok(resp), context)
            }),
            Action201::TriggerMessage(req) => with_state(state, |s| {
                let evse = req.evse.as_ref().map(|e| i64::from(e.id));
                let connector = req
                    .evse
                    .as_ref()
                    .and_then(|e| e.connector_id)
                    .map(i64::from);
                let targets = TriggeredMessage::targets::<V2_0_1>(s, evse, connector);
                let messages: Option<Vec<_>> = match req.requested_message {
                    MessageTriggerEnumType::BootNotification => {
                        Some(vec![TriggeredMessage::BootNotification])
                    }
                    MessageTriggerEnumType::Heartbeat => Some(vec![TriggeredMessage::Heartbeat]),
                    MessageTriggerEnumType::MeterValues => Some(
                        targets
                            .into_iter()
                            .map(TriggeredMessage::MeterValues)
                            .collect(),
                    ),
                    MessageTriggerEnumType::StatusNotification => Some(
                        targets
                            .into_iter()
                            .map(TriggeredMessage::StatusNotification)
                            .collect(),
                    ),
                    MessageTriggerEnumType::TransactionEvent => Some(
                        live_transactions(s, &targets)
                            .into_iter()
                            .map(|transaction_id| TriggeredMessage::TransactionEvent {
                                transaction_id,
                            })
                            .collect(),
                    ),
                    _ => None,
                };
                let (status, context) = match &messages {
                    None => (
                        TriggerMessageStatusEnumType::NotImplemented,
                        "trigger not implemented",
                    ),
                    Some(m) if m.is_empty() => {
                        (TriggerMessageStatusEnumType::Rejected, "nothing to trigger")
                    }
                    Some(_) => (TriggerMessageStatusEnumType::Accepted, "trigger accepted"),
                };
                after.extend(messages.into_iter().flatten().map(AfterAnswer::Trigger));
                (
                    Ok(Response201::TriggerMessage(Box::new(
                        TriggerMessageResponse {
                            status,
                            status_info: None,
                            custom_data: None,
                        },
                    ))),
                    context.to_string(),
                )
            }),
            other => {
                let name = V2_0_1::action_name(other);
                match V2_0_1::default_response(name) {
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
