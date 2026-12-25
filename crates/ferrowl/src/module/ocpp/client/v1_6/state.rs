//! OCPP 1.6 charging-station state, split by level. [`CsState`] holds the charging-station-wide
//! data (boot identity, the configuration-key store answering GetConfiguration / mutated by
//! ChangeConfiguration, the latest CSMS reservation, the registration, the accepted charging
//! profiles) plus a list of
//! [`ConnectorState`]s — one per connector multiplexed over the single websocket. Each connector
//! carries its own metering (fed into MeterValues), status and transaction. Shared (behind a
//! `parking_lot::RwLock`) between the view, the inbound handler, and the Lua sim.

use crate::module::ocpp::client::backend::rfc3339_now;
use crate::module::ocpp::client::charging::{ConnectorLimits, Limit, ProfileStore};
pub use crate::module::ocpp::client::config::ConfigKey;
use crate::module::ocpp::client::registration::Registration;

/// One connector's live state (metering, status, transaction) for OCPP 1.6.
pub struct ConnectorState {
    pub connector_id: i64,
    pub phases: String,
    pub voltage: f64,
    pub current: [f64; 3],
    pub power: f64,
    pub frequency: f64,
    pub total_energy: f64,
    pub session_energy: f64,
    pub soc: f64,
    pub temperature: f64,
    pub status: String,
    pub rfid: String,
    pub transaction_id: Option<i64>,
    /// idTag of the latest accepted ReserveNow targeting this connector, cleared on a matching
    /// CancelReservation. A `connectorId` of 0 reserves the charge point itself (CS-level).
    pub reserved_rfid: Option<String>,
    /// reservationId of that reservation, used to match the CancelReservation that clears it.
    pub reservation_id: Option<i64>,
}

impl ConnectorState {
    /// A fresh connector with the given id and sensible simulation defaults.
    pub fn new(connector_id: i64) -> Self {
        Self {
            connector_id,
            phases: "L1,L2,L3".to_string(),
            voltage: 230.0,
            current: [0.0; 3],
            power: 0.0,
            frequency: 50.0,
            total_energy: 0.0,
            session_energy: 0.0,
            soc: 0.0,
            temperature: 25.0,
            status: "Available".to_string(),
            rfid: "DEADBEEF".to_string(),
            transaction_id: None,
            reserved_rfid: None,
            reservation_id: None,
        }
    }
}

/// OCPP 1.6 charging-station (CS-level) state plus its connectors.
pub struct CsState {
    pub model: String,
    pub vendor: String,
    pub firmware_version: String,
    pub serial_number: String,
    /// SIM ICCID (OC-R-104). Empty = unset; omitted from `BootNotification` when empty.
    pub iccid: String,
    /// SIM IMSI (OC-R-104). Empty = unset; omitted from `BootNotification` when empty.
    pub imsi: String,
    /// Installed meter's serial number (OC-R-104). Empty = unset; omitted from
    /// `BootNotification` when empty.
    pub meter_serial_number: String,
    /// Installed meter's type/model (OC-R-104). Empty = unset; omitted from `BootNotification`
    /// when empty.
    pub meter_type: String,
    /// idTag of the latest accepted charge-point-wide ReserveNow (`connectorId` 0), cleared on a
    /// matching CancelReservation. Per-connector reservations live on [`ConnectorState`].
    pub reserved_rfid: Option<String>,
    /// reservationId of that CS-level reservation, used to match its CancelReservation.
    pub reservation_id: Option<i64>,
    pub config: Vec<ConfigKey>,
    pub registration: Registration,
    /// The accepted charging profiles, for all connectors.
    pub profiles: ProfileStore,
    /// Connectors multiplexed over the single websocket. Always at least one.
    pub connectors: Vec<ConnectorState>,
}

