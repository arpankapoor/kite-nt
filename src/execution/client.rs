use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Context;
use async_trait::async_trait;
use nautilus_common::cache::{Cache, OrderRef};
use nautilus_common::clients::ExecutionClient;
use nautilus_common::live::sender::EventSender;
use nautilus_common::live::{get_data_event_sender, get_exec_event_sender};
use nautilus_common::messages::execution::{
    BatchCancelOrders, CancelAllOrders, CancelOrder, GenerateFillReports,
    GenerateOrderStatusReport, GenerateOrderStatusReports, GeneratePositionStatusReports,
    ModifyOrder, QueryAccount, QueryOrder, SubmitOrder, SubmitOrderList,
};
use nautilus_common::messages::{DataEvent, ExecutionEvent};
use nautilus_core::time::get_atomic_clock_realtime;
use nautilus_core::{Params, UUID4, UnixNanos};
use nautilus_live::execution::failure::CommandFailure;
use nautilus_live::task::TaskRef;
use nautilus_live::{ExecutionClientCore, ExecutionEventEmitter};
use nautilus_model::accounts::AccountAny;
use nautilus_model::enums::{OmsType, OrderType, PositionSide, TimeInForce};
use nautilus_model::events::OrderDeniedReason;
use nautilus_model::identifiers::{
    AccountId, ClientId, ClientOrderId, InstrumentId, Venue, VenueOrderId,
};
use nautilus_model::instruments::{Instrument, InstrumentAny};
use nautilus_model::orders::{Order, OrderAny};
use nautilus_model::reports::{FillReport, OrderStatusReport, PositionStatusReport};
use nautilus_model::types::{AccountBalance, MarginBalance, Quantity};
use rust_decimal::Decimal;
use tokio_stream::StreamExt;
use tokio_stream::wrappers::UnboundedReceiverStream;

use crate::common::consts::INDIA_TIME_ZONE;
use crate::common::parse::parse_instrument_id;
use crate::common::tasks::{ClientTasks, combine_disconnect_results, ws_stream_is_running};
use crate::config::KiteExecutionClientConfig;
use crate::execution::charges::{KiteChargesError, fill_commission};
use crate::execution::models::{
    ExecutionMarket, KiteOrderRecord, KiteOrderUpdate, KiteOrderVariety, KitePlaceOrderRequest,
    KiteTradeRecord,
};
use crate::execution::parse::{
    KiteExecutionParseError, parse_account_state, parse_fill_report, parse_holding_status_report,
    parse_kite_product, parse_modify_order_request, parse_order_status_report,
    parse_order_update_report, parse_place_order_request, parse_position_status_report,
    parse_tagged_order_report,
};
use crate::http::client::{KiteCommandError, KiteHttpClient};
use crate::http::error::KiteException;
use crate::http::models::{KiteHolding, KitePositions, KiteUserMargins};
use crate::instruments::{
    KiteInstrumentStore, exact_instrument_filter, load_instruments, validate_loaded_instruments,
};
use crate::websocket::client::KiteWsClient;
use crate::websocket::messages::KiteWsExecutionEvent;

const ACCOUNT_REGISTRATION_TIMEOUT: Duration = Duration::from_secs(30);
const ACCOUNT_REGISTRATION_POLL_INTERVAL: Duration = Duration::from_millis(10);
const ORDER_TRADES_RETRY_DELAY: Duration = Duration::from_millis(250);

pub(crate) struct KiteExecutionClient {
    core: ExecutionClientCore,
    emitter: ExecutionEventEmitter,
    data_sender: EventSender<DataEvent>,
    http_client: KiteHttpClient,
    ws_client: KiteWsClient,
    tasks: ClientTasks,
    ws_stream_task: Option<TaskRef>,
    instruments: Arc<HashMap<InstrumentId, InstrumentAny>>,
    instrument_store: Option<Arc<dyn KiteInstrumentStore>>,
    instrument_universe: Vec<InstrumentId>,
}

impl KiteExecutionClient {
    pub(crate) fn new(core: ExecutionClientCore, config: KiteExecutionClientConfig) -> Self {
        let emitter = ExecutionEventEmitter::new(
            get_atomic_clock_realtime(),
            core.trader_id,
            core.account_id,
            core.account_type,
            core.base_currency,
        );
        Self {
            core,
            emitter,
            data_sender: get_data_event_sender(),
            http_client: config.http_client,
            ws_client: config.ws_client,
            tasks: ClientTasks::new(),
            ws_stream_task: None,
            instruments: Arc::new(HashMap::new()),
            instrument_store: config.instrument_store,
            instrument_universe: config.instrument_universe,
        }
    }

    pub(crate) fn set_exec_event_sender(&mut self, sender: EventSender<ExecutionEvent>) {
        self.emitter.set_sender(sender);
    }

    async fn load_execution_instruments(
        &mut self,
        positions: &KitePositions,
        holdings: &[KiteHolding],
        orders: &[KiteOrderRecord],
    ) -> anyhow::Result<()> {
        let configured = self.instrument_universe.len();
        let open_positions = positions
            .net
            .iter()
            .filter(|position| position.quantity != 0)
            .count();
        let mut instrument_universe = self
            .instrument_universe
            .iter()
            .copied()
            .collect::<HashSet<_>>();
        // Load instruments even for zero quantities so a restart can report positions closed today.
        for position in &positions.net {
            instrument_universe.insert(parse_instrument_id(
                &position.exchange,
                &position.trading_symbol,
            )?);
        }
        for holding in holdings {
            instrument_universe.insert(parse_instrument_id(
                &holding.exchange,
                &holding.trading_symbol,
            )?);
        }
        for order in orders {
            instrument_universe
                .insert(parse_instrument_id(&order.exchange, &order.trading_symbol)?);
        }

        let requested = instrument_universe.len();
        let filter = exact_instrument_filter(instrument_universe.iter().copied());
        let instruments = load_instruments(
            &self.http_client,
            self.instrument_store.as_deref(),
            Some(&filter),
        )
        .await?;
        validate_loaded_instruments(&instrument_universe, &instruments)?;
        let loaded = instruments.len();
        let instruments: Arc<HashMap<InstrumentId, InstrumentAny>> = Arc::new(
            instruments
                .into_iter()
                .map(|instrument| (instrument.id(), instrument))
                .collect(),
        );
        for instrument in instruments.values() {
            self.data_sender
                .send(DataEvent::Data(instrument.clone().into()))?;
        }
        self.instruments = instruments;
        self.core.set_instruments_initialized();
        tracing::info!(
            configured,
            holdings = holdings.len(),
            orders = orders.len(),
            open_positions,
            requested,
            loaded,
            "Loaded Kite execution instruments",
        );
        Ok(())
    }

