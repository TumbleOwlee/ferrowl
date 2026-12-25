//! OCPP 2.0.1 inbound (CSMS→CS) decision logic — the fully-typed [`Inbound`] impl the generic
//! [`CsStateHandler`](crate::module::ocpp::client::handler) delegates to. It matches the typed
//! `Action201` enum, reads typed request fields, mutates the shared [`CsState`], and builds typed
//! `rust_ocpp::v2_0_1` responses; no `serde_json::Value` is touched, except that the meter samples
//! of a stop report come from the connector's `meter_value_json`. GetVariables is answered from
//! the variable store, SetVariables writes it, Reset mutates state, a TriggerMessage sends the
//! requested messages after its answer, EVSE-scoped Calls are simulated against the connector on
//! the targeted EVSE, and every other inbound Call is default-accepted (see `UNHANDLED.md`). The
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
use ferrowl_ocpp::v2_0_1::enumerations::get_variable_status::GetVariableStatusEnumType;
use ferrowl_ocpp::v2_0_1::enumerations::message_trigger::MessageTriggerEnumType;
use ferrowl_ocpp::v2_0_1::enumerations::operational_status::OperationalStatusEnumType;
use ferrowl_ocpp::v2_0_1::enumerations::reason::ReasonEnumType;
use ferrowl_ocpp::v2_0_1::enumerations::reset_status::ResetStatusEnumType;
use ferrowl_ocpp::v2_0_1::enumerations::set_variable_status::SetVariableStatusEnumType;
use ferrowl_ocpp::v2_0_1::enumerations::transaction_event::TransactionEventEnumType;
use ferrowl_ocpp::v2_0_1::enumerations::trigger_message_status::TriggerMessageStatusEnumType;
use ferrowl_ocpp::v2_0_1::enumerations::trigger_reason::TriggerReasonEnumType;
use ferrowl_ocpp::v2_0_1::messages::get_variables::GetVariablesResponse;
use ferrowl_ocpp::v2_0_1::messages::reset::ResetResponse;
use ferrowl_ocpp::v2_0_1::messages::set_charging_profile::SetChargingProfileResponse;
use ferrowl_ocpp::v2_0_1::messages::set_variables::SetVariablesResponse;
use ferrowl_ocpp::v2_0_1::messages::transaction_event::TransactionEventRequest;
use ferrowl_ocpp::v2_0_1::messages::trigger_message::TriggerMessageResponse;
use ferrowl_ocpp::{Action201, CallError, CallErrorCode, Response201, V2_0_1, Version};

use crate::module::ocpp::client::backend::{AfterAnswer, OcppSender, StopReport, rfc3339_now};
use crate::module::ocpp::client::config::ConfigKey;
use crate::module::ocpp::client::handler::Inbound;
use crate::module::ocpp::client::trigger::TriggeredMessage;
use crate::module::ocpp::client::v2_0_1::state::{ChargingState, ConnectorState, CsState};
use crate::module::ocpp::client::v2_common::{clear_limit_by_purpose, live_transactions};
use crate::module::ocpp::lock::{with_state, with_state_mut};
use crate::module::ocpp::scope::Scope;

/// The wire name of a charging-profile purpose, for the log context string.
fn purpose_str(p: &ChargingProfilePurposeEnumType) -> &'static str {
    match p {
        ChargingProfilePurposeEnumType::TxDefaultProfile => "TxDefaultProfile",
        ChargingProfilePurposeEnumType::ChargingStationMaxProfile => "ChargingStationMaxProfile",
        ChargingProfilePurposeEnumType::ChargingStationExternalConstraints => {
            "ChargingStationExternalConstraints"
        }
        ChargingProfilePurposeEnumType::TxProfile => "TxProfile",
    }
}