impl Default for CsState {
    fn default() -> Self {
        let cfg = |key: &str, value: &str, readonly: bool| ConfigKey {
            key: key.to_string(),
            value: value.to_string(),
            readonly,
        };
        Self {
            model: "Ferrowl-EVSE".to_string(),
            vendor: "Ferrowl".to_string(),
            firmware_version: "1.0.0".to_string(),
            serial_number: "FERROWL-0001".to_string(),
            iccid: String::new(),
            imsi: String::new(),
            meter_serial_number: String::new(),
            meter_type: String::new(),
            reserved_rfid: None,
            reservation_id: None,
            registration: Registration::default(),
            profiles: ProfileStore::default(),
            // Common OCPP 1.6 standard configuration keys (§9.1) with sensible defaults and
            // spec-accurate read-only flags.
            config: vec![
                cfg("AuthorizeRemoteTxRequests", "true", false),
                cfg("ClockAlignedDataInterval", "0", false),
                cfg("ConnectionTimeOut", "60", false),
                cfg("ConnectorPhaseRotation", "NotApplicable", false),
                cfg("GetConfigurationMaxKeys", "100", true),
                cfg("HeartbeatInterval", "300", false),
                cfg("LocalAuthorizeOffline", "true", false),
                cfg("LocalPreAuthorize", "false", false),
                cfg(
                    "MeterValuesAlignedData",
                    "Energy.Active.Import.Register",
                    false,
                ),
                cfg(
                    "MeterValuesSampledData",
                    "Energy.Active.Import.Register",
                    false,
                ),
                cfg("MeterValueSampleInterval", "60", false),
                cfg("NumberOfConnectors", "1", true),
                cfg("ResetRetries", "1", false),
                cfg("StopTransactionOnEVSideDisconnect", "true", false),
                cfg("StopTransactionOnInvalidId", "true", false),
                cfg("StopTxnAlignedData", "", false),
                cfg("StopTxnSampledData", "", false),
                cfg("SupportedFeatureProfiles", "Core,SmartCharging", true),
                cfg("TransactionMessageAttempts", "3", false),
                cfg("TransactionMessageRetryInterval", "60", false),
                cfg("UnlockConnectorOnEVSideDisconnect", "true", false),
                cfg("WebSocketPingInterval", "60", false),
                cfg("LocalAuthListEnabled", "true", false),
                cfg("LocalAuthListMaxLength", "100", true),
                cfg("SendLocalListMaxLength", "100", true),
                // SmartCharging profile.
                cfg("ChargeProfileMaxStackLevel", "10", false),
                cfg(
                    "ChargingScheduleAllowedChargingRateUnit",
                    "Current,Power",
                    true,
                ),
                cfg("ChargingScheduleMaxPeriods", "10", true),
                cfg("MaxChargingProfilesInstalled", "10", true),
            ],
            connectors: vec![ConnectorState::new(1)],
        }
    }
}

/// A row in a state table (rendered by the generic client view).
#[derive(Clone, Debug)]
pub struct NvRow {
    pub name: String,
    pub unit: String,
    pub value: String,
}

impl CsState {
    /// Find a connector by its id.
    pub fn connector(&self, id: i64) -> Option<&ConnectorState> {
        self.connectors.iter().find(|c| c.connector_id == id)
    }

    /// Find a connector by its id (mutable).
    pub fn connector_mut(&mut self, id: i64) -> Option<&mut ConnectorState> {
        self.connectors.iter_mut().find(|c| c.connector_id == id)
    }

    /// Add a connector with `id` if absent; returns whether it was added.
    pub fn add_connector(&mut self, id: i64) -> bool {
        if self.connectors.iter().any(|c| c.connector_id == id) {
            return false;
        }
        self.connectors.push(ConnectorState::new(id));
        self.connectors.sort_by_key(|c| c.connector_id);
        true
    }

    /// The limits the stored charging profiles give a connector at `now_ms`.
    pub fn limits(&self, connector: &ConnectorState, now_ms: i64) -> ConnectorLimits {
        self.profiles.limits(
            connector.connector_id,
            now_ms,
            connector.voltage,
            connector.phase_count(),
        )
    }

