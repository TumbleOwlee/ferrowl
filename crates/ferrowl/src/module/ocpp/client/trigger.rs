//! What a `TriggerMessage` asks the charging station to send after its answer.

use crate::module::ocpp::client::view::{ClientState, ClientVersion};
use crate::module::ocpp::config::device::ConnectorRef;

/// One message a `TriggerMessage` requests.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TriggeredMessage {
    BootNotification,
    Heartbeat,
    MeterValues(ConnectorRef),
    StatusNotification(ConnectorRef),
    /// 2.x only. The ID alone finds the connector that holds the transaction.
    TransactionEvent {
        transaction_id: String,
    },
}

impl TriggeredMessage {
    /// The connectors a trigger covers, in list order. An absent id or `0` names none.
    pub(crate) fn targets<V: ClientVersion>(
        s: &V::Cs,
        evse: Option<i64>,
        connector: Option<i64>,
    ) -> Vec<ConnectorRef> {
        let evse = evse.filter(|&e| e != 0);
        let connector = connector.filter(|&c| c != 0);
        (0..s.connector_count())
            .map(|i| V::connector_ref(s, i))
            .filter(|r| match evse {
                Some(e) => r.evse == Some(e) && connector.is_none_or(|c| r.connector == c),
                // In 2.x a connector id means nothing without its EVSE.
                None => r.evse.is_some() || connector.is_none_or(|c| r.connector == c),
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::module::ocpp::client::v1_6::state::CsState as CsState16;
    use crate::module::ocpp::client::v2_0_1::state::CsState as CsState2x;
    use ferrowl_ocpp::{V1_6, V2_0_1};

    fn pairs(refs: Vec<ConnectorRef>) -> Vec<(Option<i64>, i64)> {
        refs.into_iter().map(|r| (r.evse, r.connector)).collect()
    }

    #[test]
    /// OC-R-231, OC-R-232, OC-E-117 — a named 1.6 connector is covered alone, none or `0` covers
    /// every connector in list order.
    fn ut_targets_1_6() {
        let mut s = CsState16::default();
        s.connectors.clear();
        s.add_connector(1);
        s.add_connector(2);
        let targets = |c| pairs(TriggeredMessage::targets::<V1_6>(&s, None, c));

        assert_eq!(targets(Some(2)), [(None, 2)]);
        assert_eq!(targets(None), [(None, 1), (None, 2)]);
        assert_eq!(targets(Some(0)), [(None, 1), (None, 2)]);
    }

    #[test]
    /// OC-R-231, OC-R-232, OC-R-244, OC-E-117 — a 2.x trigger covers the named connector, the named
    /// EVSE, or every connector when it names no EVSE.
    fn ut_targets_2x() {
        let mut s = CsState2x::default();
        s.connectors.clear();
        s.add_connector(1, 1);
        s.add_connector(1, 2);
        s.add_connector(2, 3);
        let targets = |e, c| pairs(TriggeredMessage::targets::<V2_0_1>(&s, e, c));
        let all = [(Some(1), 1), (Some(1), 2), (Some(2), 3)];

        assert_eq!(targets(None, None), all);
        assert_eq!(targets(Some(1), None), [(Some(1), 1), (Some(1), 2)]);
        assert_eq!(targets(Some(1), Some(2)), [(Some(1), 2)]);
        assert_eq!(targets(Some(0), None), all);
        assert_eq!(targets(Some(0), Some(3)), all);
        assert_eq!(targets(Some(1), Some(0)), [(Some(1), 1), (Some(1), 2)]);
        assert_eq!(targets(Some(1), Some(9)), []);
    }
}
