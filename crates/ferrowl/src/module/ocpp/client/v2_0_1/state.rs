//! OCPP 2.0.1 charging-station state, split by level. [`CsState`] holds the CS-wide data (boot
//! identity, the variable store answering GetVariables / mutated by SetVariables, the latest CSMS
//! reservation, the registration, the accepted charging profiles) plus a list of
//! [`ConnectorState`]s. Each connector carries
//! its EVSE id, 2.0.1 status enum, charging state, metering, and a locally-minted string transaction (with a seq
//! counter). Shared (behind `parking_lot::RwLock`) between view, inbound handler, and Lua sim.

use crate::module::ocpp::client::backend::rfc3339_now;
use crate::module::ocpp::client::charging::{ConnectorLimits, Limit, ProfileStore};
pub use crate::module::ocpp::client::config::ConfigKey;
use crate::module::ocpp::client::registration::Registration;

/// The OCPP 2.x `ChargingStateEnumType`, held per connector and reported in every client-built
/// `TransactionEvent`. Shared by 2.0.1 and 2.1.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChargingState {
    Charging,
    EVConnected,
    SuspendedEV,
    SuspendedEVSE,
    Idle,
}

impl ChargingState {
    /// The OCPP wire name.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Charging => "Charging",
            Self::EVConnected => "EVConnected",
            Self::SuspendedEV => "SuspendedEV",
            Self::SuspendedEVSE => "SuspendedEVSE",
            Self::Idle => "Idle",
        }
    }

    /// Exact, case-sensitive match of the five OCPP names.
    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "Charging" => Self::Charging,
            "EVConnected" => Self::EVConnected,
            "SuspendedEV" => Self::SuspendedEV,
            "SuspendedEVSE" => Self::SuspendedEVSE,
            "Idle" => Self::Idle,
            _ => return None,
        })
    }
}

impl From<ChargingState> for ferrowl_ocpp::v2_0_1::enumerations::ChargingStateEnumType {
    fn from(c: ChargingState) -> Self {
        match c {
            ChargingState::Charging => Self::Charging,
            ChargingState::EVConnected => Self::EVConnected,
            ChargingState::SuspendedEV => Self::SuspendedEV,
            ChargingState::SuspendedEVSE => Self::SuspendedEVSE,
            ChargingState::Idle => Self::Idle,
        }
    }
}

impl From<ChargingState> for ferrowl_ocpp::v2_1::enumerations::ChargingStateEnumType {
    fn from(c: ChargingState) -> Self {
        match c {
            ChargingState::Charging => Self::Charging,
            ChargingState::EVConnected => Self::EVConnected,
            ChargingState::SuspendedEV => Self::SuspendedEV,
            ChargingState::SuspendedEVSE => Self::SuspendedEVSE,
            ChargingState::Idle => Self::Idle,
        }
    }
}

/// One connector's live state (EVSE id, metering, status, charging state, transaction) for OCPP 2.0.1.
pub struct ConnectorState {
    pub evse_id: i64,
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
    pub charging_state: ChargingState,
    pub rfid: String,
    pub transaction_id: Option<String>,
    /// Set once the CSMS has acknowledged the `TransactionEvent(Started)`. Auto-MeterValues only
    /// transmit while this is true, so a failed start never leaks meter readings.
    pub tx_confirmed: bool,
    pub seq_no: i32,
    tx_counter: u64,
    /// idToken of the latest accepted ReserveNow targeting this EVSE, cleared on a matching
    /// CancelReservation. An evseId-less ReserveNow reserves the station itself (CS-level).
    pub reserved_rfid: Option<String>,
    /// The ReserveNow `id` of that reservation, matched by CancelReservation's `reservationId`.
    pub reservation_id: Option<i64>,
}

impl ConnectorState {
    /// A fresh connector on `evse_id`/`connector_id` with sensible simulation defaults.
    pub fn new(evse_id: i64, connector_id: i64) -> Self {
        Self {
            evse_id,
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
            charging_state: ChargingState::Idle,
            rfid: "DEADBEEF".to_string(),
            transaction_id: None,
            tx_confirmed: false,
            seq_no: 0,
            tx_counter: 0,
            reserved_rfid: None,
            reservation_id: None,
        }
    }