    /// Reads one field of a connector, the limits at the current time included.
    pub fn conn_field(
        &self,
        connector: &ConnectorState,
        name: &str,
    ) -> Option<ferrowl_lua::module::ValueType> {
        let now_ms = crate::time::now_unix_ms() as i64;
        connector.get_field(name, &self.limits(connector, now_ms))
    }

    /// Connector ID and transaction ID of each running transaction, in connector order.
    pub fn running_transactions(&self) -> Vec<(i64, String)> {
        self.connectors
            .iter()
            .filter_map(|c| Some((c.connector_id, c.transaction_id?.to_string())))
            .collect()
    }

    /// Rows for the CS-level state table (boot identity, the latest reservation and the
    /// registration status).
    pub fn cs_rows(&self) -> Vec<NvRow> {
        let nv = |name: &str, value: String| NvRow {
            name: name.to_string(),
            unit: String::new(),
            value,
        };
        vec![
            nv("Model", self.model.clone()),
            nv("Vendor", self.vendor.clone()),
            nv("Firmware Version", self.firmware_version.clone()),
            nv("Serial Number", self.serial_number.clone()),
            nv(
                "Reserved RFID",
                self.reserved_rfid
                    .clone()
                    .unwrap_or_else(|| "—".to_string()),
            ),
            nv(
                "Reservation ID",
                self.reservation_id
                    .map_or_else(|| "—".to_string(), |id| id.to_string()),
            ),
            nv("Registration Status", self.registration.label().to_string()),
            nv("ICCID", self.iccid.clone()),
            nv("IMSI", self.imsi.clone()),
            nv("Meter Serial Number", self.meter_serial_number.clone()),
            nv("Meter Type", self.meter_type.clone()),
        ]
    }

    /// Read a CS-level field by name, for the bare `C_OCPP:Get(name)` Lua binding.
    pub fn cs_get_field(&self, name: &str) -> Option<ferrowl_lua::module::ValueType> {
        use ferrowl_lua::module::ValueType as Vt;
        Some(match name {
            "Model" => Vt::String(self.model.clone()),
            "Vendor" => Vt::String(self.vendor.clone()),
            "Firmware Version" => Vt::String(self.firmware_version.clone()),
            "Serial Number" => Vt::String(self.serial_number.clone()),
            "ICCID" => Vt::String(self.iccid.clone()),
            "IMSI" => Vt::String(self.imsi.clone()),
            "Meter Serial Number" => Vt::String(self.meter_serial_number.clone()),
            "Meter Type" => Vt::String(self.meter_type.clone()),
            "Reserved RFID" => Vt::String(self.reserved_rfid.clone().unwrap_or_default()),
            "Reservation ID" => match self.reservation_id {
                Some(id) => Vt::Int(id as i128),
                None => Vt::Nil,
            },
            "Registration Status" => Vt::String(self.registration.label().to_string()),
            _ => return None,
        })
    }

    /// Write a CS-level field by name, for the bare `C_OCPP:Set(name, value)` Lua binding.
    pub fn cs_set_field(&mut self, name: &str, value: ferrowl_lua::module::ValueType) -> bool {
        use ferrowl_lua::module::ValueType as Vt;
        match (name, value) {
            ("Model", Vt::String(s)) => self.model = s,
            ("Vendor", Vt::String(s)) => self.vendor = s,
            ("Firmware Version", Vt::String(s)) => self.firmware_version = s,
            ("Serial Number", Vt::String(s)) => self.serial_number = s,
            ("ICCID", Vt::String(s)) => self.iccid = s,
            ("IMSI", Vt::String(s)) => self.imsi = s,
            ("Meter Serial Number", Vt::String(s)) => self.meter_serial_number = s,
            ("Meter Type", Vt::String(s)) => self.meter_type = s,
            _ => return false,
        }
        true
    }
}