    fn spawn_ws_stream(
        &mut self,
        stream: UnboundedReceiverStream<KiteWsExecutionEvent>,
    ) -> anyhow::Result<()> {
        let future = run_ws_stream(
            stream,
            self.http_client.clone(),
            Arc::clone(&self.instruments),
            self.core.account_id,
            self.emitter.clone(),
        );
        self.ws_stream_task = Some(self.tasks.session.spawn_named(
            "Kite execution WebSocket",
            async move {
                if let Err(error) = future.await {
                    tracing::warn!(%error, "Kite execution WebSocket stream failed");
                }
            },
        )?);
        Ok(())
    }

    fn spawn_command<F>(&self, description: &'static str, future: F)
    where
        F: Future<Output = ()> + Send + 'static,
    {
        if let Err(error) = self.tasks.command.spawn(future) {
            tracing::warn!(%error, "Skipping Kite {description} after shutdown began");
        }
    }

    async fn await_account_registered(&self) -> anyhow::Result<()> {
        let account_id = self.core.account_id;
        tokio::time::timeout(ACCOUNT_REGISTRATION_TIMEOUT, async {
            while self.core.cache().account(&account_id).is_none() {
                tokio::time::sleep(ACCOUNT_REGISTRATION_POLL_INTERVAL).await;
            }
        })
        .await
        .map_err(|_| {
            anyhow::anyhow!(
                "timed out waiting for Kite account {account_id} to be registered in the cache"
            )
        })
    }

    fn dispatch_order_submit(&self, order: OrderAny, params: Option<&Params>, ts_init: UnixNanos) {
        if order.is_closed() {
            tracing::warn!(client_order_id = %order.client_order_id(), "Cannot submit closed Kite order");
            return;
        }

        let instrument = self.instruments.get(&order.instrument_id());
        let request = match validate_order(&order, instrument, params, ts_init) {
            Ok(request) => request,
            Err(reason) => {
                self.emitter.emit_order_denied(&order, &reason.to_string());
                return;
            }
        };

        self.emitter.emit_order_submitted(&order);
        let http_client = self.http_client.clone();
        let emitter = self.emitter.clone();
        self.spawn_command("order submission", async move {
            match http_client
                .place_order(KiteOrderVariety::Regular, &request)
                .await
            {
                Ok(data) if data.children.is_empty() => {
                    match VenueOrderId::new_checked(&data.order_id) {
                        Ok(venue_order_id) => emitter.emit_order_accepted(
                            &order,
                            venue_order_id,
                            get_atomic_clock_realtime().get_time_ns(),
                        ),
                        Err(error) => tracing::error!(
                            %error,
                            client_order_id = %order.client_order_id(),
                            "Kite accepted an order with an invalid order ID; outcome remains unresolved",
                        ),
                    }
                }
                Ok(data) => tracing::error!(
                    client_order_id = %order.client_order_id(),
                    children = data.children.len(),
                    "Kite unexpectedly returned autoslice results for a regular order; outcome remains unresolved",
                ),
                Err(error) => match classify_command_failure(&error) {
                    CommandFailure::NotSent(reason)
                    | CommandFailure::VenueRejected(reason) => emitter.emit_order_rejected(
                        &order,
                        &reason,
                        get_atomic_clock_realtime().get_time_ns(),
                        false,
                    ),
                    CommandFailure::Ambiguous(_) => tracing::warn!(
                        %error,
                        client_order_id = %order.client_order_id(),
                        "Kite order submission outcome is unknown; leaving order in flight",
                    ),
                },
            }
        });
    }

    fn dispatch_order_cancel(
        &self,
        order: OrderAny,
        venue_order_id: VenueOrderId,
        command_id: UUID4,
    ) {
        let http_client = self.http_client.clone();
        let emitter = self.emitter.clone();
        self.spawn_command("order cancellation", async move {
            match http_client
                .cancel_order(KiteOrderVariety::Regular, venue_order_id.as_str(), None)
                .await
            {
                Ok(returned_order_id) if returned_order_id == venue_order_id.as_str() => {
                    tracing::debug!(
                        %venue_order_id,
                        client_order_id = %order.client_order_id(),
                        "Kite accepted order cancellation",
                    );
                }
                Ok(returned_order_id) => tracing::warn!(
                    %venue_order_id,
                    %returned_order_id,
                    client_order_id = %order.client_order_id(),
                    "Kite cancellation returned an unexpected order ID; outcome remains unresolved",
                ),
                Err(error) => match classify_command_failure(&error) {
                    CommandFailure::NotSent(reason) | CommandFailure::VenueRejected(reason) => {
                        emitter.emit_order_cancel_rejected(
                            &order,
                            Some(venue_order_id),
                            &reason,
                            get_atomic_clock_realtime().get_time_ns(),
                            Some(command_id),
                        );
                    }
                    CommandFailure::Ambiguous(_) => tracing::warn!(
                        %error,
                        %venue_order_id,
                        client_order_id = %order.client_order_id(),
                        "Kite order cancellation outcome is unknown; leaving cancellation pending",
                    ),
                },
            }
        });
    }
}

#[async_trait(?Send)]
impl ExecutionClient for KiteExecutionClient {
    fn is_connected(&self) -> bool {
        self.core.session_established() && ws_stream_is_running(self.ws_stream_task.as_ref())
    }

    fn client_id(&self) -> ClientId {
        self.core.client_id
    }

    fn account_id(&self) -> AccountId {
        self.core.account_id
    }

    fn venue(&self) -> Venue {
        self.core.venue
    }

    fn oms_type(&self) -> OmsType {
        self.core.oms_type
    }

    fn get_account(&self) -> Option<AccountAny> {
        self.core.cache().account_owned(&self.core.account_id)
    }

    fn retain_unresolved_submissions(&self) -> bool {
        true
    }

    fn requires_authoritative_fills(&self) -> bool {
        true
    }

    fn handles_order_venue(&self, venue: Venue) -> bool {
        ExecutionMarket::parse_exchange(venue.as_str()).is_some()
    }

    fn generate_account_state(
        &self,
        balances: Vec<AccountBalance>,
        margins: Vec<MarginBalance>,
        reported: bool,
        ts_event: UnixNanos,
        info: Option<Params>,
    ) -> anyhow::Result<()> {
        self.emitter
            .emit_account_state(balances, margins, reported, ts_event, info);
        Ok(())
    }

    fn start(&mut self) -> anyhow::Result<()> {
        if self.core.is_started() {
            return Ok(());
        }

        let sender = get_exec_event_sender();
        self.emitter.set_sender(sender);
        self.core.set_started();

        Ok(())
    }

    fn stop(&mut self) -> anyhow::Result<()> {
        if self.core.is_stopped() {
            return Ok(());
        }

        self.tasks.begin_shutdown();
        self.core.set_stopped();
        self.core.clear_session_established();

        Ok(())
    }

