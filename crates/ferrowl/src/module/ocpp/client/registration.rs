//! A charging station's registration with its CSMS: what the latest `BootNotification` answer on
//! the current connection said.

/// The status a CSMS answers a `BootNotification` with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RegistrationStatus {
    Accepted,
    Pending,
    Rejected,
}

/// The parts of a `BootNotification` answer the registration needs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BootAnswer {
    pub status: RegistrationStatus,
    /// `None` when absent or 0.
    pub interval_secs: Option<u64>,
}

impl BootAnswer {
    /// Reads `status` and `interval`, an interval of 0 becomes `None`. `None` for an unknown or
    /// missing status.
    pub fn from_response(response: &serde_json::Value) -> Option<Self> {
        let status = match response["status"].as_str()? {
            "Accepted" => RegistrationStatus::Accepted,
            "Pending" => RegistrationStatus::Pending,
            "Rejected" => RegistrationStatus::Rejected,
            _ => return None,
        };
        let interval_secs = response["interval"].as_u64().filter(|&i| i > 0);
        Some(Self {
            status,
            interval_secs,
        })
    }
}

#[derive(Debug, Default)]
pub struct Registration {
    /// Counts the ended connections. A Call sent while a dial is in flight goes out on the
    /// connection that follows, so a connect must not change it.
    connection: u64,
    status: Option<RegistrationStatus>,
    heartbeat_secs: Option<u64>,
}

impl Registration {
    /// Status `None`. Keeps the heartbeat cadence.
    pub fn connected(&mut self) {
        self.status = None;
    }

    /// Status `None`. An answer to a boot sent before this no longer counts.
    pub fn disconnected(&mut self) {
        self.connection = self.connection.wrapping_add(1);
        self.status = None;
    }

    pub fn connection(&self) -> u64 {
        self.connection
    }

    pub fn heartbeat_secs(&self) -> Option<u64> {
        self.heartbeat_secs
    }

    /// `None`, `Accepted`, `Pending` or `Rejected`, for view and script.
    pub fn label(&self) -> &'static str {
        match self.status {
            None => "None",
            Some(RegistrationStatus::Accepted) => "Accepted",
            Some(RegistrationStatus::Pending) => "Pending",
            Some(RegistrationStatus::Rejected) => "Rejected",
        }
    }

    /// Takes the answer to a boot sent on `connection`. Returns whether the answer is `Accepted`
    /// and belongs to the current connection.
    pub fn answered(&mut self, connection: u64, answer: BootAnswer) -> bool {
        if connection != self.connection {
            return false;
        }
        self.status = Some(answer.status);
        let accepted = answer.status == RegistrationStatus::Accepted;
        if accepted {
            self.heartbeat_secs = answer.interval_secs;
        }
        accepted
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn answer(status: RegistrationStatus, interval_secs: Option<u64>) -> BootAnswer {
        BootAnswer {
            status,
            interval_secs,
        }
    }

    #[test]
    /// OC-R-214, OC-R-060 — the status and the interval are read from a boot answer; an interval
    /// of 0 or none is unset, and an answer without a known status is no answer.
    fn ut_boot_answer_reads_status_and_interval() {
        use RegistrationStatus::{Accepted, Pending, Rejected};
        for (wire, status) in [
            ("Accepted", Accepted),
            ("Pending", Pending),
            ("Rejected", Rejected),
        ] {
            assert_eq!(
                BootAnswer::from_response(&json!({ "status": wire, "interval": 120 })),
                Some(answer(status, Some(120)))
            );
        }
        for response in [
            json!({ "status": "Accepted", "interval": 0 }),
            json!({ "status": "Accepted" }),
        ] {
            assert_eq!(
                BootAnswer::from_response(&response),
                Some(answer(Accepted, None))
            );
        }
        for response in [
            json!({ "status": "Maybe", "interval": 5 }),
            json!({ "interval": 5 }),
        ] {
            assert_eq!(BootAnswer::from_response(&response), None);
        }
    }

    #[test]
    /// OC-R-214, OC-R-218 — the registration status follows the latest answer and is `None`
    /// without one on the current connection.
    fn ut_registration_follows_latest_answer() {
        let mut r = Registration::default();
        assert_eq!(r.label(), "None");
        r.connected();
        r.answered(r.connection(), answer(RegistrationStatus::Accepted, None));
        assert_eq!(r.label(), "Accepted");
        r.answered(r.connection(), answer(RegistrationStatus::Pending, None));
        assert_eq!(r.label(), "Pending");
        r.answered(r.connection(), answer(RegistrationStatus::Rejected, None));
        assert_eq!(r.label(), "Rejected");
        r.disconnected();
        assert_eq!(r.label(), "None");
        r.answered(r.connection(), answer(RegistrationStatus::Accepted, None));
        r.connected();
        assert_eq!(r.label(), "None");
    }

    #[test]
    /// OC-R-214 — an answer to a boot sent on an earlier connection does not set the status.
    fn ut_answer_of_an_earlier_connection_is_ignored() {
        let mut r = Registration::default();
        r.connected();
        let old = r.connection();
        r.disconnected();
        r.connected();
        assert!(!r.answered(old, answer(RegistrationStatus::Accepted, Some(90))));
        assert_eq!(r.label(), "None");
        assert_eq!(r.heartbeat_secs(), None);
    }

    #[test]
    /// OC-R-060 — only an `Accepted` answer sets the heartbeat cadence.
    fn ut_only_accepted_sets_the_cadence() {
        use RegistrationStatus::{Accepted, Pending, Rejected};
        let mut r = Registration::default();
        r.connected();
        let c = r.connection();
        assert!(r.answered(c, answer(Accepted, Some(90))));
        assert_eq!(r.heartbeat_secs(), Some(90));
        for other in [
            answer(Pending, Some(5)),
            answer(Rejected, Some(7)),
            answer(Pending, None),
        ] {
            assert!(!r.answered(c, other));
            assert_eq!(r.heartbeat_secs(), Some(90));
        }
        assert!(r.answered(c, answer(Accepted, None)));
        assert_eq!(r.heartbeat_secs(), None);
        r.answered(c, answer(Accepted, Some(90)));
        r.connected();
        assert_eq!(r.heartbeat_secs(), Some(90));
    }
}