impl ConnectorState {
    /// How many of the three phases `Used Phases` names.
    fn phase_count(&self) -> usize {
        ["L1", "L2", "L3"]
            .iter()
            .filter(|phase| self.phases.split(',').any(|p| p.trim() == **phase))
            .count()
    }

    /// Rows for a connector's state table (metering + connector status/transaction).
    pub fn rows(&self, limits: &ConnectorLimits) -> Vec<NvRow> {
        let nv = |name: &str, unit: &str, value: String| NvRow {
            name: name.to_string(),
            unit: unit.to_string(),
            value,
        };
        vec![
            nv("Connector ID", "", self.connector_id.to_string()),
            nv("Used Phases", "", self.phases.clone()),
            nv("Voltage", "V", format!("{:.1}", self.voltage)),
            nv("Current L1", "A", format!("{:.1}", self.current[0])),
            nv("Current L2", "A", format!("{:.1}", self.current[1])),
            nv("Current L3", "A", format!("{:.1}", self.current[2])),
            nv("Power", "W", format!("{:.1}", self.power)),
            nv("Frequency", "Hz", format!("{:.1}", self.frequency)),
            nv("Total Energy", "kWh", format!("{:.2}", self.total_energy)),
            nv(
                "Session Energy",
                "kWh",
                format!("{:.2}", self.session_energy),
            ),
            nv("State of Charge", "%", format!("{:.1}", self.soc)),
            nv("Temperature", "°C", format!("{:.1}", self.temperature)),
            nv("Status", "", self.status.clone()),
            nv("RFID", "", self.rfid.clone()),
            limit_row("Charge Limit", limits.tx.as_ref()),
            limit_row("Default Charge Limit", limits.default.as_ref()),
            limit_row("Max Charge Limit", limits.max.as_ref()),
            limit_row("Effective Charge Limit", limits.effective.as_ref()),
            nv(
                "Reserved RFID",
                "",
                self.reserved_rfid
                    .clone()
                    .unwrap_or_else(|| "—".to_string()),
            ),
            nv(
                "Reservation ID",
                "",
                self.reservation_id
                    .map_or_else(|| "—".to_string(), |id| id.to_string()),
            ),
        ]
    }

    /// Read a connector field by name, for `C_OCPP:Connector(id):Get(name)`.
    pub fn get_field(
        &self,
        name: &str,
        limits: &ConnectorLimits,
    ) -> Option<ferrowl_lua::module::ValueType> {
        use ferrowl_lua::module::ValueType as Vt;
        let limit = |l: &Option<Limit>| l.as_ref().map_or(Vt::Nil, |l| Vt::Float(l.value));
        Some(match name {
            "Connector ID" => Vt::Int(self.connector_id as i128),
            "Used Phases" => Vt::String(self.phases.clone()),
            "Voltage" => Vt::Float(self.voltage),
            "Current L1" => Vt::Float(self.current[0]),
            "Current L2" => Vt::Float(self.current[1]),
            "Current L3" => Vt::Float(self.current[2]),
            "Power" => Vt::Float(self.power),
            "Frequency" => Vt::Float(self.frequency),
            "Total Energy" => Vt::Float(self.total_energy),
            "Session Energy" => Vt::Float(self.session_energy),
            "State of Charge" => Vt::Float(self.soc),
            "Temperature" => Vt::Float(self.temperature),
            "Status" => Vt::String(self.status.clone()),
            "RFID" => Vt::String(self.rfid.clone()),
            "Charge Limit" => limit(&limits.tx),
            "Default Charge Limit" => limit(&limits.default),
            "Max Charge Limit" => limit(&limits.max),
            "Effective Charge Limit" => limit(&limits.effective),
            "Reserved RFID" => Vt::String(self.reserved_rfid.clone().unwrap_or_default()),
            "Reservation ID" => match self.reservation_id {
                Some(id) => Vt::Int(id as i128),
                None => Vt::Nil,
            },
            _ => return None,
        })
    }