    async fn connect(&mut self) -> anyhow::Result<()> {
        if self.is_connected() {
            return Ok(());
        }
        if self.core.session_established() {
            tracing::warn!("Cleaning up terminated Kite execution stream before reconnecting");
            self.disconnect().await?;
        }
        self.tasks.prepare().await?;

        let (margins, positions, holdings, orders) = tokio::try_join!(
            self.http_client.get_user_margins(),
            self.http_client.get_positions(),
            self.http_client.get_holdings(),
            self.http_client.get_orders(),
        )?;
        self.load_execution_instruments(&positions, &holdings, &orders)
            .await?;
        emit_account_state(&margins, &self.emitter)?;
        self.await_account_registered().await?;
        let stream = self.ws_client.connect_execution().await?;
        if let Err(error) = self.spawn_ws_stream(stream) {
            if let Err(close_error) = self.ws_client.disconnect_execution().await {
                return Err(
                    error.context(format!("Kite WebSocket cleanup also failed: {close_error}"))
                );
            }
            return Err(error);
        }
        self.core.set_session_established();
        Ok(())
    }

    async fn disconnect(&mut self) -> anyhow::Result<()> {
        self.tasks.begin_shutdown();
        let close_result = self.ws_client.disconnect_execution().await;
        let tasks_result = self.tasks.finish_shutdown().await;
        self.ws_stream_task = None;
        self.core.clear_session_established();

        combine_disconnect_results(close_result, tasks_result)
    }

    fn submit_order(&self, cmd: SubmitOrder) -> anyhow::Result<()> {
        let order = self.core.get_order(&cmd.client_order_id)?;
        self.dispatch_order_submit(order, cmd.params.as_ref(), cmd.ts_init);
        Ok(())
    }

    fn submit_order_list(&self, cmd: SubmitOrderList) -> anyhow::Result<()> {
        for order in self.core.get_orders_for_list(&cmd.order_list)? {
            self.dispatch_order_submit(order, cmd.params.as_ref(), cmd.ts_init);
        }
        Ok(())
    }

    fn cancel_order(&self, cmd: CancelOrder) -> anyhow::Result<()> {
        let order = self.core.get_order(&cmd.client_order_id)?;
        if order.is_closed() {
            tracing::warn!(client_order_id = %cmd.client_order_id, "Cannot cancel closed Kite order");
            return Ok(());
        }

        let Some(venue_order_id) = cmd.venue_order_id.or_else(|| order.venue_order_id()) else {
            self.emitter.emit_order_cancel_denied(
                &order,
                "Kite cancellation requires a venue order ID",
                get_atomic_clock_realtime().get_time_ns(),
                Some(cmd.command_id),
            );
            return Ok(());
        };

        self.dispatch_order_cancel(order, venue_order_id, cmd.command_id);
        Ok(())
    }

    fn cancel_all_orders(&self, cmd: CancelAllOrders) -> anyhow::Result<()> {
        let cache = self.core.cache();
        for order in open_orders_for_cancel_all(&cache, self.core.account_id, &cmd) {
            let Some(venue_order_id) = order.venue_order_id() else {
                tracing::warn!(
                    client_order_id = %order.client_order_id(),
                    "Skipping Kite cancellation because the order has no venue order ID",
                );
                continue;
            };
            self.dispatch_order_cancel(order.cloned(), venue_order_id, cmd.command_id);
        }
        Ok(())
    }

    fn batch_cancel_orders(&self, cmd: BatchCancelOrders) -> anyhow::Result<()> {
        let cache = self.core.cache();
        for cancel in cmd.cancels {
            let Some(order) = cache.order_owned(&cancel.client_order_id) else {
                tracing::warn!(
                    client_order_id = %cancel.client_order_id,
                    "Skipping Kite cancellation because the order is absent from the cache",
                );
                continue;
            };
            if order.is_closed() {
                tracing::warn!(
                    client_order_id = %cancel.client_order_id,
                    "Cannot cancel closed Kite order",
                );
                continue;
            }

            let Some(venue_order_id) = cancel.venue_order_id.or_else(|| order.venue_order_id())
            else {
                self.emitter.emit_order_cancel_denied(
                    &order,
                    "Kite cancellation requires a venue order ID",
                    get_atomic_clock_realtime().get_time_ns(),
                    Some(cancel.command_id),
                );
                continue;
            };
            self.dispatch_order_cancel(order, venue_order_id, cancel.command_id);
        }
        Ok(())
    }

    fn query_account(&self, _cmd: QueryAccount) -> anyhow::Result<()> {
        let http_client = self.http_client.clone();
        let emitter = self.emitter.clone();
        self.spawn_command("account query", async move {
            if let Err(error) = refresh_account_state(&http_client, &emitter).await {
                tracing::error!(%error, "Failed to refresh Kite account state");
            }
        });
        Ok(())
    }

    fn query_order(&self, cmd: QueryOrder) -> anyhow::Result<()> {
        let venue_order_id = cmd.venue_order_id.or_else(|| {
            self.core
                .cache()
                .venue_order_id(&cmd.client_order_id)
                .copied()
        });
        let Some(instrument) = self.instruments.get(&cmd.instrument_id).cloned() else {
            tracing::warn!(
                instrument_id = %cmd.instrument_id,
                "Cannot query Kite order because its instrument is not loaded",
            );
            return Ok(());
        };

        let http_client = self.http_client.clone();
        let account_id = self.core.account_id;
        let emitter = self.emitter.clone();
        let Some(venue_order_id) = venue_order_id else {
            // The spawned task needs an owned order because the cache is local to the engine.
            let order = self.core.get_order(&cmd.client_order_id)?;
            self.spawn_command("tagged order query", async move {
                match lookup_tagged_order(
                    &http_client,
                    &order,
                    &instrument,
                    account_id,
                    cmd.ts_init,
                )
                .await
                {
                    Ok(Some(report)) => {
                        publish_order_report(report, &instrument, &http_client, &emitter).await;
                    }
                    Ok(None) => {
                        tracing::warn!(
                            client_order_id = %cmd.client_order_id,
                            "Kite order not found by tag",
                        );
                    }
                    Err(error) => {
                        tracing::warn!(
                            %error,
                            client_order_id = %cmd.client_order_id,
                            "Failed to recover Kite order by tag",
                        );
                    }
                }
            });
            return Ok(());
        };
        self.spawn_command("order query", async move {
            let history = match http_client.get_order_history(venue_order_id.as_str()).await {
                Ok(history) => history,
                Err(error) => {
                    tracing::error!(%error, %venue_order_id, "Failed to query Kite order");
                    return;
                }
            };
            let report = match history
                .iter()
                .map(|order| {
                    parse_order_status_report(
                        order,
                        &instrument,
                        account_id,
                        Some(cmd.client_order_id),
                        cmd.ts_init,
                    )
                })
                .collect::<Result<Vec<_>, _>>()
                .map(|reports| reports.into_iter().max_by_key(|report| report.ts_last))
            {
                Ok(report) => report,
                Err(error) => {
                    tracing::error!(%error, %venue_order_id, "Failed to parse Kite order history");
                    return;
                }
            };
            let Some(report) = report.filter(|report| {
                report.instrument_id == cmd.instrument_id
                    && report.client_order_id == Some(cmd.client_order_id)
                    && report.venue_order_id == venue_order_id
            }) else {
                tracing::warn!(
                    %venue_order_id,
                    client_order_id = %cmd.client_order_id,
                    "Kite order history did not match the query",
                );
                return;
            };
            emitter.send_order_status_report(report);
        });
        Ok(())
    }

