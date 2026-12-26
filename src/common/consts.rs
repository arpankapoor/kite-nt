use jiff::tz::TimeZone;

pub(crate) static INDIA_TIME_ZONE: TimeZone = jiff::tz::get!("Asia/Kolkata");

pub(crate) const KITE: &str = "KITE";
pub(crate) const KITE_VERSION_HEADER: &str = "X-Kite-Version";
pub(crate) const KITE_VERSION: &str = "3";

pub(crate) const CONTENT_TYPE_HEADER: &str = "Content-Type";
pub(crate) const FORM_CONTENT_TYPE: &str = "application/x-www-form-urlencoded";
pub(crate) const TIMEOUT_SECONDS: u64 = 30;

pub(crate) const INSTRUMENT_TOKEN_INFO_KEY: &str = "instrument_token";

pub(crate) const VENUE_BFO: &str = "BFO";
pub(crate) const VENUE_BSE: &str = "BSE";
pub(crate) const VENUE_CDS: &str = "CDS";
pub(crate) const VENUE_MCX: &str = "MCX";
pub(crate) const VENUE_NCO: &str = "NCO";
pub(crate) const VENUE_NFO: &str = "NFO";
pub(crate) const VENUE_NSE: &str = "NSE";