    /// Write a connector field by name, for `C_OCPP:Connector(id):Set(name, value)`. Numeric
    /// fields accept an int or float; string fields accept a string.
    pub fn set_field(&mut self, name: &str, value: ferrowl_lua::module::ValueType) -> bool {
        use ferrowl_lua::module::ValueType as Vt;
        let num = |v: &Vt| match v {
            Vt::Int(i) => Some(*i as f64),
            Vt::Float(f) => Some(*f),
            _ => None,
        };
        match (name, &value) {
            ("Connector ID", _) => match num(&value) {
                Some(n) => self.connector_id = n as i64,
                None => return false,
            },
            ("Voltage", _) => match num(&value) {
                Some(n) => self.voltage = n,
                None => return false,
            },
            ("Current L1", _) => match num(&value) {
                Some(n) => self.current[0] = n,
                None => return false,
            },
            ("Current L2", _) => match num(&value) {
                Some(n) => self.current[1] = n,
                None => return false,
            },
            ("Current L3", _) => match num(&value) {
                Some(n) => self.current[2] = n,
                None => return false,
            },
            ("Power", _) => match num(&value) {
                Some(n) => self.power = n,
                None => return false,
            },
            ("Frequency", _) => match num(&value) {
                Some(n) => self.frequency = n,
                None => return false,
            },
            ("State of Charge", _) => match num(&value) {
                Some(n) => self.soc = n,
                None => return false,
            },
            ("Temperature", _) => match num(&value) {
                Some(n) => self.temperature = n,
                None => return false,
            },
            ("Total Energy", _) => match num(&value) {
                Some(n) => self.total_energy = n,
                None => return false,
            },
            ("Session Energy", _) => match num(&value) {
                Some(n) => self.session_energy = n,
                None => return false,
            },
            ("Used Phases", Vt::String(s)) => self.phases.clone_from(s),
            ("Status", Vt::String(s)) => self.status.clone_from(s),
            ("RFID", Vt::String(s)) => self.rfid.clone_from(s),
            _ => return false,
        }
        true
    }

    /// Clears `transaction_id`, removes that transaction's `TxProfile` profiles and sets
    /// `status` to `Available`.
    pub fn end_tx(&mut self, profiles: &mut ProfileStore) -> Option<i64> {
        let id = self.transaction_id.take();
        if let Some(id) = id {
            profiles.remove_tx(&id.to_string());
        }
        self.status = "Available".to_string();
        id
    }

    /// Energy meter reading in Wh (StartTransaction/StopTransaction units).
    pub fn meter_wh(&self) -> i64 {
        (self.total_energy * 1000.0) as i64
    }

    /// An OCPP `meterValue` array reflecting this connector's state, for MeterValues.
    pub fn meter_value_json(&self) -> serde_json::Value {
        let mut sampled = Vec::new();
        for (i, phase) in ["L1", "L2", "L3"].iter().enumerate() {
            if self.phases.split(',').any(|p| p.trim() == *phase) {
                sampled.push(serde_json::json!({
                    "value": format!("{:.1}", self.current[i]),
                    "measurand": "Current.Import",
                    "phase": phase,
                    "unit": "A",
                }));
            }
        }
        sampled.push(serde_json::json!({
            "value": format!("{:.1}", self.voltage),
            "measurand": "Voltage",
            "unit": "V",
        }));
        sampled.push(serde_json::json!({
            "value": format!("{:.1}", self.power),
            "measurand": "Power.Active.Import",
            "unit": "W",
        }));
        sampled.push(serde_json::json!({
            "value": self.meter_wh().to_string(),
            "measurand": "Energy.Active.Import.Register",
            "unit": "Wh",
        }));
        // OCPP 1.6 has no UnitOfMeasure for frequency (Hertz is implied), so the unit is omitted.
        sampled.push(serde_json::json!({
            "value": format!("{:.1}", self.frequency),
            "measurand": "Frequency",
        }));
        sampled.push(serde_json::json!({
            "value": format!("{:.1}", self.temperature),
            "measurand": "Temperature",
            "unit": "Celsius",
        }));
        sampled.push(serde_json::json!({
            "value": format!("{:.1}", self.soc),
            "measurand": "SoC",
            "unit": "Percent",
        }));
        serde_json::json!([{ "timestamp": rfc3339_now(), "sampledValue": sampled }])
    }
}

