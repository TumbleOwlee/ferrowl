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

use std::time::{Duration, Instant};

/// Wait before the next automatic boot when the CSMS gives none (OC-R-222, OC-E-108).
const BOOT_RETRY_SECS: u64 = 30;

#[derive(Debug, Default)]
pub struct Registration {
    /// Counts the ended connections. A Call sent while a dial is in flight goes out on the
    /// connection that follows, so a connect must not change it.
    connection: u64,
    status: Option<RegistrationStatus>,
    heartbeat_secs: Option<u64>,
    /// `None` with a status other than `Accepted` means a boot is in flight, or none is wanted
    /// while disconnected.
    next_boot: Option<Instant>,
    auto_boot: bool,
}

impl Registration {
    /// Status `None` and a boot due at `now`. Keeps the heartbeat cadence.
    pub fn connected(&mut self, now: Instant) {
        self.status = None;
        self.next_boot = Some(now);
    }

    /// Status `None` and no boot due. An answer to a boot sent before this no longer counts.
    pub fn disconnected(&mut self) {
        self.connection = self.connection.wrapping_add(1);
        self.status = None;
        self.next_boot = None;
    }

    pub fn status(&self) -> Option<RegistrationStatus> {
        self.status
    }

    pub fn connection(&self) -> u64 {
        self.connection
    }

    /// Whether the automatic boot (OC-R-227) is on for this client.
    pub fn auto_boot(&self) -> bool {
        self.auto_boot
    }