    fn modify_order(&self, cmd: ModifyOrder) -> anyhow::Result<()> {
        let order = self.core.get_order(&cmd.client_order_id)?;
        if order.is_closed() {
            tracing::warn!(client_order_id = %cmd.client_order_id, "Cannot modify closed Kite order");
            return Ok(());
        }

        let Some(venue_order_id) = cmd.venue_order_id.or_else(|| order.venue_order_id()) else {
            self.emitter.emit_order_modify_denied(
                &order,
                "Kite modification requires a venue order ID",
                get_atomic_clock_realtime().get_time_ns(),
                Some(cmd.command_id),
            );
            return Ok(());
        };
        let Some(instrument) = self.instruments.get(&cmd.instrument_id) else {
            let reason = OrderDeniedReason::InstrumentNotFound {
                instrument_id: cmd.instrument_id,
            };
            self.emitter.emit_order_modify_denied(
                &order,
                &reason.to_string(),
                get_atomic_clock_realtime().get_time_ns(),
                Some(cmd.command_id),
            );
            return Ok(());
        };
        let request = match parse_modify_order_request(&cmd, instrument) {
            Ok(request) => request,
            Err(error) => {
                self.emitter.emit_order_modify_denied(
                    &order,
                    &error.to_string(),
                    get_atomic_clock_realtime().get_time_ns(),
                    Some(cmd.command_id),
                );
                return Ok(());
            }
        };

        let http_client = self.http_client.clone();
        let emitter = self.emitter.clone();
        self.spawn_command("order modification", async move {
            match http_client
                .modify_order(KiteOrderVariety::Regular, venue_order_id.as_str(), &request)
                .await
            {
                Ok(returned_order_id) if returned_order_id == venue_order_id.as_str() => {
                    tracing::debug!(
                        %venue_order_id,
                        client_order_id = %order.client_order_id(),
                        "Kite accepted order modification",
                    );
                }
                Ok(returned_order_id) => tracing::warn!(
                    %venue_order_id,
                    %returned_order_id,
                    client_order_id = %order.client_order_id(),
                    "Kite modification returned an unexpected order ID; outcome remains unresolved",
                ),
                Err(error) => match classify_command_failure(&error) {
                    CommandFailure::NotSent(reason) | CommandFailure::VenueRejected(reason) => {
                        emitter.emit_order_modify_rejected(
                            &order,
                            Some(venue_order_id),
                            &reason,
                            get_atomic_clock_realtime().get_time_ns(),
                            Some(cmd.command_id),
                        );
                    }
                    CommandFailure::Ambiguous(_) => tracing::warn!(
                        %error,
                        %venue_order_id,
                        client_order_id = %order.client_order_id(),
                        "Kite order modification outcome is unknown; leaving modification pending",
                    ),
                },
            }
        });
        Ok(())
    }

    async fn generate_order_status_report(
        &self,
        cmd: &GenerateOrderStatusReport,
    ) -> anyhow::Result<Option<OrderStatusReport>> {
        let venue_order_id = match (cmd.venue_order_id, cmd.client_order_id) {
            (Some(venue_order_id), _) => venue_order_id,
            (None, Some(client_order_id)) => {
                let cached_id = self.core.cache().venue_order_id(&client_order_id).copied();
                let Some(venue_order_id) = cached_id else {
                    let order = self.core.get_order(&client_order_id)?;
                    let instrument_id = cmd.instrument_id.unwrap_or_else(|| order.instrument_id());
                    let instrument = self.instruments.get(&instrument_id).with_context(|| {
                        format!("Kite instrument {instrument_id} is not loaded")
                    })?;
                    return lookup_tagged_order(
                        &self.http_client,
                        &order,
                        instrument,
                        self.core.account_id,
                        cmd.ts_init,
                    )
                    .await;
                };
                venue_order_id
            }
            (None, None) => anyhow::bail!(
                "Kite order status report requires a client or venue order identifier"
            ),
        };
        let history = self
            .http_client
            .get_order_history(venue_order_id.as_str())
            .await?;
        let cache = self.core.cache();
        let report = history
            .into_iter()
            .map(|order| {
                order_status_report(
                    &self.instruments,
                    &cache,
                    &order,
                    self.core.account_id,
                    cmd.ts_init,
                )
            })
            .collect::<anyhow::Result<Vec<_>>>()?
            .into_iter()
            .max_by_key(|report| report.ts_last)
            .filter(|report| {
                cmd.instrument_id
                    .is_none_or(|instrument_id| report.instrument_id == instrument_id)
                    && cmd.client_order_id.is_none_or(|client_order_id| {
                        report.client_order_id == Some(client_order_id)
                    })
                    && cmd
                        .venue_order_id
                        .is_none_or(|venue_order_id| report.venue_order_id == venue_order_id)
            });

        Ok(report)
    }

    async fn generate_order_status_reports(
        &self,
        cmd: &GenerateOrderStatusReports,
    ) -> anyhow::Result<Vec<OrderStatusReport>> {
        let orders = self.http_client.get_orders().await?;
        let cache = self.core.cache();
        orders
            .into_iter()
            .filter(|order| {
                cmd.instrument_id.is_none_or(|id| {
                    id.venue.as_str() == order.exchange.as_str()
                        && id.symbol.as_str() == order.trading_symbol.as_str()
                })
            })
            .map(|order| {
                order_status_report(
                    &self.instruments,
                    &cache,
                    &order,
                    self.core.account_id,
                    cmd.ts_init,
                )
            })
            .collect::<anyhow::Result<Vec<_>>>()
            .map(|mut reports| {
                reports.retain(|report| {
                    let is_active =
                        report.order_status.is_open() || report.order_status.is_inflight();
                    let matches_open_filter = if cmd.open_only { is_active } else { true };
                    let matches_time_range = if report.order_status.is_closed() {
                        cmd.start.is_none_or(|start| report.ts_last >= start)
                            && cmd.end.is_none_or(|end| report.ts_last <= end)
                    } else {
                        true
                    };

                    matches_open_filter && matches_time_range
                });
                reports
            })
    }

    async fn generate_fill_reports(
        &self,
        cmd: GenerateFillReports,
    ) -> anyhow::Result<Vec<FillReport>> {
        let trades = match cmd.venue_order_id.as_ref() {
            Some(order_id) => self.http_client.get_order_trades(order_id.as_str()).await?,
            None => self.http_client.get_trades().await?,
        };
        let cache = self.core.cache();
        reconcile_fills(
            trades,
            &cmd,
            &self.instruments,
            self.core.account_id,
            |order_id| cache.client_order_id(order_id).copied(),
        )
    }