fn limit_row(name: &str, limit: Option<&Limit>) -> NvRow {
    NvRow {
        name: name.to_string(),
        unit: limit.map_or("A", Limit::unit_str).to_string(),
        value: limit.map_or_else(|| "—".to_string(), |l| format!("{:.1}", l.value)),
    }
}

#[cfg(test)]
mod tests {
    use super::{ConnectorState, CsState};
    use crate::module::ocpp::client::charging::{
        Assignment, ChargingProfile, ConnectorLimits, Limit, ProfileStore,
    };
    use ferrowl_lua::module::ValueType as Vt;
    use ferrowl_ocpp::v2_1::enumerations::charging_profile_purpose::ChargingProfilePurposeEnumType as Purpose;
    use ferrowl_ocpp::v2_1::enumerations::charging_rate_unit::ChargingRateUnitEnumType as Unit;

    fn a(value: f64) -> Limit {
        Limit {
            value,
            unit: Unit::A,
        }
    }

    fn w(value: f64) -> Limit {
        Limit {
            value,
            unit: Unit::W,
        }
    }

    /// Install a profile that is valid from time 0 on.
    fn install(s: &mut CsState, id: i64, assignment: Assignment, limit: Limit) {
        s.profiles.install(ChargingProfile {
            id,
            assignment,
            stack_level: 0,
            start_ms: 0,
            duration_s: None,
            valid_from_ms: None,
            valid_to_ms: None,
            limit,
        });
    }

    fn general(purpose: Purpose) -> Assignment {
        Assignment::General { purpose, id: 1 }
    }

    fn row(s: &CsState, name: &str) -> (String, String) {
        let c = s.connector(1).unwrap();
        let row = c
            .rows(&s.limits(c, 1))
            .into_iter()
            .find(|r| r.name == name)
            .unwrap_or_else(|| panic!("no row {name}"));
        (row.value, row.unit)
    }

    fn effective(s: &CsState) -> Option<Vt> {
        s.conn_field(s.connector(1).unwrap(), "Effective Charge Limit")
    }

    #[test]
    /// OC-R-258 — the row and the field show the lowest limit with its unit, without a running
    /// transaction, and are empty when there is none.
    fn ut_effective_limit_row_and_field() {
        let mut s = CsState::default();
        assert_eq!(row(&s, "Effective Charge Limit"), ("—".into(), "A".into()));
        assert!(matches!(effective(&s), Some(Vt::Nil)));

        install(&mut s, 1, general(Purpose::TxDefaultProfile), a(16.0));
        install(
            &mut s,
            2,
            general(Purpose::ChargingStationMaxProfile),
            a(10.0),
        );
        assert_eq!(
            row(&s, "Effective Charge Limit"),
            ("10.0".into(), "A".into())
        );
        assert!(matches!(effective(&s), Some(Vt::Float(v)) if v == 10.0));

        install(
            &mut s,
            2,
            general(Purpose::ChargingStationMaxProfile),
            w(7000.0),
        );
        assert_eq!(
            row(&s, "Effective Charge Limit"),
            ("7000.0".into(), "W".into())
        );
    }

    #[test]
    /// OC-R-267 — the conversion counts the phases `Used Phases` names.
    fn ut_limits_count_the_used_phases() {
        let mut s = CsState::default();
        install(&mut s, 1, general(Purpose::TxDefaultProfile), a(10.0));
        install(
            &mut s,
            2,
            general(Purpose::ChargingStationMaxProfile),
            w(3000.0),
        );
        for (phases, want) in [("L1", a(10.0)), ("L1,L2,L3", w(3000.0))] {
            s.connectors[0].phases = phases.to_string();
            assert_eq!(
                s.limits(&s.connectors[0], 1).effective,
                Some(want),
                "{phases}"
            );
        }
    }

