//! The charging profiles a charging station has accepted, and the limits they give a connector at
//! one point in time. The types are shared by all OCPP versions, with the 2.1 enums as the common
//! form.

use ferrowl_ocpp::v2_1::enumerations::charging_profile_purpose::ChargingProfilePurposeEnumType;
use ferrowl_ocpp::v2_1::enumerations::charging_rate_unit::ChargingRateUnitEnumType;

#[derive(Clone, Debug, PartialEq)]
pub struct Limit {
    pub value: f64,
    pub unit: ChargingRateUnitEnumType,
}

impl Limit {
    pub fn unit_str(&self) -> &'static str {
        match self.unit {
            ChargingRateUnitEnumType::A => "A",
            ChargingRateUnitEnumType::W => "W",
        }
    }
}

/// `id` is the connector ID (1.6) or EVSE ID (2.x). 0 is the whole station.
#[derive(Clone, Debug, PartialEq)]
pub enum Assignment {
    Tx {
        id: i64,
        transaction: String,
    },
    /// Every purpose except `TxProfile`.
    General {
        purpose: ChargingProfilePurposeEnumType,
        id: i64,
    },
}

impl Assignment {
    /// The only constructor in use. `None` when a `TxProfile` fits no entry of `running`
    /// (connector or EVSE ID, transaction ID). Without a transaction ID, the first entry with
    /// this `id` counts.
    pub fn resolve(
        purpose: ChargingProfilePurposeEnumType,
        id: i64,
        transaction: Option<&str>,
        running: &[(i64, String)],
    ) -> Option<Self> {
        if purpose != ChargingProfilePurposeEnumType::TxProfile {
            return Some(Self::General { purpose, id });
        }
        if id == 0 {
            return None;
        }
        running
            .iter()
            .find(|(target, running)| *target == id && transaction.is_none_or(|t| t == running))
            .map(|(_, running)| Self::Tx {
                id,
                transaction: running.clone(),
            })
    }

    fn id(&self) -> i64 {
        match self {
            Self::Tx { id, .. } | Self::General { id, .. } => *id,
        }
    }

    fn purpose(&self) -> ChargingProfilePurposeEnumType {
        match self {
            Self::Tx { .. } => ChargingProfilePurposeEnumType::TxProfile,
            Self::General { purpose, .. } => purpose.clone(),
        }
    }
}

/// All times are Unix milliseconds.
#[derive(Clone, Debug, PartialEq)]
pub struct ChargingProfile {
    pub id: i64,
    pub assignment: Assignment,
    pub stack_level: i64,
    /// `startSchedule`, or the time of receipt when that is absent.
    pub start_ms: i64,
    pub duration_s: Option<i64>,
    pub valid_from_ms: Option<i64>,
    pub valid_to_ms: Option<i64>,
    pub limit: Limit,
}