    async fn generate_position_status_reports(
        &self,
        cmd: &GeneratePositionStatusReports,
    ) -> anyhow::Result<Vec<PositionStatusReport>> {
        let (positions, holdings) = tokio::try_join!(
            self.http_client.get_positions(),
            self.http_client.get_holdings(),
        )?;
        let mut reports = HashMap::<InstrumentId, PositionStatusReport>::new();
        let matches_instrument = |exchange: &str, symbol: &str| {
            cmd.instrument_id
                .is_none_or(|id| id.venue.as_str() == exchange && id.symbol.as_str() == symbol)
        };

        // Kite returns account-wide snapshots, so unrelated rows may reference unloaded instruments.
        for holding in holdings {
            if !matches_instrument(&holding.exchange, &holding.trading_symbol) {
                continue;
            }
            let instrument = instruments_get(
                &self.instruments,
                &holding.exchange,
                &holding.trading_symbol,
            )?;
            let report = parse_holding_status_report(
                &holding,
                instrument,
                self.core.account_id,
                cmd.ts_init,
            )?;
            merge_position_report(&mut reports, report)?;
        }
        for position in positions.net {
            if !matches_instrument(&position.exchange, &position.trading_symbol) {
                continue;
            }
            let instrument = instruments_get(
                &self.instruments,
                &position.exchange,
                &position.trading_symbol,
            )?;
            let report = parse_position_status_report(
                &position,
                instrument,
                self.core.account_id,
                cmd.ts_init,
            )?;
            merge_position_report(&mut reports, report)?;
        }

        let cache = self.core.cache();
        for position in cache.positions_open_refs(
            None,
            cmd.instrument_id.as_ref(),
            None,
            Some(&self.core.account_id),
            None,
        ) {
            if reports.contains_key(&position.instrument_id) {
                continue;
            }

            // Kite can drop closed positions overnight. Only infer flat after both snapshots succeed.
            reports.insert(
                position.instrument_id,
                PositionStatusReport::new(
                    self.core.account_id,
                    position.instrument_id,
                    PositionSide::Flat,
                    Quantity::zero(position.size_precision),
                    cmd.ts_init,
                    cmd.ts_init,
                    None,
                    None,
                    None,
                ),
            );
        }

        Ok(reports.into_values().collect())
    }
}

/// Validates a Nautilus order before emitting `OrderSubmitted` and builds its Kite request.
fn validate_order(
    order: &OrderAny,
    instrument: Option<&InstrumentAny>,
    params: Option<&Params>,
    ts_init: UnixNanos,
) -> Result<KitePlaceOrderRequest, OrderDeniedReason> {
    let Some(instrument) = instrument else {
        return Err(OrderDeniedReason::InstrumentNotFound {
            instrument_id: order.instrument_id(),
        });
    };
    let product =
        parse_kite_product(params).map_err(|error| OrderDeniedReason::ValidationFailed {
            detail: error.to_string(),
        })?;
    parse_place_order_request(order, instrument, product, ts_init)
        .map_err(|error| order_denied_reason(order, error))
}

fn order_denied_reason(order: &OrderAny, error: KiteExecutionParseError) -> OrderDeniedReason {
    if order.is_post_only() {
        return OrderDeniedReason::unsupported_post_only();
    }
    if order.is_reduce_only() {
        return OrderDeniedReason::UnsupportedReduceOnly;
    }
    if order.is_quote_quantity() {
        return OrderDeniedReason::unsupported_quote_quantity();
    }
    if order.contingency_type().is_some()
        || order.order_list_id().is_some()
        || order.parent_order_id().is_some()
    {
        return OrderDeniedReason::UnsupportedOrderList {
            detail: error.to_string(),
        };
    }
    match order.order_type() {
        OrderType::Market | OrderType::Limit | OrderType::StopMarket | OrderType::StopLimit => {}
        order_type => return OrderDeniedReason::UnsupportedOrderType { order_type },
    }
    match order.time_in_force() {
        TimeInForce::Day | TimeInForce::Ioc => {}
        TimeInForce::Gtd => {
            if order.expire_time().is_none() {
                return OrderDeniedReason::MissingExpireTime;
            }
        }
        time_in_force => return OrderDeniedReason::UnsupportedTimeInForce(time_in_force),
    }
    OrderDeniedReason::ValidationFailed {
        detail: error.to_string(),
    }
}

/// Returns the open orders matching a cancel-all command for this account.
///
/// Nautilus indexes orders by exchange (e.g. NSE), so filtering by the adapter venue
/// KITE would exclude them. The instrument ID already specifies the exchange.
fn open_orders_for_cancel_all<'a>(
    cache: &'a Cache,
    account_id: AccountId,
    cmd: &CancelAllOrders,
) -> Vec<OrderRef<'a>> {
    cache.orders_open_refs(
        None,
        Some(&cmd.instrument_id),
        Some(&cmd.strategy_id),
        Some(&account_id),
        cmd.order_side,
    )
}

fn reconcile_fills(
    mut trades: Vec<KiteTradeRecord>,
    cmd: &GenerateFillReports,
    instruments: &HashMap<InstrumentId, InstrumentAny>,
    account_id: AccountId,
    client_order_id: impl Fn(&VenueOrderId) -> Option<ClientOrderId>,
) -> anyhow::Result<Vec<FillReport>> {
    trades.sort_unstable_by_key(|trade| trade.fill_timestamp);
    let mut turnover_by_order = HashMap::<VenueOrderId, Decimal>::new();
    let mut reports = Vec::with_capacity(trades.len());

    for trade in trades {
        // An unrelated trade may fail instrument lookup or fee calculation.
        if cmd
            .venue_order_id
            .is_some_and(|id| id.as_str() != trade.order_id.as_str())
            || cmd.instrument_id.is_some_and(|id| {
                id.venue.as_str() != trade.exchange.as_str()
                    || id.symbol.as_str() != trade.trading_symbol.as_str()
            })
        {
            continue;
        }

        // Kite includes trades placed outside Nautilus, such as manual MTF orders.
        // One of those trades should not hide supported fills in an account-wide report.
        if let Err(error) = validate_fill_scope(&trade) {
            if cmd.instrument_id.is_some() || cmd.venue_order_id.is_some() {
                // An empty report would hide why the requested fill is missing.
                return Err(error).with_context(|| {
                    format!(
                        "cannot reconcile Kite trade {} for order {}",
                        trade.trade_id, trade.order_id
                    )
                });
            }
            tracing::warn!(
                %error,
                exchange = %trade.exchange,
                symbol = %trade.trading_symbol,
                product = ?trade.product,
                order_id = %trade.order_id,
                trade_id = %trade.trade_id,
                "Skipping unsupported Kite trade during account-wide fill reconciliation"
            );
            continue;
        }

        let instrument = instruments_get(instruments, &trade.exchange, &trade.trading_symbol)?;
        let venue_order_id = VenueOrderId::new_checked(&trade.order_id)?;
        let turnover = turnover_by_order.entry(venue_order_id).or_default();
        reports.push(build_fill_report(
            &trade,
            instrument,
            account_id,
            client_order_id(&venue_order_id),
            turnover,
            cmd.ts_init,
        )?);
    }

    // Earlier fills still contribute turnover for commissions within the requested window.
    reports.retain(|report| {
        cmd.start.is_none_or(|start| report.ts_event >= start)
            && cmd.end.is_none_or(|end| report.ts_event <= end)
    });
    Ok(reports)
}