    #[test]
    /// OC-E-138 — a changed `Connector ID` leaves the profiles on the old ID.
    fn ut_profiles_keep_the_old_connector_id() {
        let mut s = CsState::default();
        install(&mut s, 1, general(Purpose::TxDefaultProfile), a(16.0));
        assert_eq!(s.limits(&s.connectors[0], 1).default, Some(a(16.0)));
        assert!(s.connectors[0].set_field("Connector ID", Vt::Int(2)));
        assert_eq!(s.limits(&s.connectors[0], 1), ConnectorLimits::default());
        assert!(s.connectors[0].set_field("Connector ID", Vt::Int(1)));
        assert_eq!(s.limits(&s.connectors[0], 1).default, Some(a(16.0)));
    }

    #[test]
    /// OC-R-061 — the CS builds a MeterValues request from a connector's live transaction state that decodes as valid.
    fn ut_meter_values_payload_decodes() {
        use ferrowl_ocpp::{V1_6, Version};
        // The full measurand/unit set (incl. Frequency/Temperature/SoC) must decode as a typed
        // OCPP 1.6 MeterValues request — guards against invalid UnitOfMeasure/Measurand variants.
        let c = ConnectorState::new(1);
        let payload = serde_json::json!({
            "connectorId": c.connector_id,
            "meterValue": c.meter_value_json(),
        });
        assert!(V1_6::decode_call("MeterValues", payload).is_ok());
    }

    #[test]
    /// OC-R-058 — each connector carries its own metering/status/transaction/limit/tag/reservation fields.
    fn ut_connector_get_set_field_roundtrip() {
        let mut c = ConnectorState::new(1);
        // Numeric set accepts int or float; string fields accept strings.
        assert!(c.set_field("Power", Vt::Float(11000.0)));
        assert!(c.set_field("Current L2", Vt::Int(16)));
        assert!(c.set_field("Status", Vt::String("Charging".into())));
        let get = |name| c.get_field(name, &ConnectorLimits::default());
        assert!(matches!(get("Power"), Some(Vt::Float(v)) if v == 11000.0));
        assert!(matches!(get("Current L1"), Some(Vt::Float(_))));
        assert!(matches!(get("Current L2"), Some(Vt::Float(v)) if v == 16.0));
        assert!(matches!(get("Status"), Some(Vt::String(ref v)) if v == "Charging"));
        assert!(!c.set_field("Nope", Vt::Int(1)));
        assert!(!c.set_field("Power", Vt::String("x".into())));
    }

    #[test]
    /// OC-R-057 — the CS maintains charge-point-wide state plus a list of connector states.
    fn ut_cs_level_field_roundtrip_and_connectors() {
        let mut s = CsState::default();
        assert!(s.cs_set_field("Model", Vt::String("M".into())));
        assert!(matches!(s.cs_get_field("Model"), Some(Vt::String(ref v)) if v == "M"));
        // OC-R-104 — the four 1.6-only meter/modem identity fields roundtrip the same way.
        assert!(s.cs_set_field("ICCID", Vt::String("8912".into())));
        assert!(s.cs_set_field("IMSI", Vt::String("2901".into())));
        assert!(s.cs_set_field("Meter Serial Number", Vt::String("MTR-1".into())));
        assert!(s.cs_set_field("Meter Type", Vt::String("MT-X".into())));
        assert!(matches!(s.cs_get_field("ICCID"), Some(Vt::String(ref v)) if v == "8912"));
        assert!(matches!(s.cs_get_field("IMSI"), Some(Vt::String(ref v)) if v == "2901"));
        assert!(
            matches!(s.cs_get_field("Meter Serial Number"), Some(Vt::String(ref v)) if v == "MTR-1")
        );
        assert!(matches!(s.cs_get_field("Meter Type"), Some(Vt::String(ref v)) if v == "MT-X"));
        // Connector fields are not CS-level; they live on ConnectorState.
        assert!(s.cs_get_field("Power").is_none());
        // One default connector; adding is idempotent by id.
        assert_eq!(s.connectors.len(), 1);
        assert!(s.add_connector(2));
        assert!(!s.add_connector(2));
        assert_eq!(s.connectors.len(), 2);
        assert!(s.connector(2).is_some());
        assert!(s.connector(9).is_none());
    }

