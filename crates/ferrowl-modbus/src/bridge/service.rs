use crate::LogFn;
use crate::bridge::{UnitIdFilter, downstream::DownstreamHandle};
use crate::log::Level;
use crate::tcp::tls::ClientStream;
use rust_modbus::{
    Ascii, ClientFraming, ClientTransport, Connection, ExceptionCode, FrameTransport, RequestPdu,
    ResponsePdu, Rtu, RtuOverTcp, SerialStream, Service, Tcp, UnitId,
};

/// The upstream-facing `Service`: applies BR-R-015's filter, then forwards to the
/// downstream link and relays its answer verbatim (BR-R-007).
pub(crate) struct BridgeService<S, F, L> {
    downstream: DownstreamHandle<S, F>,
    unit_filter: Option<UnitIdFilter>,
    relay_log: L,
    upstream_log: L,
}

impl<S, F, L> BridgeService<S, F, L> {
    pub(crate) fn new(
        downstream: DownstreamHandle<S, F>,
        unit_filter: Option<UnitIdFilter>,
        relay_log: L,
        upstream_log: L,
    ) -> Self {
        Self {
            downstream,
            unit_filter,
            relay_log,
            upstream_log,
        }
    }
}

// `Service::on_request`'s trait-declared return type is `impl Future<..> + Send`, and
// `rust_modbus::ClientTransport<F>`'s own methods return a bare `impl Future<..>` with no
// `+ Send` — so an `impl<S, F, L> Service for BridgeService<S, F, L>` block generic over an
// *arbitrary* `S: ClientTransport<F>` can never prove that bound abstractly (a trait impl's
// obligations are checked once, for all valid substitutions of its own generic parameters,
// unlike an ordinary generic function whose Send-ness is only checked lazily per call site).
// The forwarding logic itself stays generic (`forward_and_relay`, an ordinary async fn, whose
// Send-ness *is* resolved per monomorphized call site); only the trait impl is written once
// per concrete transport this crate actually drives a `BridgeService` over — the two
// production shapes (TCP, RTU) plus, in this module's own tests, an in-memory duplex link.
async fn forward_and_relay<S, F, L>(
    downstream: &DownstreamHandle<S, F>,
    unit_filter: &Option<UnitIdFilter>,
    log: &L,
    unit: UnitId,
    request: RequestPdu,
) -> Result<Option<ResponsePdu>, ExceptionCode>
where
    S: ClientTransport<F> + Send + 'static,
    F: ClientFraming + Send + 'static,
    L: LogFn + Clone,
{
    // BR-R-015 — an unlisted unit id is ignored entirely: no forward, no answer.
    if let Some(filter) = unit_filter
        && !filter.allows(unit)
    {
        return Ok(None);
    }
    log.invoke(
        Level::Info,
        format!("relaying request for unit {unit} downstream."),
    )
    .await;
    let result = downstream.forward(unit, request).await;
    if let Err(e) = &result {
        log.invoke(
            Level::Error,
            format!(
                "{} request for unit {unit} answered with a gateway exception: {e:?}.",
                crate::bridge::downstream::ERROR_PREFIX
            ),
        )
        .await;
    }
    result
}

impl<L> Service for BridgeService<FrameTransport<ClientStream, Tcp>, Tcp, L>
where
    L: LogFn + Clone + Send + Sync + 'static,
{
    async fn on_accept_error(&self, error: &rust_modbus::Error) -> rust_modbus::AcceptErrorAction {
        crate::server_core::on_listener_accept_error(&self.upstream_log, error).await
    }

    async fn on_request(
        &self,
        _conn: &Connection,
        unit: UnitId,
        request: RequestPdu,
    ) -> Result<Option<ResponsePdu>, ExceptionCode> {
        forward_and_relay(
            &self.downstream,
            &self.unit_filter,
            &self.relay_log,
            unit,
            request,
        )
        .await
    }
}

impl<L> Service for BridgeService<FrameTransport<ClientStream, RtuOverTcp>, RtuOverTcp, L>
where
    L: LogFn + Clone + Send + Sync + 'static,
{
    async fn on_accept_error(&self, error: &rust_modbus::Error) -> rust_modbus::AcceptErrorAction {
        crate::server_core::on_listener_accept_error(&self.upstream_log, error).await
    }

    async fn on_request(
        &self,
        _conn: &Connection,
        unit: UnitId,
        request: RequestPdu,
    ) -> Result<Option<ResponsePdu>, ExceptionCode> {
        forward_and_relay(
            &self.downstream,
            &self.unit_filter,
            &self.relay_log,
            unit,
            request,
        )
        .await
    }
}