    pub fn set_auto_boot(&mut self, on: bool) {
        self.auto_boot = on;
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
    pub fn answered(&mut self, connection: u64, answer: BootAnswer, now: Instant) -> bool {
        if connection != self.connection {
            return false;
        }
        self.status = Some(answer.status);
        let accepted = answer.status == RegistrationStatus::Accepted;
        if accepted {
            self.heartbeat_secs = answer.interval_secs;
            self.next_boot = None;
        } else {
            let wait = answer.interval_secs.unwrap_or(BOOT_RETRY_SECS);
            self.next_boot = now.checked_add(Duration::from_secs(wait));
        }
        accepted
    }

    /// Whether an automatic boot is due at `now`. A due boot is reported once.
    pub fn take_due_boot(&mut self, now: Instant) -> bool {
        let due = self.next_boot.is_some_and(|at| at <= now);
        if due {
            self.next_boot = None;
        }
        due
    }

    /// An automatic boot sent on `connection` got no usable answer.
    pub fn boot_failed(&mut self, connection: u64, now: Instant) {
        let accepted = self.status == Some(RegistrationStatus::Accepted);
        if connection == self.connection && self.next_boot.is_none() && !accepted {
            self.next_boot = now.checked_add(Duration::from_secs(BOOT_RETRY_SECS));
        }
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
    /// OC-R-225, OC-R-060 — the status and the interval are read from a boot answer; an interval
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
    /// OC-R-225, OC-R-229 — the registration status follows the latest answer and is `None`
    /// without one on the current connection.
    fn ut_registration_follows_latest_answer() {
        let mut r = Registration::default();
        assert_eq!(r.label(), "None");
        r.connected(Instant::now());
        r.answered(
            r.connection(),
            answer(RegistrationStatus::Accepted, None),
            Instant::now(),
        );
        assert_eq!(r.label(), "Accepted");
        r.answered(
            r.connection(),
            answer(RegistrationStatus::Pending, None),
            Instant::now(),
        );
        assert_eq!(r.label(), "Pending");
        r.answered(
            r.connection(),
            answer(RegistrationStatus::Rejected, None),
            Instant::now(),
        );
        assert_eq!(r.label(), "Rejected");
        r.disconnected();
        assert_eq!(r.label(), "None");
        r.answered(
            r.connection(),
            answer(RegistrationStatus::Accepted, None),
            Instant::now(),
        );
        r.connected(Instant::now());
        assert_eq!(r.label(), "None");
    }

    #[test]
    /// OC-R-225 — an answer to a boot sent on an earlier connection does not set the status.
    fn ut_answer_of_an_earlier_connection_is_ignored() {
        let mut r = Registration::default();
        r.connected(Instant::now());
        let old = r.connection();
        r.disconnected();
        r.connected(Instant::now());
        assert!(!r.answered(
            old,
            answer(RegistrationStatus::Accepted, Some(90)),
            Instant::now()
        ));
        assert_eq!(r.label(), "None");
        assert_eq!(r.heartbeat_secs(), None);
    }

    #[test]
    /// OC-R-060 — only an `Accepted` answer sets the heartbeat cadence.
    fn ut_only_accepted_sets_the_cadence() {
        use RegistrationStatus::{Accepted, Pending, Rejected};
        let mut r = Registration::default();
        r.connected(Instant::now());
        let c = r.connection();
        assert!(r.answered(c, answer(Accepted, Some(90)), Instant::now()));
        assert_eq!(r.heartbeat_secs(), Some(90));
        for other in [
            answer(Pending, Some(5)),
            answer(Rejected, Some(7)),
            answer(Pending, None),
        ] {
            assert!(!r.answered(c, other, Instant::now()));
            assert_eq!(r.heartbeat_secs(), Some(90));
        }
        assert!(r.answered(c, answer(Accepted, None), Instant::now()));
        assert_eq!(r.heartbeat_secs(), None);
        r.answered(c, answer(Accepted, Some(90)), Instant::now());
        r.connected(Instant::now());
        assert_eq!(r.heartbeat_secs(), Some(90));
    }

    fn secs(base: Instant, secs: u64) -> Instant {
        base + Duration::from_secs(secs)
    }

    #[test]
    /// OC-R-221, OC-R-223 — one boot is due after a connect, none after it was taken or accepted,
    /// and none without a connection.
    fn ut_boot_is_due_once_per_connection() {
        let t = Instant::now();
        let mut r = Registration::default();
        assert!(!r.take_due_boot(t));
        r.connected(t);
        assert!(r.take_due_boot(t));
        assert!(!r.take_due_boot(secs(t, 3600)));
        r.connected(t);
        r.answered(
            r.connection(),
            answer(RegistrationStatus::Accepted, Some(5)),
            t,
        );
        assert!(!r.take_due_boot(secs(t, 3600)));
        r.disconnected();
        r.connected(t);
        assert!(r.take_due_boot(t));
        r.connected(t);
        r.disconnected();
        assert!(!r.take_due_boot(secs(t, 3600)));
    }

    #[test]
    /// OC-R-222 — after `Pending` or `Rejected` the next boot is due after the answer's interval,
    /// or after 30 s without one.
    fn ut_deferred_boot_waits_for_the_interval() {
        use RegistrationStatus::{Pending, Rejected};
        let t = Instant::now();
        for status in [Pending, Rejected] {
            for (interval, wait) in [(Some(5), 5), (None, 30)] {
                let mut r = Registration::default();
                r.connected(t);
                assert!(r.take_due_boot(t));
                r.answered(r.connection(), answer(status, interval), t);
                assert!(!r.take_due_boot(secs(t, wait - 1)));
                assert!(r.take_due_boot(secs(t, wait)));
            }
        }
    }

    #[test]
    /// OC-E-110, OC-E-108 — a failed automatic boot is due again after 30 s and leaves the status.
    fn ut_failed_boot_is_due_after_30_s() {
        let t = Instant::now();
        for (first, label) in [
            (None, "None"),
            (Some(RegistrationStatus::Pending), "Pending"),
        ] {
            let mut r = Registration::default();
            r.connected(t);
            if let Some(status) = first {
                r.answered(r.connection(), answer(status, Some(1)), t);
            }
            assert!(r.take_due_boot(secs(t, 1)));
            r.boot_failed(r.connection(), t);
            assert_eq!(r.label(), label);
            assert!(!r.take_due_boot(secs(t, 29)));
            assert!(r.take_due_boot(secs(t, 30)));
        }
    }

    #[test]
    /// OC-R-223 — a late failure sets no boot time after `Accepted` or for an earlier connection,
    /// and does not move a boot time already set.
    fn ut_boot_failure_respects_a_newer_answer() {
        let t = Instant::now();
        let mut r = Registration::default();
        r.connected(t);
        assert!(r.take_due_boot(t));
        r.answered(
            r.connection(),
            answer(RegistrationStatus::Accepted, None),
            t,
        );
        r.boot_failed(r.connection(), t);
        assert!(!r.take_due_boot(secs(t, 3600)));

        let old = r.connection();
        r.disconnected();
        r.connected(t);
        assert!(r.take_due_boot(t));
        r.boot_failed(old, t);
        assert!(!r.take_due_boot(secs(t, 3600)));

        r.answered(
            r.connection(),
            answer(RegistrationStatus::Pending, Some(5)),
            t,
        );
        r.boot_failed(r.connection(), t);
        assert!(r.take_due_boot(secs(t, 5)));
    }

    #[test]
    fn ut_huge_interval_does_not_panic() {
        let t = Instant::now();
        let mut r = Registration::default();
        r.connected(t);
        assert!(r.take_due_boot(t));
        r.answered(
            r.connection(),
            answer(RegistrationStatus::Pending, Some(u64::MAX)),
            t,
        );
        assert!(!r.take_due_boot(secs(t, 3600)));
    }
}