    #[test]
    /// SC-R-085 — every label the CS and connector state tables show resolves through get.
    fn ut_every_view_label_resolves_through_get() {
        let mut s = CsState::default();
        for row in s.cs_rows() {
            assert!(s.cs_get_field(&row.name).is_some(), "CS label {}", row.name);
        }
        install(&mut s, 1, general(Purpose::TxDefaultProfile), a(1.0));
        let c = s.connector(1).unwrap();
        let limits = s.limits(c, 1);
        for row in c.rows(&limits) {
            assert!(
                c.get_field(&row.name, &limits).is_some(),
                "connector label {}",
                row.name
            );
        }
    }

    #[test]
    /// SC-E-046 — the former compact field names are unknown: get is `None`, set is `false`.
    fn ut_former_field_names_are_unknown() {
        let mut s = CsState::default();
        for name in [
            "FirmwareVersion",
            "SessionEnergy",
            "Current",
            "Soc",
            "ConnectorId",
        ] {
            assert!(s.cs_get_field(name).is_none(), "cs get {name}");
            assert!(!s.cs_set_field(name, Vt::Int(1)), "cs set {name}");
            let c = s.connector_mut(1).unwrap();
            let got = c.get_field(name, &ConnectorLimits::default());
            assert!(got.is_none(), "conn get {name}");
            assert!(!c.set_field(name, Vt::Int(1)), "conn set {name}");
        }
    }

    #[test]
    /// SC-E-047 — label matching is exact: case and surrounding whitespace matter.
    fn ut_view_label_match_is_case_sensitive() {
        let s = CsState::default();
        let c = s.connector(1).unwrap();
        let get = |name| c.get_field(name, &ConnectorLimits::default());
        assert!(get("Session Energy").is_some());
        for name in [
            "session energy",
            "Session energy",
            "SessionEnergy ",
            "Session Energy ",
        ] {
            assert!(get(name).is_none(), "{name}");
        }
    }

    #[test]
    /// OC-R-072 — ending a transaction removes its `TxProfile` profiles and keeps the default and
    /// maximum limits and the meter readings.
    fn ut_end_tx_clears_transaction_and_tx_limit() {
        let mut s = CsState::default();
        let tx = Assignment::Tx {
            id: 1,
            transaction: "42".into(),
        };
        install(&mut s, 1, tx, a(16.0));
        install(&mut s, 2, general(Purpose::TxDefaultProfile), a(10.0));
        install(
            &mut s,
            3,
            general(Purpose::ChargingStationMaxProfile),
            a(32.0),
        );
        let mut profiles = ProfileStore::default();
        std::mem::swap(&mut profiles, &mut s.profiles);
        let c = &mut s.connectors[0];
        c.transaction_id = Some(42);
        c.status = "Charging".to_string();
        c.total_energy = 12.5;
        c.session_energy = 1.5;

        assert_eq!(c.end_tx(&mut profiles), Some(42));
        assert_eq!(c.transaction_id, None);
        assert_eq!(c.status, "Available");
        assert_eq!(c.total_energy, 12.5);
        assert_eq!(c.session_energy, 1.5);
        assert_eq!(c.end_tx(&mut profiles), None);
        let limits = profiles.limits(1, 1, 230.0, 3);
        assert_eq!(limits.tx, None);
        assert_eq!(limits.default, Some(a(10.0)));
        assert_eq!(limits.max, Some(a(32.0)));
    }
}