impl<L> Service for BridgeService<FrameTransport<ClientStream, Ascii>, Ascii, L>
where
    L: LogFn + Clone + Send + Sync + 'static,
{
    async fn on_accept_error(&self, error: &rust_modbus::Error) -> rust_modbus::AcceptErrorAction {
        crate::server_core::on_listener_accept_error(&self.upstream_log, error).await
    }

    async fn on_request(
        &self,
        _conn: &Connection,
        unit: UnitId,
        request: RequestPdu,
    ) -> Result<Option<ResponsePdu>, ExceptionCode> {
        forward_and_relay(
            &self.downstream,
            &self.unit_filter,
            &self.relay_log,
            unit,
            request,
        )
        .await
    }
}

impl<L> Service for BridgeService<FrameTransport<SerialStream, Rtu>, Rtu, L>
where
    L: LogFn + Clone + Send + Sync + 'static,
{
    async fn on_accept_error(&self, error: &rust_modbus::Error) -> rust_modbus::AcceptErrorAction {
        crate::server_core::on_listener_accept_error(&self.upstream_log, error).await
    }

    async fn on_request(
        &self,
        _conn: &Connection,
        unit: UnitId,
        request: RequestPdu,
    ) -> Result<Option<ResponsePdu>, ExceptionCode> {
        forward_and_relay(
            &self.downstream,
            &self.unit_filter,
            &self.relay_log,
            unit,
            request,
        )
        .await
    }
}