/// Recovers an order whose acknowledgement never supplied a venue order ID.
///
/// A miss is conclusive only when Kite's daily order book covers the submission date.
async fn lookup_tagged_order(
    http_client: &KiteHttpClient,
    order: &OrderAny,
    instrument: &InstrumentAny,
    account_id: AccountId,
    ts_init: UnixNanos,
) -> anyhow::Result<Option<OrderStatusReport>> {
    let client_order_id = order.client_order_id();
    anyhow::ensure!(
        instrument.id() == order.instrument_id()
            && order.account_id().is_none_or(|id| id == account_id),
        "Kite order {client_order_id} does not match the query"
    );

    let india_date = |ts: jiff::Timestamp| ts.to_zoned(INDIA_TIME_ZONE.clone()).date();
    let day = india_date(jiff::Timestamp::now());
    let orders = http_client.get_orders().await?;
    let report = parse_tagged_order_report(&orders, order, instrument, account_id, ts_init)?;
    if report.is_none() {
        // A request spanning midnight in India may have returned the next day's order book.
        let submitted = order
            .ts_submitted()
            .map(|ts| india_date(ts.to_datetime_utc()));
        anyhow::ensure!(
            submitted == Some(day) && india_date(jiff::Timestamp::now()) == day,
            "Kite order book does not establish the outcome of {client_order_id}"
        );
    }
    Ok(report)
}

/// Rebuilds an order's fills in execution order so brokerage caps apply cumulatively,
/// carrying the report's client order ID through before Nautilus caches the venue ID.
fn build_order_fills(
    mut trades: Vec<KiteTradeRecord>,
    instrument: &InstrumentAny,
    report: &OrderStatusReport,
) -> anyhow::Result<Vec<FillReport>> {
    trades.sort_unstable_by_key(|trade| trade.fill_timestamp);
    let mut turnover = Decimal::ZERO;
    let mut fills = Vec::with_capacity(trades.len());
    for trade in trades {
        anyhow::ensure!(
            trade.order_id == report.venue_order_id.as_str()
                && report.order_side == Some(trade.transaction_type.into()),
            "Kite trade {} does not match order {}",
            trade.trade_id,
            report.venue_order_id
        );
        fills.push(build_fill_report(
            &trade,
            instrument,
            report.account_id,
            report.client_order_id,
            &mut turnover,
            report.ts_init,
        )?);
    }
    Ok(fills)
}

/// Calculates incremental commission for `trade`, advances cumulative order `turnover`,
/// and builds the corresponding Nautilus [`FillReport`].
fn build_fill_report(
    trade: &KiteTradeRecord,
    instrument: &InstrumentAny,
    account_id: AccountId,
    client_order_id: Option<ClientOrderId>,
    turnover: &mut Decimal,
    ts_init: UnixNanos,
) -> anyhow::Result<FillReport> {
    let fill_turnover = trade.average_price * Decimal::from(trade.quantity);
    let commission = fill_commission(
        instrument,
        trade.product,
        trade.transaction_type,
        *turnover,
        fill_turnover,
    )
    .context("failed to calculate Kite fill commission")?;
    *turnover += fill_turnover;
    parse_fill_report(
        trade,
        instrument,
        account_id,
        client_order_id,
        commission,
        ts_init,
    )
    .context("failed to parse Kite fill")
}

fn validate_fill_scope(trade: &KiteTradeRecord) -> Result<(), KiteChargesError> {
    // Check venue and product before lookup because unsupported instruments may be unloaded.
    let market = ExecutionMarket::parse_exchange(&trade.exchange)
        .ok_or(KiteChargesError::UnsupportedInstrument)?;
    market
        .with_product(trade.product)
        .map(|_| ())
        .ok_or(KiteChargesError::UnsupportedProduct(trade.product))
}

fn merge_position_report(
    reports: &mut HashMap<InstrumentId, PositionStatusReport>,
    report: PositionStatusReport,
) -> anyhow::Result<()> {
    let Some(existing) = reports.get_mut(&report.instrument_id) else {
        reports.insert(report.instrument_id, report);
        return Ok(());
    };
    // A closed intraday position can coexist with a holding. Keep the holding's entry price.
    if report.quantity.is_zero() {
        return Ok(());
    }
    if existing.quantity.is_zero() {
        *existing = report;
        return Ok(());
    }
    let signed_quantity = existing.signed_decimal_qty + report.signed_decimal_qty;
    let position_side = if signed_quantity.is_sign_positive() {
        PositionSide::Long
    } else if signed_quantity.is_sign_negative() {
        PositionSide::Short
    } else {
        PositionSide::Flat
    };
    let quantity = Quantity::from_decimal_dp(
        signed_quantity.abs(),
        existing.quantity.precision.max(report.quantity.precision),
    )?;

    // Kite separates holdings and product-specific positions, while Nautilus netting expects one
    // exposure per instrument. A combined average is not reliable across products or sides.
    *existing = PositionStatusReport::new(
        existing.account_id,
        existing.instrument_id,
        position_side,
        quantity,
        existing.ts_last.max(report.ts_last),
        existing.ts_init.max(report.ts_init),
        None,
        None,
        None,
    );
    Ok(())
}

fn emit_account_state(
    margins: &KiteUserMargins,
    emitter: &ExecutionEventEmitter,
) -> anyhow::Result<()> {
    let (balance, margin) = parse_account_state(margins)?;
    emitter.try_emit_account_state(
        vec![balance],
        vec![margin],
        true,
        get_atomic_clock_realtime().get_time_ns(),
        None,
    )
}

fn classify_command_failure(error: &KiteCommandError) -> CommandFailure {
    match error {
        KiteCommandError::Form(_) => CommandFailure::not_sent(error.to_string()),
        KiteCommandError::Api(api)
            if api.status < 500
                && api.status != 429
                && api.error_type != KiteException::Network =>
        {
            CommandFailure::venue_rejected(api.message.clone())
        }
        KiteCommandError::Api(_)
        | KiteCommandError::Client(_)
        | KiteCommandError::HttpStatus(_)
        | KiteCommandError::Json(_) => CommandFailure::ambiguous(error.to_string()),
    }
}

