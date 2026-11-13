use nautilus_core::correctness::CorrectnessResult;
use nautilus_model::identifiers::{InstrumentId, Symbol, Venue};
use nautilus_model::instruments::Instrument;
use nautilus_model::types::{Price, Quantity};
use rust_decimal::{Decimal, RoundingStrategy};

pub(crate) fn parse_instrument_id(
    exchange: &str,
    trading_symbol: &str,
) -> CorrectnessResult<InstrumentId> {
    Ok(InstrumentId::new(
        Symbol::new_checked(trading_symbol)?,
        Venue::new_checked(exchange)?,
    ))
}

pub(crate) fn instrument_price<I: Instrument>(
    value: Decimal,
    instrument: &I,
) -> CorrectnessResult<Price> {
    let value = value.round_dp_with_strategy(
        u32::from(instrument.min_price_increment_precision()),
        RoundingStrategy::MidpointNearestEven,
    );
    Price::from_decimal_dp(value, instrument.price_precision())
}

pub(crate) fn instrument_quantity<I: Instrument>(
    value: Decimal,
    instrument: &I,
) -> CorrectnessResult<Quantity> {
    let value = value.round_dp_with_strategy(
        u32::from(instrument.min_size_increment_precision()),
        RoundingStrategy::MidpointNearestEven,
    );
    Quantity::from_decimal_dp(value, instrument.size_precision())
}