#[cfg(test)]
impl<L> Service for BridgeService<FrameTransport<tokio::io::DuplexStream, Rtu>, Rtu, L>
where
    L: LogFn + Clone + Send + Sync + 'static,
{
    async fn on_accept_error(&self, error: &rust_modbus::Error) -> rust_modbus::AcceptErrorAction {
        crate::server_core::on_listener_accept_error(&self.upstream_log, error).await
    }

    async fn on_request(
        &self,
        _conn: &Connection,
        unit: UnitId,
        request: RequestPdu,
    ) -> Result<Option<ResponsePdu>, ExceptionCode> {
        forward_and_relay(
            &self.downstream,
            &self.unit_filter,
            &self.relay_log,
            unit,
            request,
        )
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rust_modbus::{
        Address, Client as RmClient, Framing, Quantity, RegisterValue, Server as ModbusServer,
    };
    use std::sync::Arc;
    use std::time::Duration;
    use tokio::io::{AsyncReadExt, AsyncWriteExt, DuplexStream};

    /// A `LogFn` that records every line into a shared buffer for assertions.
    type Lines = Arc<parking_lot::Mutex<Vec<(crate::Level, String)>>>;

    fn recording_log() -> (impl LogFn + Clone, Lines) {
        let lines = Arc::new(parking_lot::Mutex::new(Vec::<(crate::Level, String)>::new()));
        let sink = lines.clone();
        let log = move |level: crate::Level, s: String| {
            let sink = sink.clone();
            async move {
                sink.lock().push((level, s));
            }
        };
        (log, lines)
    }

    /// A downstream handle whose connect closure builds a `Client` over one end of a duplex
    /// link with a fixed responder driving the other end.
    fn downstream_with_fixed_responder(
        expected: ResponsePdu,
        log: impl LogFn + Clone + 'static,
    ) -> DownstreamHandle<FrameTransport<DuplexStream, Rtu>, Rtu> {
        let (client_end, mut peer) = tokio::io::duplex(256);
        let mut client_end = Some(client_end);
        let handle = DownstreamHandle::spawn(
            move || {
                let client_end = client_end.take();
                async move {
                    Ok(rust_modbus::Client::new(FrameTransport::<_, Rtu>::new(
                        client_end.expect("connect called once"),
                    )))
                }
            },
            true,
            log,
        );
        tokio::spawn(async move {
            let mut buf = [0u8; 64];
            loop {
                match peer.read(&mut buf).await {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        let (header, _req) = Rtu::decode_request(&buf[..n]).unwrap();
                        let frame = Rtu::encode_response(&header, &expected).unwrap();
                        if peer.write_all(&frame).await.is_err() {
                            break;
                        }
                    }
                }
            }
        });
        handle
    }

    /// BR-R-007, BR-R-032 — a `BridgeService` forwards an upstream request downstream and relays
    /// the downstream response back to the upstream client unmodified, logging the relayed
    /// request at Info.
    #[tokio::test]
    async fn ut_service_forwards_and_relays_response_unmodified() {
        let expected = ResponsePdu::ReadHoldingRegisters {
            registers: vec![RegisterValue(99)],
        };
        let (log, lines) = recording_log();
        let downstream = downstream_with_fixed_responder(expected.clone(), log.clone());
        tokio::time::sleep(Duration::from_millis(20)).await;

        let service = BridgeService::new(downstream, None, log.clone(), log);

        let (server_end, client_end) = tokio::io::duplex(256);
        let modbus = ModbusServer::new(service);
        let handle = modbus.handle();
        let serving = tokio::spawn(modbus.serve_link(FrameTransport::<_, Rtu>::new(server_end)));

        let mut client: RmClient<_, Rtu> = RmClient::new(FrameTransport::new(client_end));
        let registers = client
            .read_holding_registers(UnitId(1), Address(0), Quantity(1))
            .await
            .unwrap();
        assert_eq!(registers, vec![RegisterValue(99)]);
        assert!(lines.lock().iter().any(|(level, l)| {
            *level == crate::Level::Info && l.contains("relaying request for unit 1")
        }));

        handle.shutdown().await;
        let _ = serving.await;
    }

    /// BR-R-015 — a unit id not on the filter's allow-list is ignored entirely: no downstream
    /// forward, no upstream response.
    #[tokio::test]
    async fn ut_service_unit_ids_filter_ignores_unlisted_unit_with_no_response() {
        let expected = ResponsePdu::ReadHoldingRegisters {
            registers: vec![RegisterValue(1)],
        };
        let (log, _lines) = recording_log();
        let downstream = downstream_with_fixed_responder(expected, log.clone());
        tokio::time::sleep(Duration::from_millis(20)).await;

        let filter = UnitIdFilter::parse("1").unwrap();
        let service = BridgeService::new(downstream, Some(filter), log.clone(), log);

        let (server_end, client_end) = tokio::io::duplex(256);
        let modbus = ModbusServer::new(service);
        let handle = modbus.handle();
        let serving = tokio::spawn(modbus.serve_link(FrameTransport::<_, Rtu>::new(server_end)));

        let mut client: RmClient<_, Rtu> = RmClient::new(FrameTransport::new(client_end));
        let result = tokio::time::timeout(
            Duration::from_millis(150),
            client.read_holding_registers(UnitId(2), Address(0), Quantity(1)),
        )
        .await;
        assert!(
            result.is_err(),
            "expected no response for an unlisted unit id, got {result:?}"
        );

        handle.shutdown().await;
        let _ = serving.await;
    }

    /// BR-R-027 — with no filter set, every unit id is forwarded (the no-filter default).
    #[tokio::test]
    async fn ut_service_no_filter_forwards_every_unit_id() {
        let expected = ResponsePdu::ReadHoldingRegisters {
            registers: vec![RegisterValue(7)],
        };
        let (log, _lines) = recording_log();
        let downstream = downstream_with_fixed_responder(expected.clone(), log.clone());
        tokio::time::sleep(Duration::from_millis(20)).await;

        let service = BridgeService::new(downstream, None, log.clone(), log);

        let (server_end, client_end) = tokio::io::duplex(256);
        let modbus = ModbusServer::new(service);
        let handle = modbus.handle();
        let serving = tokio::spawn(modbus.serve_link(FrameTransport::<_, Rtu>::new(server_end)));

        let mut client: RmClient<_, Rtu> = RmClient::new(FrameTransport::new(client_end));
        for unit in [1u8, 2] {
            let registers = client
                .read_holding_registers(UnitId(unit), Address(0), Quantity(1))
                .await
                .unwrap();
            assert_eq!(registers, vec![RegisterValue(7)]);
        }

        handle.shutdown().await;
        let _ = serving.await;
    }

    /// BR-R-012, BR-R-026, BR-R-033 — a downstream gateway exception is logged at Error with
    /// the `[bridge]` prefix, naming the unit id, as the bridge's own line.
    #[tokio::test]
    async fn ut_service_gateway_exception_logged_with_bridge_prefix() {
        let (log, lines) = recording_log();
        let (upstream_log, upstream_lines) = recording_log();
        let downstream: DownstreamHandle<FrameTransport<DuplexStream, Rtu>, Rtu> =
            DownstreamHandle::spawn(
                || async {
                    std::future::pending::<
                        Result<
                            rust_modbus::Client<FrameTransport<DuplexStream, Rtu>, Rtu>,
                            crate::Error,
                        >,
                    >()
                    .await
                },
                true,
                log.clone(),
            );

        let service = BridgeService::new(downstream, None, log, upstream_log);

        let (server_end, client_end) = tokio::io::duplex(256);
        let modbus = ModbusServer::new(service);
        let handle = modbus.handle();
        let serving = tokio::spawn(modbus.serve_link(FrameTransport::<_, Rtu>::new(server_end)));

        let mut client: RmClient<_, Rtu> = RmClient::new(FrameTransport::new(client_end));
        let result = client
            .read_holding_registers(UnitId(1), Address(0), Quantity(1))
            .await;
        assert!(result.is_err());

        assert!(
            lines
                .lock()
                .iter()
                .any(|(level, l)| *level == crate::Level::Error
                    && l.starts_with(crate::bridge::ERROR_PREFIX)
                    && l.contains("unit 1")),
            "expected a [bridge]-prefixed line naming the unit id: {:?}",
            lines.lock()
        );

        assert!(
            upstream_lines.lock().is_empty(),
            "{:?}",
            upstream_lines.lock()
        );

        handle.shutdown().await;
        let _ = serving.await;
    }

    /// BR-E-012, BR-R-033 — a Modbus exception response from the downstream device is relayed
    /// upstream unchanged and emits no failure line; only the Info relaying line is logged.
    #[tokio::test]
    async fn ut_downstream_exception_relayed_without_line() {
        let exception = ResponsePdu::Exception(rust_modbus::ExceptionResponse {
            function: rust_modbus::FunctionCode::ReadHoldingRegisters,
            exception: ExceptionCode::IllegalDataAddress,
        });
        let (log, lines) = recording_log();
        let downstream = downstream_with_fixed_responder(exception, log.clone());
        tokio::time::sleep(Duration::from_millis(20)).await;
        let service = BridgeService::new(downstream, None, log.clone(), log);

        let (server_end, client_end) = tokio::io::duplex(256);
        let modbus = ModbusServer::new(service);
        let handle = modbus.handle();
        let serving = tokio::spawn(modbus.serve_link(FrameTransport::<_, Rtu>::new(server_end)));

        let mut client: RmClient<_, Rtu> = RmClient::new(FrameTransport::new(client_end));
        let result = client
            .read_holding_registers(UnitId(1), Address(0), Quantity(1))
            .await;
        assert!(
            format!("{result:?}").contains("IllegalDataAddress"),
            "the downstream exception reaches the upstream client unchanged: {result:?}"
        );

        let logged = lines.lock().clone();
        assert!(
            logged
                .iter()
                .all(|(level, l)| *level == crate::Level::Info && !l.contains("gateway exception")),
            "only the relaying line is logged: {logged:?}"
        );
        assert!(!logged.is_empty());

        handle.shutdown().await;
        let _ = serving.await;
    }

    /// MB-R-281, MB-R-283, BR-R-026, BR-R-031, BR-R-034 — every `BridgeService` impl answers a transient
    /// upstream `accept()` error with a Warning and `Continue`, and a fatal or unclassified one
    /// with `Stop`; an impl lacking the hook would answer the upstream default `Stop` for both.
    #[tokio::test]
    async fn ut_bridge_accept_error_policy() {
        use rust_modbus::{AcceptErrorAction, Service};

        #[cfg(target_os = "linux")]
        const TRANSIENT_CODE: i32 = 103;
        #[cfg(target_os = "macos")]
        const TRANSIENT_CODE: i32 = 53;
        #[cfg(windows)]
        const TRANSIENT_CODE: i32 = 10053;
        let transient = rust_modbus::Error::Io {
            kind: std::io::ErrorKind::ConnectionAborted,
            raw_os_error: Some(TRANSIENT_CODE),
        };
        let fatal = rust_modbus::Error::Io {
            kind: std::io::ErrorKind::Other,
            raw_os_error: None,
        };

        macro_rules! check {
            ($stream:ty, $framing:ty) => {{
                let (relay_log, relay_lines) = recording_log();
                let (upstream_log, upstream_lines) = recording_log();
                let downstream: DownstreamHandle<FrameTransport<$stream, $framing>, $framing> =
                    DownstreamHandle::spawn(
                        || async {
                            std::future::pending::<
                                Result<
                                    rust_modbus::Client<
                                        FrameTransport<$stream, $framing>,
                                        $framing,
                                    >,
                                    crate::Error,
                                >,
                            >()
                            .await
                        },
                        true,
                        relay_log.clone(),
                    );
                let service = BridgeService::new(downstream, None, relay_log, upstream_log);
                assert_eq!(
                    service.on_accept_error(&transient).await,
                    AcceptErrorAction::Continue
                );
                assert_eq!(
                    service.on_accept_error(&fatal).await,
                    AcceptErrorAction::Stop
                );
                let logged = upstream_lines.lock().clone();
                assert_eq!(logged.len(), 1, "{logged:?}");
                assert_eq!(logged[0].0, crate::Level::Warning);
                assert!(relay_lines.lock().is_empty(), "{:?}", relay_lines.lock());
            }};
        }
        check!(ClientStream, Tcp);
        check!(ClientStream, RtuOverTcp);
        check!(ClientStream, Ascii);
        check!(SerialStream, Rtu);
        check!(DuplexStream, Rtu);
    }
}