async fn refresh_account_state(
    http_client: &KiteHttpClient,
    emitter: &ExecutionEventEmitter,
) -> anyhow::Result<()> {
    let margins = http_client.get_user_margins().await?;
    emit_account_state(&margins, emitter)
}

async fn process_order_update(
    update: &KiteOrderUpdate,
    ts_init: UnixNanos,
    http_client: &KiteHttpClient,
    instruments: &HashMap<InstrumentId, InstrumentAny>,
    account_id: AccountId,
    emitter: &ExecutionEventEmitter,
) {
    let instrument_id = match parse_instrument_id(&update.exchange, &update.trading_symbol) {
        Ok(instrument_id) => instrument_id,
        Err(error) => {
            tracing::warn!(%error, order_id = %update.order_id, "Invalid Kite order update instrument");
            return;
        }
    };
    let Some(instrument) = instruments.get(&instrument_id) else {
        tracing::warn!(%instrument_id, order_id = %update.order_id, "Kite order update instrument is not loaded");
        return;
    };

    let report = match parse_order_update_report(update, instrument, account_id, None, ts_init) {
        Ok(report) => report,
        Err(error) => {
            tracing::warn!(%error, ?update, "Failed to parse Kite order update");
            return;
        }
    };
    publish_order_report(report, instrument, http_client, emitter).await;
}

/// Publishes a WebSocket update or tag-recovered order together with its actual trades.
///
/// Nautilus needs those fills to reconcile executed quantity and commissions.
async fn publish_order_report(
    report: OrderStatusReport,
    instrument: &InstrumentAny,
    http_client: &KiteHttpClient,
    emitter: &ExecutionEventEmitter,
) {
    if report.filled_qty.is_zero() {
        emitter.send_order_status_report(report);
        return;
    }

    // Kite's WebSocket order postbacks omit trade IDs and individual fills, so fetch the order's
    // trades here before publishing filled updates.
    let order_id = report.venue_order_id.as_str();
    let trades = match http_client.get_order_trades(order_id).await {
        Ok(trades) if trades.is_empty() => {
            // Kite can report a fill before the trades endpoint exposes it:
            // https://kite.trade/forum/discussion/14512/doubts-about-order-update-postbacks-over-websocket
            tokio::time::sleep(ORDER_TRADES_RETRY_DELAY).await;
            http_client.get_order_trades(order_id).await
        }
        result => result,
    };
    let trades = match trades {
        Ok(trades) => trades,
        Err(error) => {
            tracing::warn!(%error, %order_id, "Failed to fetch Kite order trades; deferring filled order update for reconciliation");
            return;
        }
    };
    let fills = match build_order_fills(trades, instrument, &report) {
        Ok(fills) => fills,
        Err(error) => {
            tracing::warn!(%error, %order_id, "Failed to reconcile Kite fills; deferring order update");
            return;
        }
    };
    if fills.is_empty() {
        tracing::warn!(
            %order_id,
            filled_quantity = %report.filled_qty,
            "Kite reported fills but the order trades endpoint returned none; deferring order update",
        );
    } else {
        emitter.send_order_with_fills(report, fills);
    }
}

async fn run_ws_stream(
    mut stream: UnboundedReceiverStream<KiteWsExecutionEvent>,
    http_client: KiteHttpClient,
    instruments: Arc<HashMap<InstrumentId, InstrumentAny>>,
    account_id: AccountId,
    emitter: ExecutionEventEmitter,
) -> anyhow::Result<()> {
    while let Some(event) = stream.next().await {
        match event {
            KiteWsExecutionEvent::OrderUpdate { update, ts_init } => {
                process_order_update(
                    &update,
                    ts_init,
                    &http_client,
                    &instruments,
                    account_id,
                    &emitter,
                )
                .await;
            }
            KiteWsExecutionEvent::Message(_) => {}
            KiteWsExecutionEvent::Reconnected => {
                tracing::info!("Kite execution WebSocket reconnected");
            }
        }
        // Kite does not push margin updates over WebSocket and delivers fund-addition notices as
        // `Message` events, so refresh account state after every execution stream event.
        if let Err(error) = refresh_account_state(&http_client, &emitter).await {
            tracing::warn!(%error, "Failed to refresh Kite account state after WebSocket event");
        }
    }
    Ok(())
}

fn order_status_report(
    instruments: &HashMap<InstrumentId, InstrumentAny>,
    cache: &Cache,
    order: &KiteOrderRecord,
    account_id: AccountId,
    ts_init: UnixNanos,
) -> anyhow::Result<OrderStatusReport> {
    let instrument = instruments_get(instruments, &order.exchange, &order.trading_symbol)?;
    let venue_order_id = VenueOrderId::new_checked(&order.order_id)?;
    Ok(parse_order_status_report(
        order,
        instrument,
        account_id,
        cache.client_order_id(&venue_order_id).copied(),
        ts_init,
    )?)
}