/// Ends the connector's transaction, if any, and builds its stop report from the meter reading
/// before that.
fn stop_report(
    c: &mut ConnectorState,
    trigger_reason: TriggerReasonEnumType,
    stopped_reason: ReasonEnumType,
) -> Option<StopReport<V2_0_1>> {
    c.transaction_id.as_ref()?;
    let seq_no = c.next_seq();
    let meter_value = serde_json::from_value(c.meter_value_json()).ok();
    let transaction_id = c.end_tx()?;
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
                for c in s
                    .connectors
                    .iter_mut()
                    .filter(|c| evse.is_none_or(|e| c.evse_id == e))
                {
                    after.extend(
                        stop_report(
                            c,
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
            Action201::SetChargingProfile(req) => {
                let profile = &req.charging_profile;
                let purpose = &profile.charging_profile_purpose;
                let stack = profile.stack_level as i64;
                let evse = req.evse_id as i64;
                with_state_mut(state, |s| {
                    // Reject profiles whose stack level exceeds ChargeProfileMaxStackLevel (when
                    // that key is configured with a numeric value); otherwise accept (no ceiling).
                    let max_stack = s
                        .config
                        .iter()
                        .find(|c| c.key == "ChargeProfileMaxStackLevel")
                        .and_then(|c| c.value.parse::<i64>().ok());
                    if let Some(max) = max_stack
                        && stack > max
                    {
                        let resp =
                            Response201::SetChargingProfile(Box::new(SetChargingProfileResponse {
                                status: ChargingProfileStatusEnumType::Rejected,
                                status_info: None,
                                custom_data: None,
                            }));
                        (
                            Ok(resp),
                            format!("rejected: stackLevel {stack} > max {max}"),
                        )
                    } else {
                        // Apply the limit to the connector on the targeted EVSE (fall back to the
                        // first), routed by charging-profile purpose into the matching field.
                        let period = profile
                            .charging_schedule
                            .first()
                            .and_then(|sc| sc.charging_schedule_period.first().map(|p| (sc, p)));
                        let context = if let Some((schedule, period)) = period {
                            let limit: f64 = period.limit.to_string().parse().unwrap_or(0.0);
                            let unit = match &schedule.charging_rate_unit {
                                ChargingRateUnitEnumType::A => "A",
                                ChargingRateUnitEnumType::W => "W",
                            }
                            .to_string();
                            let idx = s
                                .connectors
                                .iter()
                                .position(|c| c.evse_id == evse)
                                .or((!s.connectors.is_empty()).then_some(0));
                            if let Some(i) = idx {
                                let c = &mut s.connectors[i];
                                match purpose {
                                    ChargingProfilePurposeEnumType::TxDefaultProfile => {
                                        c.default_limit = Some(limit);
                                        c.default_limit_unit.clone_from(&unit);
                                    }
                                    ChargingProfilePurposeEnumType::ChargingStationMaxProfile => {
                                        c.max_limit = Some(limit);
                                        c.max_limit_unit.clone_from(&unit);
                                    }
                                    ChargingProfilePurposeEnumType::ChargingStationExternalConstraints => {
                                        c.external_limit = Some(limit);
                                        c.external_limit_unit.clone_from(&unit);
                                    }
                                    ChargingProfilePurposeEnumType::TxProfile => {
                                        c.limit = Some(limit);
                                        c.limit_unit.clone_from(&unit);
                                    }
                                }
                            }
                            format!("{} limit {limit} {unit}", purpose_str(purpose))
                        } else {
                            "no limit in profile".to_string()
                        };
                        let resp = V2_0_1::default_response("SetChargingProfile")
                            .expect("SetChargingProfile is a known action");
                        (Ok(resp), context)
                    }
                })
            }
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
                    let context = match s
                        .connectors
                        .iter_mut()
                        .find(|c| c.transaction_id.as_deref() == Some(tx.as_str()))
                    {
                        Some(c) => {
                            after.extend(
                                stop_report(
                                    c,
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
                let purpose = criteria
                    .and_then(|c| c.charging_profile_purpose.as_ref())
                    .map(|p| purpose_str(p).to_string());
                let evse = criteria.and_then(|c| c.evse_id).filter(|&e| e != 0);
                with_state_mut(state, |s| {
                    // evseId lives in the criteria; absent (or 0) clears every connector. The
                    // purpose criterion (when given) selects which per-purpose limit is erased;
                    // absent clears all.
                    match evse {
                        Some(e) => {
                            if let Some(c) = s.connector_mut_by_evse(e as i64) {
                                clear_limit_by_purpose(c, purpose.as_deref());
                            }
                        }
                        None => {
                            for c in &mut s.connectors {
                                clear_limit_by_purpose(c, purpose.as_deref());
                            }
                        }
                    }
                    let resp = V2_0_1::default_response("ClearChargingProfile")
                        .expect("ClearChargingProfile is a known action");
                    (Ok(resp), "charging profile cleared".to_string())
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