impl ChargingProfile {
    pub fn is_valid_at(&self, now_ms: i64) -> bool {
        let end_ms = self
            .duration_s
            .map(|s| self.start_ms.saturating_add(s.saturating_mul(1000)));
        self.start_ms <= now_ms
            && end_ms.is_none_or(|end| now_ms < end)
            && self.valid_from_ms.is_none_or(|from| from <= now_ms)
            && self.valid_to_ms.is_none_or(|to| now_ms < to)
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct ClearCriteria {
    pub profile_id: Option<i64>,
    /// Connector ID (1.6) or EVSE ID (2.x). 0 matches only profiles installed for 0.
    pub target_id: Option<i64>,
    pub purpose: Option<ChargingProfilePurposeEnumType>,
    pub stack_level: Option<i64>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct ConnectorLimits {
    pub tx: Option<Limit>,
    pub default: Option<Limit>,
    pub max: Option<Limit>,
    pub external: Option<Limit>,
    pub effective: Option<Limit>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct ProfileStore {
    profiles: Vec<ChargingProfile>,
}

impl ProfileStore {
    pub fn install(&mut self, profile: ChargingProfile) {
        let slot = |p: &ChargingProfile| (p.assignment.purpose(), p.stack_level, p.assignment.id());
        let new_slot = slot(&profile);
        self.profiles
            .retain(|p| p.id != profile.id && slot(p) != new_slot);
        self.profiles.push(profile);
    }

    /// Returns the number of removed profiles. Default criteria remove every profile.
    pub fn clear(&mut self, criteria: &ClearCriteria) -> usize {
        let before = self.profiles.len();
        self.profiles.retain(|p| {
            let matches = criteria.profile_id.is_none_or(|id| id == p.id)
                && criteria.target_id.is_none_or(|id| id == p.assignment.id())
                && criteria
                    .purpose
                    .as_ref()
                    .is_none_or(|purpose| *purpose == p.assignment.purpose())
                && criteria
                    .stack_level
                    .is_none_or(|level| level == p.stack_level);
            !matches
        });
        before - self.profiles.len()
    }

    /// Removes the `TxProfile` profiles of one transaction.
    pub fn remove_tx(&mut self, transaction: &str) {
        self.profiles.retain(
            |p| !matches!(&p.assignment, Assignment::Tx { transaction: t, .. } if t == transaction),
        );
    }

    /// `id` is the connector ID (1.6) or EVSE ID (2.x).
    /// `voltage` and `phases` convert between A and W for the effective limit.
    pub fn limits(&self, id: i64, now_ms: i64, voltage: f64, phases: usize) -> ConnectorLimits {
        let limit_of = |purpose: ChargingProfilePurposeEnumType| {
            self.profiles
                .iter()
                .filter(|p| {
                    let target = p.assignment.id();
                    (target == id || target == 0)
                        && p.assignment.purpose() == purpose
                        && p.is_valid_at(now_ms)
                })
                .max_by_key(|p| (p.stack_level, p.assignment.id() != 0))
                .map(|p| p.limit.clone())
        };
        let tx = limit_of(ChargingProfilePurposeEnumType::TxProfile);
        let default = limit_of(ChargingProfilePurposeEnumType::TxDefaultProfile);
        let max = limit_of(ChargingProfilePurposeEnumType::ChargingStationMaxProfile);
        let external = limit_of(ChargingProfilePurposeEnumType::ChargingStationExternalConstraints);
        let effective = lowest(
            [
                tx.as_ref().or(default.as_ref()),
                max.as_ref(),
                external.as_ref(),
            ]
            .into_iter()
            .flatten()
            .collect(),
            voltage * phases as f64,
        );
        ConnectorLimits {
            tx,
            default,
            max,
            external,
            effective,
        }
    }
}

/// The lowest of the limits, in its own unit. `factor` is the number of W per A. Without a
/// positive one the two units cannot be compared, and only the limits in A count.
fn lowest(mut limits: Vec<&Limit>, factor: f64) -> Option<Limit> {
    let is_amps = |l: &&Limit| l.unit == ChargingRateUnitEnumType::A;
    let mixed = limits.iter().any(is_amps) && !limits.iter().all(is_amps);
    let convertible = factor > 0.0;
    if mixed && !convertible {
        limits.retain(is_amps);
    }
    let comparable = |l: &Limit| match l.unit {
        ChargingRateUnitEnumType::A if mixed && convertible => l.value * factor,
        _ => l.value,
    };
    limits
        .into_iter()
        .min_by(|a, b| comparable(a).total_cmp(&comparable(b)))
        .cloned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use ChargingProfilePurposeEnumType as Purpose;

    const T0: i64 = 1_000_000;

    fn a(value: f64) -> Limit {
        Limit {
            value,
            unit: ChargingRateUnitEnumType::A,
        }
    }

    fn w(value: f64) -> Limit {
        Limit {
            value,
            unit: ChargingRateUnitEnumType::W,
        }
    }

    fn general(purpose: Purpose, id: i64) -> Assignment {
        Assignment::General { purpose, id }
    }

    fn tx(id: i64, transaction: &str) -> Assignment {
        Assignment::Tx {
            id,
            transaction: transaction.into(),
        }
    }

    fn profile(id: i64, assignment: Assignment, stack_level: i64, limit: Limit) -> ChargingProfile {
        ChargingProfile {
            id,
            assignment,
            stack_level,
            start_ms: T0,
            duration_s: None,
            valid_from_ms: None,
            valid_to_ms: None,
            limit,
        }
    }

    fn store(profiles: impl IntoIterator<Item = ChargingProfile>) -> ProfileStore {
        let mut store = ProfileStore::default();
        for p in profiles {
            store.install(p);
        }
        store
    }

    fn limits(store: &ProfileStore, id: i64) -> ConnectorLimits {
        store.limits(id, T0, 230.0, 3)
    }

    fn ids(store: &ProfileStore) -> Vec<i64> {
        store.profiles.iter().map(|p| p.id).collect()
    }

    /// OC-R-231 — a profile replaces the stored one with the same ID.
    #[test]
    fn ut_install_replaces_same_id() {
        let store = store([
            profile(1, general(Purpose::TxDefaultProfile, 1), 0, a(16.0)),
            profile(1, general(Purpose::ChargingStationMaxProfile, 2), 3, a(6.0)),
        ]);
        assert_eq!(ids(&store), [1]);
        assert_eq!(limits(&store, 2).max, Some(a(6.0)));
        assert_eq!(limits(&store, 1).default, None);
    }

    /// OC-R-231 — a profile replaces the stored one with the same purpose, stack level and target.
    #[test]
    fn ut_install_replaces_same_purpose_level_and_target() {
        let store = store([
            profile(1, general(Purpose::TxDefaultProfile, 1), 0, a(16.0)),
            profile(2, general(Purpose::TxDefaultProfile, 1), 0, a(6.0)),
        ]);
        assert_eq!(ids(&store), [2]);
        assert_eq!(limits(&store, 1).default, Some(a(6.0)));
    }

    /// OC-R-231 — a profile that differs in ID and in level, target or purpose replaces nothing.
    #[test]
    fn ut_install_keeps_other_level_target_or_purpose() {
        let store = store([
            profile(1, general(Purpose::TxDefaultProfile, 1), 0, a(16.0)),
            profile(2, general(Purpose::TxDefaultProfile, 1), 1, a(16.0)),
            profile(3, general(Purpose::TxDefaultProfile, 2), 0, a(16.0)),
            profile(
                4,
                general(Purpose::ChargingStationMaxProfile, 1),
                0,
                a(16.0),
            ),
        ]);
        assert_eq!(ids(&store), [1, 2, 3, 4]);
    }

    /// OC-R-232 — valid from the start until the duration ends, without a duration for good.
    #[test]
    fn ut_profile_is_valid_from_start_to_end_of_duration() {
        let mut p = profile(1, general(Purpose::TxDefaultProfile, 1), 0, a(16.0));
        p.duration_s = Some(60);
        assert!(!p.is_valid_at(T0 - 1));
        assert!(p.is_valid_at(T0));
        assert!(p.is_valid_at(T0 + 59_999));
        assert!(!p.is_valid_at(T0 + 60_000));
        p.duration_s = None;
        assert!(p.is_valid_at(i64::MAX));
    }

    /// OC-R-233 — `validFrom` and `validTo` bound the validity.
    #[test]
    fn ut_valid_from_and_valid_to_bound_validity() {
        let mut p = profile(1, general(Purpose::TxDefaultProfile, 1), 0, a(16.0));
        p.valid_from_ms = Some(T0 + 10);
        p.valid_to_ms = Some(T0 + 20);
        assert!(!p.is_valid_at(T0 + 9));
        assert!(p.is_valid_at(T0 + 10));
        assert!(p.is_valid_at(T0 + 19));
        assert!(!p.is_valid_at(T0 + 20));
    }

    /// OC-R-234 — the valid profile with the highest stack level sets each purpose's limit.
    #[test]
    fn ut_highest_valid_stack_level_sets_the_limit() {
        let mut ended = profile(3, general(Purpose::TxDefaultProfile, 1), 2, a(32.0));
        ended.duration_s = Some(0);
        let store = store([
            profile(1, general(Purpose::TxDefaultProfile, 1), 1, a(16.0)),
            profile(2, general(Purpose::TxDefaultProfile, 1), 0, a(6.0)),
            ended,
            profile(4, tx(1, "7"), 0, a(10.0)),
            profile(
                5,
                general(Purpose::ChargingStationMaxProfile, 1),
                0,
                a(20.0),
            ),
            profile(
                6,
                general(Purpose::ChargingStationExternalConstraints, 1),
                0,
                a(25.0),
            ),
        ]);
        let got = limits(&store, 1);
        assert_eq!(got.default, Some(a(16.0)));
        assert_eq!(got.tx, Some(a(10.0)));
        assert_eq!(got.max, Some(a(20.0)));
        assert_eq!(got.external, Some(a(25.0)));
    }

    /// OC-R-234 — a purpose without a valid profile for the connector has no limit.
    #[test]
    fn ut_no_valid_profile_gives_no_limit() {
        let mut future = profile(1, general(Purpose::TxDefaultProfile, 1), 0, a(16.0));
        future.start_ms = T0 + 1;
        let store = store([
            future,
            profile(
                2,
                general(Purpose::ChargingStationMaxProfile, 2),
                0,
                a(20.0),
            ),
        ]);
        assert_eq!(limits(&store, 1), ConnectorLimits::default());
        assert_eq!(store.limits(1, T0 + 1, 230.0, 3).default, Some(a(16.0)));
    }

    /// OC-R-235 — a profile for connector or EVSE 0 applies to every connector.
    #[test]
    fn ut_profile_for_zero_applies_to_every_connector() {
        let store = store([profile(
            1,
            general(Purpose::ChargingStationMaxProfile, 0),
            0,
            a(10.0),
        )]);
        assert_eq!(limits(&store, 1).max, Some(a(10.0)));
        assert_eq!(limits(&store, 2).max, Some(a(10.0)));
    }

    /// OC-R-237 — on equal stack level the specific profile wins, in either install order.
    #[test]
    fn ut_specific_profile_wins_tie_over_zero() {
        let zero = profile(1, general(Purpose::TxDefaultProfile, 0), 1, a(6.0));
        let specific = profile(2, general(Purpose::TxDefaultProfile, 1), 1, a(16.0));
        for order in [[zero.clone(), specific.clone()], [specific, zero]] {
            assert_eq!(limits(&store(order), 1).default, Some(a(16.0)));
        }
    }

    /// OC-R-237 — the tie rule does not outrank the stack level.
    #[test]
    fn ut_higher_level_for_zero_beats_specific() {
        let store = store([
            profile(1, general(Purpose::TxDefaultProfile, 0), 2, a(6.0)),
            profile(2, general(Purpose::TxDefaultProfile, 1), 1, a(16.0)),
        ]);
        assert_eq!(limits(&store, 1).default, Some(a(6.0)));
    }

    /// OC-R-239 — a valid `TxProfile` takes the default limit out of the effective limit.
    #[test]
    fn ut_tx_limit_replaces_default_in_effective() {
        let mut txp = profile(2, tx(1, "7"), 0, a(16.0));
        txp.duration_s = Some(60);
        let store = store([
            profile(1, general(Purpose::TxDefaultProfile, 1), 0, a(6.0)),
            txp,
        ]);
        assert_eq!(limits(&store, 1).effective, Some(a(16.0)));
        assert_eq!(
            store.limits(1, T0 + 60_000, 230.0, 3).effective,
            Some(a(6.0))
        );
    }

    /// OC-R-240 — A and W limits are compared, and the lowest keeps its own unit.
    #[test]
    fn ut_effective_compares_across_units() {
        // 16 A at 230 V on 3 phases is 11040 W.
        for (watts, want) in [(7000.0, w(7000.0)), (20000.0, a(16.0))] {
            let store = store([
                profile(1, general(Purpose::TxDefaultProfile, 1), 0, a(16.0)),
                profile(
                    2,
                    general(Purpose::ChargingStationMaxProfile, 1),
                    0,
                    w(watts),
                ),
            ]);
            assert_eq!(limits(&store, 1).effective, Some(want));
        }
    }

    /// OC-R-247 — W equals A times voltage times the number of phases.
    #[test]
    fn ut_conversion_uses_voltage_and_phase_count() {
        let store = store([
            profile(1, general(Purpose::TxDefaultProfile, 1), 0, a(10.0)),
            profile(
                2,
                general(Purpose::ChargingStationMaxProfile, 1),
                0,
                w(3000.0),
            ),
        ]);
        assert_eq!(store.limits(1, T0, 230.0, 1).effective, Some(a(10.0)));
        assert_eq!(store.limits(1, T0, 230.0, 3).effective, Some(w(3000.0)));
    }

    /// OC-E-118 — a profile that has ended on arrival is stored and never valid.
    #[test]
    fn ut_already_ended_profile_is_never_valid() {
        let mut p = profile(1, general(Purpose::TxDefaultProfile, 1), 0, a(16.0));
        p.start_ms = T0 - 60_000;
        p.duration_s = Some(30);
        let mut expired = profile(2, general(Purpose::ChargingStationMaxProfile, 1), 0, a(6.0));
        expired.valid_to_ms = Some(T0);
        let store = store([p, expired]);
        assert_eq!(ids(&store), [1, 2]);
        assert_eq!(limits(&store, 1), ConnectorLimits::default());
    }

    /// OC-E-119 — without voltage or phases only the A limits are compared, and W limits alone
    /// still give the lowest one.
    #[test]
    fn ut_zero_voltage_or_phases_drops_watt_limits() {
        let mixed = store([
            profile(1, general(Purpose::TxDefaultProfile, 1), 0, a(16.0)),
            profile(
                2,
                general(Purpose::ChargingStationMaxProfile, 1),
                0,
                w(100.0),
            ),
        ]);
        assert_eq!(mixed.limits(1, T0, 0.0, 3).effective, Some(a(16.0)));
        assert_eq!(mixed.limits(1, T0, 230.0, 0).effective, Some(a(16.0)));

        let watts = store([
            profile(1, general(Purpose::TxDefaultProfile, 1), 0, w(7000.0)),
            profile(
                2,
                general(Purpose::ChargingStationMaxProfile, 1),
                0,
                w(3000.0),
            ),
        ]);
        assert_eq!(watts.limits(1, T0, 0.0, 0).effective, Some(w(3000.0)));
    }

    /// OC-E-121 — clearing target 0 keeps the profiles of single connectors.
    #[test]
    fn ut_clear_for_zero_keeps_specific_profiles() {
        let mut store = store([
            profile(1, general(Purpose::TxDefaultProfile, 0), 0, a(6.0)),
            profile(2, general(Purpose::TxDefaultProfile, 1), 0, a(16.0)),
        ]);
        let removed = store.clear(&ClearCriteria {
            target_id: Some(0),
            ..Default::default()
        });
        assert_eq!(removed, 1);
        assert_eq!(ids(&store), [2]);
    }

    #[test]
    fn ut_clear_matches_every_given_criterion() {
        let mut store = store([
            profile(1, general(Purpose::TxDefaultProfile, 1), 0, a(6.0)),
            profile(2, general(Purpose::TxDefaultProfile, 1), 1, a(6.0)),
            profile(3, general(Purpose::ChargingStationMaxProfile, 1), 0, a(6.0)),
            profile(4, general(Purpose::TxDefaultProfile, 2), 0, a(6.0)),
        ]);
        let mut criteria = ClearCriteria {
            profile_id: Some(1),
            target_id: Some(1),
            purpose: Some(Purpose::TxDefaultProfile),
            stack_level: Some(1),
        };
        assert_eq!(store.clear(&criteria), 0);
        criteria.stack_level = Some(0);
        assert_eq!(store.clear(&criteria), 1);
        assert_eq!(ids(&store), [2, 3, 4]);
        let by_id = ClearCriteria {
            profile_id: Some(4),
            ..Default::default()
        };
        assert_eq!(store.clear(&by_id), 1);
        assert_eq!(ids(&store), [2, 3]);
        let by_purpose = ClearCriteria {
            purpose: Some(Purpose::ChargingStationMaxProfile),
            ..Default::default()
        };
        assert_eq!(store.clear(&by_purpose), 1);
        assert_eq!(ids(&store), [2]);
        assert_eq!(store.clear(&ClearCriteria::default()), 1);
        assert_eq!(ids(&store), [0i64; 0]);
    }

    /// OC-R-238 — the external limit is the effective one when it is the lowest.
    #[test]
    fn ut_external_limit_can_be_the_lowest() {
        let store = store([
            profile(1, general(Purpose::TxDefaultProfile, 1), 0, a(16.0)),
            profile(
                2,
                general(Purpose::ChargingStationMaxProfile, 1),
                0,
                a(20.0),
            ),
            profile(
                3,
                general(Purpose::ChargingStationExternalConstraints, 1),
                0,
                a(8.0),
            ),
        ]);
        assert_eq!(limits(&store, 1).effective, Some(a(8.0)));
    }

    #[test]
    fn ut_nan_voltage_drops_watt_limits() {
        let store = store([
            profile(1, general(Purpose::TxDefaultProfile, 1), 0, a(16.0)),
            profile(
                2,
                general(Purpose::ChargingStationMaxProfile, 1),
                0,
                w(10.0),
            ),
        ]);
        assert_eq!(store.limits(1, T0, f64::NAN, 3).effective, Some(a(16.0)));
    }

    /// OC-R-072 — only the `TxProfile` profiles of the given transaction are removed.
    #[test]
    fn ut_remove_tx_removes_only_that_transaction() {
        let mut store = store([
            profile(1, tx(1, "7"), 0, a(6.0)),
            profile(2, tx(2, "8"), 0, a(6.0)),
            profile(3, general(Purpose::TxDefaultProfile, 1), 0, a(6.0)),
        ]);
        store.remove_tx("7");
        assert_eq!(ids(&store), [2, 3]);
    }

    #[test]
    fn ut_resolve_general_purpose_needs_no_transaction() {
        assert_eq!(
            Assignment::resolve(Purpose::TxDefaultProfile, 0, None, &[]),
            Some(general(Purpose::TxDefaultProfile, 0))
        );
    }

    #[test]
    fn ut_resolve_tx_profile_for_zero_is_none() {
        let running = [(0, "7".to_string()), (1, "8".to_string())];
        assert_eq!(
            Assignment::resolve(Purpose::TxProfile, 0, None, &running),
            None
        );
        assert!(Assignment::resolve(Purpose::TxProfile, 1, None, &running).is_some());
    }

    #[test]
    fn ut_resolve_tx_profile_takes_the_matching_transaction() {
        let running = [(1, "7".to_string()), (1, "8".to_string())];
        assert_eq!(
            Assignment::resolve(Purpose::TxProfile, 1, Some("8"), &running),
            Some(tx(1, "8"))
        );
        assert_eq!(
            Assignment::resolve(Purpose::TxProfile, 1, None, &running),
            Some(tx(1, "7"))
        );
    }

    #[test]
    fn ut_resolve_tx_profile_without_a_fitting_transaction_is_none() {
        let running = [(1, "7".to_string())];
        assert!(Assignment::resolve(Purpose::TxProfile, 1, Some("7"), &running).is_some());
        assert_eq!(
            Assignment::resolve(Purpose::TxProfile, 1, Some("8"), &running),
            None
        );
        assert_eq!(
            Assignment::resolve(Purpose::TxProfile, 2, None, &running),
            None
        );
    }
}