fn instruments_get<'a>(
    instruments: &'a HashMap<InstrumentId, InstrumentAny>,
    exchange: &str,
    trading_symbol: &str,
) -> anyhow::Result<&'a InstrumentAny> {
    let instrument_id = parse_instrument_id(exchange, trading_symbol)?;
    instruments
        .get(&instrument_id)
        .ok_or_else(|| anyhow::anyhow!("instrument not loaded: {instrument_id}"))
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use nautilus_common::cache::Cache;
    use nautilus_common::messages::execution::{CancelAllOrders, GenerateFillReports};
    use nautilus_core::{Params, UUID4, UnixNanos};
    use nautilus_model::enums::{OrderSide, OrderStatus, OrderType, PositionSide, TimeInForce};
    use nautilus_model::instruments::InstrumentAny;
    use nautilus_model::instruments::stubs::option_contract_appl;
    use nautilus_model::orders::stubs::TestOrderEventStubs;
    use nautilus_model::orders::{Order, OrderTestBuilder};
    use nautilus_model::reports::{OrderStatusReport, PositionStatusReport};
    use nautilus_model::types::{Currency, Price, Quantity};
    use rust_decimal::dec;
    use serde_json::json;

    use super::{
        build_order_fills, merge_position_report, open_orders_for_cancel_all, reconcile_fills,
    };
    use crate::common::consts::{VENUE_MCX, VENUE_NFO, VENUE_NSE};
    use crate::execution::models::{KiteProduct, KiteTradeRecord, KiteTransactionType};

    #[test]
    fn cancel_all_filters_nse_orders_by_strategy() {
        let mut cache = Cache::default();
        let account_id = "KITE-001".into();
        let instrument_id = "INFY.NSE".into();
        for (id, strategy) in [("O-1", "S-001"), ("O-2", "S-002")] {
            let mut order = OrderTestBuilder::new(OrderType::Limit)
                .client_order_id(id.into())
                .strategy_id(strategy.into())
                .instrument_id(instrument_id)
                .side(OrderSide::Buy)
                .quantity(Quantity::from(10))
                .price(Price::from("1500.00"))
                .build();
            let accepted = TestOrderEventStubs::accepted(&order, account_id, id.into());
            order.apply(accepted).unwrap();
            cache.add_order(order, None, None, false).unwrap();
        }

        let cmd = CancelAllOrders::new(
            "TRADER-001".into(),
            None,
            "S-001".into(),
            instrument_id,
            Some(OrderSide::Buy),
            UUID4::new(),
            1.into(),
            None,
            None,
        );
        let targets = open_orders_for_cancel_all(&cache, account_id, &cmd);
        let [target] = targets.as_slice() else {
            panic!("expected one cancellation target");
        };
        assert_eq!(target.client_order_id().as_str(), "O-1");
    }

    #[test]
    fn flat_position_preserves_holding_quantity_and_entry_price() {
        let instrument_id = "SBIN.NSE".into();
        let report = |side, quantity, average| {
            PositionStatusReport::new(
                "KITE-001".into(),
                instrument_id,
                side,
                Quantity::from(quantity),
                1.into(),
                1.into(),
                None,
                None,
                average,
            )
        };
        let flat = report(PositionSide::Flat, 0, None);
        let holding = report(PositionSide::Long, 20, Some(dec!(400)));

        for (first, second) in [(&flat, &holding), (&holding, &flat)] {
            let mut reports = HashMap::new();
            merge_position_report(&mut reports, first.clone()).unwrap();
            assert_eq!(reports.get(&instrument_id), Some(first));
            merge_position_report(&mut reports, second.clone()).unwrap();
            assert_eq!(reports.get(&instrument_id), Some(&holding));
        }
    }

    #[test]
    fn reconciles_supported_fills_in_a_mixed_account() {
        let mut option = option_contract_appl();
        option.id = "INFY26DEC1500CE.NFO".into();
        option.raw_symbol = option.id.symbol;
        option.strike_currency = Currency::INR();
        option.quote_currency = Currency::INR();
        option.settlement_currency = Currency::INR();
        option.info = Some(Params::new(
            [("instrument_token".to_owned(), json!(42))].into(),
        ));
        let instruments = HashMap::from([(option.id, InstrumentAny::OptionContract(option))]);

        let order_time = "2026-11-25T10:00:00"
            .parse::<jiff::civil::DateTime>()
            .unwrap();
        let nfo = KiteTradeRecord {
            trade_id: "3".into(),
            order_id: "3".into(),
            exchange_order_id: None,
            trading_symbol: "INFY26DEC1500CE".into(),
            exchange: VENUE_NFO.into(),
            instrument_token: 42,
            transaction_type: KiteTransactionType::Sell,
            product: KiteProduct::Normal,
            average_price: dec!(100),
            quantity: 75,
            fill_timestamp: "2026-11-25T10:15:00".parse().unwrap(),
            order_timestamp: order_time.time(),
            exchange_timestamp: order_time,
        };
        let mtf = KiteTradeRecord {
            trade_id: "1".into(),
            order_id: "1".into(),
            exchange: VENUE_NSE.into(),
            trading_symbol: "INFY".into(),
            product: KiteProduct::MarginTradingFacility,
            ..nfo.clone()
        };
        let mcx = KiteTradeRecord {
            trade_id: "2".into(),
            order_id: "2".into(),
            exchange: VENUE_MCX.into(),
            trading_symbol: "GOLDPETAL26DECFUT".into(),
            ..nfo.clone()
        };
        let mut cmd =
            GenerateFillReports::new(UUID4::new(), 1.into(), None, None, None, None, None, None);
        let timestamp = |value: &str| UnixNanos::from(value.parse::<jiff::Timestamp>().unwrap());
        cmd.start = Some(timestamp("2026-11-25T10:10:00+05:30"));
        let account_id = "KITE-001".into();

        let reports = reconcile_fills(
            vec![mtf.clone(), mcx, nfo],
            &cmd,
            &instruments,
            account_id,
            |_| None,
        )
        .unwrap();
        let [report] = reports.as_slice() else {
            panic!("expected one supported fill, got {}", reports.len());
        };
        assert_eq!(report.trade_id.as_str(), "3");
        assert_eq!(report.ts_event, timestamp("2026-11-25T10:15:00+05:30"));

        cmd.venue_order_id = Some("1".into());
        let error =
            reconcile_fills(vec![mtf], &cmd, &instruments, account_id, |_| None).unwrap_err();
        assert!(format!("{error:#}").contains("unsupported Kite product MTF"));
    }

    #[test]
    fn builds_order_fills_with_client_id_and_rejects_mismatches() {
        let mut option = option_contract_appl();
        option.id = "INFY26DEC1500CE.NFO".into();
        option.raw_symbol = option.id.symbol;
        option.strike_currency = Currency::INR();
        option.quote_currency = Currency::INR();
        option.settlement_currency = Currency::INR();
        option.info = Some(Params::new(
            [("instrument_token".to_owned(), json!(42))].into(),
        ));
        let instrument = InstrumentAny::OptionContract(option);
        let order_time = "2026-11-25T10:00:00"
            .parse::<jiff::civil::DateTime>()
            .unwrap();
        let trade = KiteTradeRecord {
            trade_id: "3".into(),
            order_id: "2000".into(),
            exchange_order_id: None,
            trading_symbol: "INFY26DEC1500CE".into(),
            exchange: VENUE_NFO.into(),
            instrument_token: 42,
            transaction_type: KiteTransactionType::Sell,
            product: KiteProduct::Normal,
            average_price: dec!(100),
            quantity: 75,
            fill_timestamp: "2026-11-25T10:15:00".parse().unwrap(),
            order_timestamp: order_time.time(),
            exchange_timestamp: order_time,
        };
        let report = OrderStatusReport::new(
            "KITE-001".into(),
            "INFY26DEC1500CE.NFO".into(),
            Some("O-1".into()),
            "2000".into(),
            Some(OrderSide::Sell),
            OrderType::Limit,
            TimeInForce::Day,
            OrderStatus::Filled,
            Quantity::from(75),
            Quantity::from(75),
            1.into(),
            1.into(),
            1.into(),
            None,
        );

        let fills = build_order_fills(vec![trade.clone()], &instrument, &report).unwrap();
        let [fill] = fills.as_slice() else {
            panic!("expected one fill");
        };
        assert_eq!(fill.client_order_id, report.client_order_id);
        assert_eq!(fill.venue_order_id, report.venue_order_id);
        assert!(fill.commission.as_decimal() > rust_decimal::Decimal::ZERO);

        let wrong_side = KiteTradeRecord {
            transaction_type: KiteTransactionType::Buy,
            ..trade
        };
        assert!(build_order_fills(vec![wrong_side], &instrument, &report).is_err());
    }
}
