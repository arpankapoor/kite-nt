use std::collections::HashMap;

use anyhow::Context;
use nautilus_common::messages::execution::GenerateFillReports;
use nautilus_core::UnixNanos;
use nautilus_model::enums::PositionSide;
use nautilus_model::identifiers::{AccountId, ClientOrderId, InstrumentId, VenueOrderId};
use nautilus_model::instruments::{Instrument, InstrumentAny};
use nautilus_model::orders::{Order, OrderAny};
use nautilus_model::reports::{FillReport, OrderStatusReport, PositionStatusReport};
use nautilus_model::types::Quantity;
use rust_decimal::Decimal;

use crate::common::consts::INDIA_TIME_ZONE;
use crate::common::parse::parse_instrument_id;
use crate::execution::charges::{KiteChargesError, fill_commission};
use crate::execution::models::{ExecutionMarket, KiteTradeRecord};
use crate::execution::parse::parse_fill_report;
use crate::execution::parse::parse_tagged_order_report;
use crate::http::client::KiteHttpClient;

pub(super) fn reconcile_fills(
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
pub(super) async fn lookup_tagged_order(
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
pub(super) fn build_order_fills(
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

pub(super) fn merge_position_report(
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

pub(super) fn instruments_get<'a>(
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

    use nautilus_common::messages::execution::GenerateFillReports;
    use nautilus_core::{Params, UUID4, UnixNanos};
    use nautilus_model::enums::{OrderSide, OrderStatus, OrderType, PositionSide, TimeInForce};
    use nautilus_model::instruments::stubs::option_contract_appl;
    use nautilus_model::instruments::{Instrument, InstrumentAny};
    use nautilus_model::reports::{OrderStatusReport, PositionStatusReport};
    use nautilus_model::types::{Currency, Quantity};
    use rust_decimal::{Decimal, dec};
    use serde_json::json;

    use super::{build_order_fills, merge_position_report, reconcile_fills};
    use crate::common::consts::{VENUE_MCX, VENUE_NFO, VENUE_NSE};
    use crate::execution::models::{KiteProduct, KiteTradeRecord, KiteTransactionType};

    fn test_option_and_trade() -> (InstrumentAny, KiteTradeRecord) {
        let mut option = option_contract_appl();
        option.id = "INFY26DEC1500CE.NFO".into();
        option.raw_symbol = option.id.symbol;
        option.strike_currency = Currency::INR();
        option.quote_currency = Currency::INR();
        option.settlement_currency = Currency::INR();
        option.info = Some(Params::new(
            [("instrument_token".to_owned(), json!(42))].into(),
        ));
        let order_time = "2026-11-25T10:00:00"
            .parse::<jiff::civil::DateTime>()
            .unwrap();
        let trade = KiteTradeRecord {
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
        (InstrumentAny::OptionContract(option), trade)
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
        let (instrument, nfo) = test_option_and_trade();
        let instruments = HashMap::from([(instrument.id(), instrument)]);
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
        let (instrument, trade) = test_option_and_trade();
        let trade = KiteTradeRecord {
            order_id: "2000".into(),
            ..trade
        };
        let report = OrderStatusReport::new(
            "KITE-001".into(),
            instrument.id(),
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
        assert!(fill.commission.as_decimal() > Decimal::ZERO);

        let wrong_side = KiteTradeRecord {
            transaction_type: KiteTransactionType::Buy,
            ..trade
        };
        assert!(build_order_fills(vec![wrong_side], &instrument, &report).is_err());
    }
}