    /// Mint a fresh transaction id and reset the sequence counter. The `TxProfile` profiles of a
    /// transaction that is still set are removed.
    pub fn start_tx(&mut self, profiles: &mut ProfileStore) -> String {
        if let Some(older) = &self.transaction_id {
            profiles.remove_tx(older);
        }
        let id = format!("ferrowl-tx-{}-{}", self.connector_id, self.tx_counter);
        self.tx_counter += 1;
        self.seq_no = 0;
        self.transaction_id = Some(id.clone());
        self.tx_confirmed = false;
        id
    }

    /// Next sequence number for the running transaction.
    pub fn next_seq(&mut self) -> i32 {
        let n = self.seq_no;
        self.seq_no += 1;
        n
    }

    /// Clears `transaction_id` and `tx_confirmed`, removes that transaction's `TxProfile`
    /// profiles, sets `status` to `Available` and `charging_state` to `Idle`.
    pub fn end_tx(&mut self, profiles: &mut ProfileStore) -> Option<String> {
        let id = self.transaction_id.take();
        if let Some(id) = &id {
            profiles.remove_tx(id);
        }
        self.tx_confirmed = false;
        self.status = "Available".to_string();
        self.charging_state = ChargingState::Idle;
        id
    }

    /// How many of the three phases `Used Phases` names.
    fn phase_count(&self) -> usize {
        ["L1", "L2", "L3"]
            .iter()
            .filter(|phase| self.phases.split(',').any(|p| p.trim() == **phase))
            .count()
    }

    pub fn rows(&self, limits: &ConnectorLimits) -> Vec<NvRow> {
        let nv = |name: &str, unit: &str, value: String| NvRow {
            name: name.to_string(),
            unit: unit.to_string(),
            value,
        };
        vec![
            nv("EVSE ID", "", self.evse_id.to_string()),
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
            nv(
                "Charging State",
                "",
                self.charging_state.as_str().to_string(),
            ),
            nv("RFID", "", self.rfid.clone()),
            limit_row("Charge Limit", limits.tx.as_ref()),
            limit_row("Default Charge Limit", limits.default.as_ref()),
            limit_row("Max Charge Limit", limits.max.as_ref()),
            limit_row("External Charge Limit", limits.external.as_ref()),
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
            "EVSE ID" => Vt::Int(self.evse_id as i128),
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
            "Charging State" => Vt::String(self.charging_state.as_str().to_string()),
            "RFID" => Vt::String(self.rfid.clone()),
            "Reserved RFID" => Vt::String(self.reserved_rfid.clone().unwrap_or_default()),
            "Reservation ID" => match self.reservation_id {
                Some(id) => Vt::Int(id as i128),
                None => Vt::Nil,
            },
            "Charge Limit" => limit(&limits.tx),
            "Default Charge Limit" => limit(&limits.default),
            "Max Charge Limit" => limit(&limits.max),
            "External Charge Limit" => limit(&limits.external),
            "Effective Charge Limit" => limit(&limits.effective),
            _ => return None,
        })
    }

    /// Write a connector field by name, for `C_OCPP:Connector(id):Set(name, value)`.
    pub fn set_field(&mut self, name: &str, value: ferrowl_lua::module::ValueType) -> bool {
        use ferrowl_lua::module::ValueType as Vt;
        let num = |v: &Vt| match v {
            Vt::Int(i) => Some(*i as f64),
            Vt::Float(f) => Some(*f),
            _ => None,
        };
        match (name, &value) {
            ("EVSE ID", _) => match num(&value) {
                Some(n) => self.evse_id = n as i64,
                None => return false,
            },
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
            ("Charging State", Vt::String(s)) => match ChargingState::parse(s) {
                Some(cs) => self.charging_state = cs,
                None => return false,
            },
            ("RFID", Vt::String(s)) => self.rfid.clone_from(s),
            _ => return false,
        }
        true
    }

    /// Energy meter reading in Wh.
    pub fn meter_wh(&self) -> i64 {
        (self.total_energy * 1000.0) as i64
    }

    /// An OCPP 2.0.1 `meterValue` array reflecting this connector's state, for MeterValues.
    pub fn meter_value_json(&self) -> serde_json::Value {
        let mut sampled = Vec::new();
        for (i, phase) in ["L1", "L2", "L3"].iter().enumerate() {
            if self.phases.split(',').any(|p| p.trim() == *phase) {
                sampled.push(serde_json::json!({
                    "value": self.current[i],
                    "measurand": "Current.Import",
                    "phase": phase,
                    "unitOfMeasure": { "unit": "A" },
                }));
            }
        }
        sampled.push(serde_json::json!({
            "value": self.voltage,
            "measurand": "Voltage",
            "unitOfMeasure": { "unit": "V" },
        }));
        sampled.push(serde_json::json!({
            "value": self.power,
            "measurand": "Power.Active.Import",
            "unitOfMeasure": { "unit": "W" },
        }));
        sampled.push(serde_json::json!({
            "value": self.meter_wh(),
            "measurand": "Energy.Active.Import.Register",
            "unitOfMeasure": { "unit": "Wh" },
        }));
        sampled.push(serde_json::json!({
            "value": self.frequency,
            "measurand": "Frequency",
            "unitOfMeasure": { "unit": "Hz" },
        }));
        // OCPP 2.0.1 has no Temperature measurand, so it is not reported here (only Frequency/SoC).
        sampled.push(serde_json::json!({
            "value": self.soc,
            "measurand": "SoC",
            "unitOfMeasure": { "unit": "Percent" },
        }));
        serde_json::json!([{ "timestamp": rfc3339_now(), "sampledValue": sampled }])
    }
}

/// OCPP 2.0.1 charging-station (CS-level) state plus its connectors.
pub struct CsState {
    pub model: String,
    pub vendor: String,
    pub firmware_version: String,
    pub serial_number: String,
    /// idToken of the latest accepted station-wide ReserveNow (no `evseId`), cleared on a matching
    /// CancelReservation. Per-EVSE reservations live on [`ConnectorState`].
    pub reserved_rfid: Option<String>,
    /// The ReserveNow `id` of that CS-level reservation, matched by CancelReservation.
    pub reservation_id: Option<i64>,
    /// Variable store (component-agnostic name/value), answers GetVariables.
    pub config: Vec<ConfigKey>,
    pub registration: Registration,
    /// The accepted charging profiles, for all connectors.
    pub profiles: ProfileStore,
    pub connectors: Vec<ConnectorState>,
}

impl Default for CsState {
    fn default() -> Self {
        let var = |key: &str, value: &str, readonly: bool| ConfigKey {
            key: key.to_string(),
            value: value.to_string(),
            readonly,
        };
        Self {
            model: "Ferrowl-EVSE".to_string(),
            vendor: "Ferrowl".to_string(),
            firmware_version: "1.0.0".to_string(),
            serial_number: "FERROWL-0001".to_string(),
            reserved_rfid: None,
            reservation_id: None,
            // Common OCPP 2.0.1 standard variables (Component.Variable) with sensible defaults.
            config: vec![
                var("AuthCtrlr.Enabled", "true", false),
                var("EVSE.AvailabilityState", "Available", true),
                var("OCPPCommCtrlr.HeartbeatInterval", "300", false),
                var("OCPPCommCtrlr.WebSocketPingInterval", "60", false),
                var("SampledDataCtrlr.TxUpdatedInterval", "60", false),
                var(
                    "SampledDataCtrlr.TxStartedMeasurands",
                    "Energy.Active.Import.Register",
                    false,
                ),
                var("AlignedDataCtrlr.Interval", "0", false),
                var("SmartChargingCtrlr.Enabled", "true", false),
                var("SmartChargingCtrlr.ProfileStackLevel", "10", true),
                var(
                    "SmartChargingCtrlr.ChargingProfileMaxStackLevel",
                    "10",
                    true,
                ),
                var("ChargeProfileMaxStackLevel", "10", false),
            ],
            registration: Registration::default(),
            profiles: ProfileStore::default(),
            connectors: vec![ConnectorState::new(1, 1)],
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
    /// Find a connector by its connector id.
    pub fn connector(&self, id: i64) -> Option<&ConnectorState> {
        self.connectors.iter().find(|c| c.connector_id == id)
    }

    /// Find a connector by its connector id (mutable).
    pub fn connector_mut(&mut self, id: i64) -> Option<&mut ConnectorState> {
        self.connectors.iter_mut().find(|c| c.connector_id == id)
    }

    /// Find the connector on an EVSE. In 2.0.1 entries are addressed by EVSE id (one connector per
    /// EVSE in the simulator), so this is the primary lookup for scope resolution.
    pub fn connector_by_evse(&self, evse: i64) -> Option<&ConnectorState> {
        self.connectors.iter().find(|c| c.evse_id == evse)
    }

    /// Find the connector on an EVSE (mutable).
    pub fn connector_mut_by_evse(&mut self, evse: i64) -> Option<&mut ConnectorState> {
        self.connectors.iter_mut().find(|c| c.evse_id == evse)
    }

    /// Add a connector `(evse, connector)` if its connector id is absent; returns whether added.
    pub fn add_connector(&mut self, evse: i64, connector: i64) -> bool {
        if self.connectors.iter().any(|c| c.connector_id == connector) {
            return false;
        }
        self.connectors.push(ConnectorState::new(evse, connector));
        self.connectors.sort_by_key(|c| (c.evse_id, c.connector_id));
        true
    }

    /// The limits the stored charging profiles give a connector at `now_ms`.
    pub fn limits(&self, connector: &ConnectorState, now_ms: i64) -> ConnectorLimits {
        self.profiles.limits(
            connector.evse_id,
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

    /// EVSE ID and transaction ID of each running transaction, in connector order.
    pub fn running_transactions(&self) -> Vec<(i64, String)> {
        self.connectors
            .iter()
            .filter_map(|c| Some((c.evse_id, c.transaction_id.clone()?)))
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
            _ => return false,
        }
        true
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
    use super::{ChargingState, ConnectorState, CsState};
    use crate::module::ocpp::client::charging::{
        Assignment, ChargingProfile, ConnectorLimits, Limit,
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
    /// OC-R-238, OC-R-240 — the row and the field show the lowest limit with its unit, without a
    /// running transaction, and are empty when there is none.
    fn ut_effective_limit_row_and_field() {
        let mut s = CsState::default();
        assert_eq!(row(&s, "Effective Charge Limit"), ("—".into(), "A".into()));
        assert!(matches!(effective(&s), Some(Vt::Nil)));

        install(&mut s, 1, general(Purpose::TxDefaultProfile), a(16.0));
        install(
            &mut s,
            2,
            general(Purpose::ChargingStationExternalConstraints),
            a(10.0),
        );
        assert_eq!(
            row(&s, "Effective Charge Limit"),
            ("10.0".into(), "A".into())
        );
        assert!(matches!(effective(&s), Some(Vt::Float(v)) if v == 10.0));

        install(
            &mut s,
            3,
            general(Purpose::ChargingStationMaxProfile),
            w(5000.0),
        );
        assert_eq!(
            row(&s, "Effective Charge Limit"),
            ("5000.0".into(), "W".into())
        );
    }

    #[test]
    /// OC-R-247 — the conversion counts the phases `Used Phases` names.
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
    /// OC-R-199 — a new 2.x connector's charging state is `Idle`.
    fn ut_charging_state_defaults_to_idle() {
        let c = ConnectorState::new(1, 1);
        assert_eq!(c.charging_state, ChargingState::Idle);
        assert!(
            matches!(c.get_field("Charging State", &ConnectorLimits::default()), Some(Vt::String(s)) if s == "Idle")
        );
    }

    #[test]
    /// OC-R-198 — the five OCPP charging state names parse and print unchanged, nothing else parses.
    fn ut_charging_state_names_round_trip() {
        for n in [
            "Charging",
            "EVConnected",
            "SuspendedEV",
            "SuspendedEVSE",
            "Idle",
        ] {
            assert_eq!(ChargingState::parse(n).map(ChargingState::as_str), Some(n));
        }
        assert_eq!(ChargingState::parse("charging"), None);
        assert_eq!(ChargingState::parse("Occupied"), None);
        assert_eq!(ChargingState::parse(""), None);
    }

    #[test]
    fn ut_charging_state_into_rust_ocpp() {
        use ferrowl_ocpp::v2_0_1::enumerations::ChargingStateEnumType as E0;
        use ferrowl_ocpp::v2_1::enumerations::ChargingStateEnumType as E1;
        assert_eq!(E0::from(ChargingState::Charging), E0::Charging);
        assert_eq!(E0::from(ChargingState::EVConnected), E0::EVConnected);
        assert_eq!(E0::from(ChargingState::SuspendedEV), E0::SuspendedEV);
        assert_eq!(E0::from(ChargingState::SuspendedEVSE), E0::SuspendedEVSE);
        assert_eq!(E0::from(ChargingState::Idle), E0::Idle);
        assert_eq!(E1::from(ChargingState::Charging), E1::Charging);
        assert_eq!(E1::from(ChargingState::EVConnected), E1::EVConnected);
        assert_eq!(E1::from(ChargingState::SuspendedEV), E1::SuspendedEV);
        assert_eq!(E1::from(ChargingState::SuspendedEVSE), E1::SuspendedEVSE);
        assert_eq!(E1::from(ChargingState::Idle), E1::Idle);
    }

    #[test]
    /// OC-R-198, OC-R-200 — setting the charging state changes neither status nor metering.
    fn ut_set_charging_state_leaves_status_and_metering() {
        let mut c = ConnectorState::new(1, 1);
        let before = (
            c.status.clone(),
            c.voltage,
            c.current,
            c.power,
            c.session_energy,
            c.total_energy,
            c.soc,
        );
        assert!(c.set_field("Charging State", Vt::String("Charging".into())));
        assert!(
            matches!(c.get_field("Charging State", &ConnectorLimits::default()), Some(Vt::String(s)) if s == "Charging")
        );
        let after = (
            c.status.clone(),
            c.voltage,
            c.current,
            c.power,
            c.session_energy,
            c.total_energy,
            c.soc,
        );
        assert_eq!(before, after);
    }

    #[test]
    /// OC-E-099 — an unknown charging state name or a non-string value is rejected and the field stays.
    fn ut_set_charging_state_rejects_unknown_name() {
        let mut c = ConnectorState::new(1, 1);
        assert!(!c.set_field("Charging State", Vt::String("Plugged".into())));
        assert!(!c.set_field("Charging State", Vt::Int(1)));
        assert_eq!(c.charging_state, ChargingState::Idle);
    }

    #[test]
    /// OC-R-061 — the 2.0.1 CS builds a MeterValues request from a connector's live transaction state that decodes as valid.
    fn ut_meter_values_payload_decodes() {
        use ferrowl_ocpp::{V2_0_1, Version};
        let c = ConnectorState::new(1, 1);
        let payload = serde_json::json!({
            "evseId": c.evse_id,
            "meterValue": c.meter_value_json(),
        });
        assert!(V2_0_1::decode_call("MeterValues", payload).is_ok());
    }

    #[test]
    /// OC-R-058 — each 2.0.1 connector carries its own EVSE-keyed metering/status/transaction/limit/tag/reservation fields.
    fn ut_connector_get_set_field_evse_id() {
        let mut c = ConnectorState::new(1, 1);
        assert!(c.set_field("EVSE ID", Vt::Int(2)));
        assert!(matches!(
            c.get_field("EVSE ID", &ConnectorLimits::default()),
            Some(Vt::Int(2))
        ));
        assert!(c.set_field("Voltage", Vt::Float(400.0)));
        assert!(
            matches!(c.get_field("Voltage", &ConnectorLimits::default()), Some(Vt::Float(v)) if v == 400.0)
        );
        assert!(!c.set_field("Unknown", Vt::Bool(true)));
    }

    #[test]
    /// OC-R-057 — the 2.0.1 CS maintains charge-point-wide state plus a list of connector states.
    fn ut_cs_level_and_connectors() {
        let mut s = CsState::default();
        assert!(s.cs_set_field("Model", Vt::String("M".into())));
        assert!(matches!(s.cs_get_field("Model"), Some(Vt::String(ref v)) if v == "M"));
        assert!(s.cs_get_field("Power").is_none());
        assert!(s.add_connector(1, 2));
        assert!(!s.add_connector(1, 2));
        assert!(s.connector(2).is_some());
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
            "EvseId",
        ] {
            assert!(s.cs_get_field(name).is_none(), "cs get {name}");
            assert!(!s.cs_set_field(name, Vt::Int(1)), "cs set {name}");
            let c = s.connector_mut(1).unwrap();
            assert!(
                c.get_field(name, &ConnectorLimits::default()).is_none(),
                "conn get {name}"
            );
            assert!(!c.set_field(name, Vt::Int(1)), "conn set {name}");
        }
    }

    #[test]
    /// SC-E-047 — label matching is exact: case and surrounding whitespace matter.
    fn ut_view_label_match_is_case_sensitive() {
        let s = CsState::default();
        let c = s.connector(1).unwrap();
        assert!(
            c.get_field("Session Energy", &ConnectorLimits::default())
                .is_some()
        );
        for name in [
            "session energy",
            "Session energy",
            "SessionEnergy ",
            "Session Energy ",
        ] {
            assert!(
                c.get_field(name, &ConnectorLimits::default()).is_none(),
                "{name}"
            );
        }
    }

    #[test]
    /// OC-R-072 — ending a transaction clears the transaction state and removes its `TxProfile`
    /// profiles, and keeps the other limits, the metering and the sequence number.
    fn ut_end_tx_clears_transaction_state() {
        let mut s = CsState::default();
        let tx = Assignment::Tx {
            id: 1,
            transaction: "tx-1".into(),
        };
        install(&mut s, 1, tx, a(16.0));
        install(&mut s, 2, general(Purpose::TxDefaultProfile), a(10.0));
        install(
            &mut s,
            3,
            general(Purpose::ChargingStationMaxProfile),
            a(32.0),
        );
        install(
            &mut s,
            4,
            general(Purpose::ChargingStationExternalConstraints),
            a(20.0),
        );
        let mut profiles = std::mem::take(&mut s.profiles);
        let c = &mut s.connectors[0];
        c.transaction_id = Some("tx-1".to_string());
        c.tx_confirmed = true;
        c.status = "Occupied".to_string();
        c.charging_state = ChargingState::Charging;
        c.total_energy = 12.5;
        c.session_energy = 1.5;
        c.seq_no = 3;

        assert_eq!(c.end_tx(&mut profiles).as_deref(), Some("tx-1"));
        assert_eq!(c.transaction_id, None);
        assert!(!c.tx_confirmed);
        assert_eq!(c.status, "Available");
        assert_eq!(c.charging_state, ChargingState::Idle);
        assert_eq!(c.total_energy, 12.5);
        assert_eq!(c.session_energy, 1.5);
        assert_eq!(c.seq_no, 3);
        assert_eq!(c.end_tx(&mut profiles), None);
        let limits = profiles.limits(1, 1, 230.0, 3);
        assert_eq!(limits.tx, None);
        assert_eq!(limits.default, Some(a(10.0)));
        assert_eq!(limits.max, Some(a(32.0)));
        assert_eq!(limits.external, Some(a(20.0)));
    }
}
