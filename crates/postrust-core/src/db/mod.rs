//! The database, as the request pipeline and the schema-cache loader use it.
//!
//! Two drivers answer to this interface. sqlx is the one the server and the
//! Lambda adapter run on. A Cloudflare Worker has no sqlx, and speaks the
//! PostgreSQL wire protocol over a socket of its own (issue #50).
//!
//! The interface is small, and it is shaped by what the callers need rather
//! than by what a driver offers:
//!
//! * Rows are decoded to JSON by the driver itself, with no row type in
//!   between. An intermediate value per column would be an allocation and a
//!   copy on every value of every paged or embedded read.
//! * It is used generically, never as `dyn`, so the native build calls sqlx
//!   exactly as it did before the interface existed.
//! * Every statement runs inside a transaction ([`Db::begin`]). That is where
//!   a request's role and claims are set, and nothing runs outside it.
//!
//! On wasm32 the futures are not `Send`, because nothing in a Worker is; see
//! [`MaybeSend`].

use crate::error::{DatabaseError, Error};
use postrust_sql::SqlParam;
use std::future::Future;

#[cfg(feature = "pg-socket")]
mod socket;
#[cfg(feature = "pg-socket")]
pub use socket::{Connector, PgSocketDb, SocketTx};
/// The client library [`PgSocketDb`] speaks through, for its `Config` and TLS
/// types.
#[cfg(feature = "pg-socket")]
pub use tokio_postgres;
#[cfg(feature = "sqlx")]
mod sqlx_impl;
#[cfg(feature = "sqlx")]
pub use sqlx_impl::SqlxTx;

/// `Send` natively, nothing at all on wasm32.
///
/// A native host runs a request's future on a multi-threaded runtime, which
/// needs it to be `Send`; a Worker runs it on one thread, and its socket and
/// bindings are JavaScript objects that cannot be. One bound spelled this way
/// lets the same generic code serve both.
#[cfg(not(target_arch = "wasm32"))]
pub trait MaybeSend: Send {}
#[cfg(not(target_arch = "wasm32"))]
impl<T: Send + ?Sized> MaybeSend for T {}

/// `Send` natively, nothing at all on wasm32. See the native definition.
#[cfg(target_arch = "wasm32")]
pub trait MaybeSend {}
#[cfg(target_arch = "wasm32")]
impl<T: ?Sized> MaybeSend for T {}

/// `Sync` natively, nothing at all on wasm32. See [`MaybeSend`].
#[cfg(not(target_arch = "wasm32"))]
pub trait MaybeSync: Sync {}
#[cfg(not(target_arch = "wasm32"))]
impl<T: Sync + ?Sized> MaybeSync for T {}

/// `Sync` natively, nothing at all on wasm32. See [`MaybeSend`].
#[cfg(target_arch = "wasm32")]
pub trait MaybeSync {}
#[cfg(target_arch = "wasm32")]
impl<T: ?Sized> MaybeSync for T {}

/// A boxed future, `Send` where [`MaybeSend`] is. For recursion, which an
/// `async fn` cannot do without a box.
#[cfg(not(target_arch = "wasm32"))]
pub type BoxFuture<'a, T> = std::pin::Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// A boxed future, `Send` where [`MaybeSend`] is. For recursion, which an
/// `async fn` cannot do without a box.
#[cfg(target_arch = "wasm32")]
pub type BoxFuture<'a, T> = std::pin::Pin<Box<dyn Future<Output = T> + 'a>>;

/// A database a request can open a transaction on.
pub trait Db: MaybeSend + MaybeSync {
    /// A transaction on this database.
    type Tx<'a>: Tx
    where
        Self: 'a;

    /// Open a transaction. The connection is had here, before this returns,
    /// so one that cannot be had fails now rather than at the first statement.
    /// `BEGIN` is sent here or, as both drivers here do, with the first
    /// statement; nothing else is, so `SET TRANSACTION` may still follow, as
    /// the caller's first statement. A connection that breaks after this is
    /// reported by the statement that finds out, as
    /// [`DbError::is_connection`].
    fn begin(&self) -> impl Future<Output = Result<Self::Tx<'_>, DbError>> + MaybeSend;
}

/// An open transaction. Dropped without [`Tx::commit`], it rolls back.
pub trait Tx: MaybeSend {
    /// Run a statement for its effect. Returns the rows it affected.
    fn execute(
        &mut self,
        sql: &str,
        params: &[SqlParam],
    ) -> impl Future<Output = Result<u64, DbError>> + MaybeSend;

    /// Every row as a JSON object keyed by column name, each column decoded by
    /// its PostgreSQL type -- see `row_json::row_to_json` for the rules, which
    /// every driver has to follow exactly.
    fn fetch_json(
        &mut self,
        sql: &str,
        params: &[SqlParam],
    ) -> impl Future<Output = Result<Vec<serde_json::Value>, DbError>> + MaybeSend;

    /// Every row as its columns in order, decoded by the same rules as
    /// [`Tx::fetch_json`]. For statements whose columns are read by position: a
    /// count, a plan, a pair of JSON values.
    fn fetch_values(
        &mut self,
        sql: &str,
        params: &[SqlParam],
    ) -> impl Future<Output = Result<Vec<Vec<serde_json::Value>>, DbError>> + MaybeSend;

    /// The result of a statement whose first column is a body to send as it
    /// is: a media type the schema renders itself. See [`RawRows`].
    fn fetch_raw(
        &mut self,
        sql: &str,
        params: &[SqlParam],
        count_column: &str,
    ) -> impl Future<Output = Result<RawRows, DbError>> + MaybeSend;

    /// [`Tx::fetch_raw`] as the transaction's last statement, and
    /// [`Tx::commit`]; see [`Tx::fetch_json_and_commit`].
    fn fetch_raw_and_commit(
        mut self,
        sql: &str,
        params: &[SqlParam],
        count_column: &str,
    ) -> impl Future<Output = Result<RawRows, DbError>> + MaybeSend
    where
        Self: Sized,
    {
        async move {
            let raw = self.fetch_raw(sql, params, count_column).await?;
            self.commit().await?;
            Ok(raw)
        }
    }

    /// Commit the transaction.
    fn commit(self) -> impl Future<Output = Result<(), DbError>> + MaybeSend;

    /// Run a statement for its effect, but not yet: it is sent with the next
    /// statement, ahead of it, and a failure is reported as that statement's.
    ///
    /// For the statements that set a transaction up -- `SET TRANSACTION`, the
    /// request's settings, a pre-request function -- whose only answer worth
    /// having is whether they failed. A driver that can pipeline sends them
    /// together with the query in one flight rather than waiting on each in
    /// turn; one that cannot runs them first, one by one but for what it can
    /// send with `BEGIN`, which is what the caller would have done anyway.
    /// Either way they run in order, before the next statement.
    ///
    /// If one fails, nothing after it takes effect. One PostgreSQL refuses
    /// aborts the transaction, so a statement already sent behind it is
    /// refused in turn (and a `COMMIT` behind it rolls back); one that fails
    /// before it is sent -- a parameter that cannot be encoded -- stops the
    /// statements behind it from being sent at all. The failure is reported
    /// as the next statement's, marked [`DbError::was_queued`].
    fn queue(&mut self, sql: &str, params: &[SqlParam]);

    /// [`Tx::fetch_json`], and then `then` -- a statement with no parameters,
    /// whose columns are read by position, as by [`Tx::fetch_values`].
    ///
    /// Two statements whose order matters but whose second does not depend on
    /// what the first returned, so a driver that can pipeline sends both at
    /// once. For a function's response settings, read back after it ran.
    fn fetch_json_then(
        &mut self,
        sql: &str,
        params: &[SqlParam],
        then: &str,
    ) -> impl Future<Output = FetchedThen> + MaybeSend;

    /// [`Tx::fetch_json_then`] as the transaction's last statements, and
    /// [`Tx::commit`].
    ///
    /// For a read that has to read its response settings back -- one a
    /// pre-request function may have set them on -- and then has nothing left
    /// that could change whether it should commit. A driver that can pipeline
    /// sends all three at once; the default runs them in turn.
    fn fetch_json_then_and_commit(
        mut self,
        sql: &str,
        params: &[SqlParam],
        then: &str,
    ) -> impl Future<Output = FetchedThen> + MaybeSend
    where
        Self: Sized,
    {
        async move {
            let fetched = self.fetch_json_then(sql, params, then).await?;
            self.commit().await?;
            Ok(fetched)
        }
    }

    /// [`Tx::fetch_json`] as the transaction's last statement, and
    /// [`Tx::commit`].
    ///
    /// For a read, where nothing that follows can change whether it should
    /// commit, so a driver that can pipeline sends the `COMMIT` with the
    /// query. A failed query is reported as it would be by
    /// [`Tx::fetch_json`], and the transaction rolls back.
    fn fetch_json_and_commit(
        self,
        sql: &str,
        params: &[SqlParam],
    ) -> impl Future<Output = Result<Vec<serde_json::Value>, DbError>> + MaybeSend;
}

/// What [`Tx::fetch_json_then`] returns: the rows, and the second statement's
/// rows, by position.
pub type FetchedThen = Result<(Vec<serde_json::Value>, Vec<Vec<serde_json::Value>>), DbError>;

/// What [`Tx::fetch_raw`] reads from a result.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct RawRows {
    /// How many rows the statement returned.
    pub rows: usize,
    /// The first row's first column, as the bytes PostgreSQL sent for it.
    /// `None` where there was no row or the value was null. A domain the
    /// driver has no decoder for arrives in text format, so a `bytea` is `\x`
    /// and hex here, and the caller decodes it.
    pub first: Option<Vec<u8>>,
    /// The first row's `count_column`, read as a `bigint`, where it has one.
    pub count: Option<i64>,
}

impl RawRows {
    /// A result read by a driver.
    pub fn new(rows: usize, first: Option<Vec<u8>>, count: Option<i64>) -> Self {
        Self { rows, first, count }
    }
}

/// A failure reported by a driver.
///
/// Its `Display` is the driver's own account, which is what gets logged.
/// Converted to [`Error`] it is the database's error where PostgreSQL sent
/// one -- SQLSTATE, message, detail, hint, constraint -- a connection error
/// where the connection could not be used, and an internal error otherwise.
#[derive(Debug)]
pub struct DbError {
    message: String,
    // Boxed: a failure is rare, and every `Result` a driver returns would
    // otherwise be as large as PostgreSQL's whole error report.
    database: Option<Box<DatabaseError>>,
    connection: bool,
    queued: bool,
}

impl DbError {
    /// A failure that is not PostgreSQL's: a protocol or decoding fault.
    pub fn other(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            database: None,
            connection: false,
            queued: false,
        }
    }

    /// A connection that cannot be used: one that could not be opened in
    /// time, was closed, or failed reading or writing.
    pub fn connection(message: impl Into<String>) -> Self {
        Self {
            connection: true,
            ..Self::other(message)
        }
    }

    /// An error PostgreSQL reported, with `message` as the driver phrased it.
    pub fn database(message: impl Into<String>, error: DatabaseError) -> Self {
        Self {
            database: Some(Box::new(error)),
            ..Self::other(message)
        }
    }

    /// This failure, as a [`Tx::queue`]d statement's.
    pub fn queued(self) -> Self {
        Self {
            queued: true,
            ..self
        }
    }

    /// The error PostgreSQL reported, if it was one.
    pub fn as_database(&self) -> Option<&DatabaseError> {
        self.database.as_deref()
    }

    /// Whether the connection was what failed, rather than a statement on it.
    pub fn is_connection(&self) -> bool {
        self.connection
    }

    /// Whether a [`Tx::queue`]d statement failed, rather than the one it was
    /// reported by -- a pre-request function refusing the request, say.
    pub fn was_queued(&self) -> bool {
        self.queued
    }
}

impl std::fmt::Display for DbError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for DbError {}

impl From<DbError> for Error {
    fn from(error: DbError) -> Self {
        match error.database {
            Some(database) => Error::Database(*database),
            None if error.connection => Error::ConnectionPool(error.message),
            None => Error::Internal(error.message),
        }
    }
}

/// A binary `time` value, microseconds since midnight, as both drivers write
/// it in JSON.
///
/// PostgreSQL's `time` runs to `24:00:00` inclusive, one microsecond past
/// anything a `NaiveTime` can hold. That value is written as PostgreSQL and
/// PostgREST write it, not wrapped to `00:00:00`. sqlx 0.9.0 wrapped it, and
/// 0.9.1 refuses to decode it at all, which would have made it `null`.
#[cfg(any(feature = "sqlx", feature = "pg-socket"))]
pub(crate) fn time_text(microseconds: i64) -> Option<String> {
    const END_OF_DAY: i64 = 24 * 60 * 60 * 1_000_000;
    if microseconds == END_OF_DAY {
        return Some("24:00:00".to_string());
    }
    let time = chrono::NaiveTime::default()
        .overflowing_add_signed(chrono::TimeDelta::microseconds(microseconds));
    match (microseconds, time) {
        (0..END_OF_DAY, (time, 0)) => Some(time.to_string()),
        _ => None,
    }
}

/// A binary `numeric`, as PostgreSQL writes it; `None` for a NaN or an
/// infinity, which JSON has no number for.
///
/// On the wire it is digits in base 10000, the weight of the first, a sign and
/// the scale it is displayed with. Read here rather than as a `BigDecimal`,
/// which has the digits but not that scale: `12.50` came out as `12.5000`, and
/// `1e30` as `100e+28`.
#[cfg(any(feature = "sqlx", feature = "pg-socket"))]
pub(crate) fn numeric_text(raw: &[u8]) -> Option<String> {
    use std::fmt::Write;

    let mut words = raw.as_chunks().0.iter().copied().map(u16::from_be_bytes);
    let count = usize::from(words.next()?);
    let weight = i32::from(words.next()? as i16);
    let negative = match words.next()? {
        0x0000 => false,
        0x4000 => true,
        _ => return None,
    };
    let scale = usize::from(words.next()?);
    let digits: Vec<u16> = words.collect();
    if digits.len() != count || digits.iter().any(|digit| *digit > 9999) {
        return None;
    }
    // The digit for a power of 10000. One that is not on the wire is zero.
    let digit = |power: i32| {
        usize::try_from(weight - power)
            .ok()
            .and_then(|index| digits.get(index))
            .copied()
            .unwrap_or_default()
    };

    let mut text = String::from(if negative { "-" } else { "" });
    let first = weight.max(0);
    let _ = write!(text, "{}", digit(first));
    for power in (0..first).rev() {
        let _ = write!(text, "{:04}", digit(power));
    }
    if scale > 0 {
        text.push('.');
        let end = text.len() + scale;
        let mut power = -1;
        while text.len() < end {
            let _ = write!(text, "{:04}", digit(power));
            power -= 1;
        }
        text.truncate(end);
    }
    Some(text)
}

/// A binary `date`, `timestamp` or `timestamptz` that is infinite, as
/// PostgreSQL writes it in JSON; `None` for a finite one.
///
/// The infinities are the extremes of the integer on the wire: 32 bits of
/// days for a `date`, 64 of microseconds for the other two. chrono has no
/// value for either, so they are read before it is asked.
#[cfg(any(feature = "sqlx", feature = "pg-socket"))]
pub(crate) fn infinity_text(raw: &[u8]) -> Option<&'static str> {
    let (value, min, max) = match raw.len() {
        4 => (
            i32::from_be_bytes(raw.try_into().ok()?).into(),
            i32::MIN.into(),
            i32::MAX.into(),
        ),
        8 => (i64::from_be_bytes(raw.try_into().ok()?), i64::MIN, i64::MAX),
        _ => return None,
    };
    match value {
        v if v == max => Some("infinity"),
        v if v == min => Some("-infinity"),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(any(feature = "sqlx", feature = "pg-socket"))]
    #[test]
    fn only_the_extremes_are_infinite() {
        assert_eq!(infinity_text(&i32::MAX.to_be_bytes()), Some("infinity"));
        assert_eq!(infinity_text(&i32::MIN.to_be_bytes()), Some("-infinity"));
        assert_eq!(infinity_text(&i64::MAX.to_be_bytes()), Some("infinity"));
        assert_eq!(infinity_text(&i64::MIN.to_be_bytes()), Some("-infinity"));
        assert_eq!(infinity_text(&(i32::MAX - 1).to_be_bytes()), None);
        assert_eq!(infinity_text(&(i64::MIN + 1).to_be_bytes()), None);
        // A `date`'s infinity is an ordinary number of microseconds.
        assert_eq!(infinity_text(&i64::from(i32::MAX).to_be_bytes()), None);
        assert_eq!(infinity_text(&[]), None);
    }

    #[cfg(any(feature = "sqlx", feature = "pg-socket"))]
    #[test]
    fn the_end_of_the_day_is_written_as_postgresql_writes_it() {
        assert_eq!(time_text(0).as_deref(), Some("00:00:00"));
        assert_eq!(time_text(49_501_250_000).as_deref(), Some("13:45:01.250"));
        assert_eq!(
            time_text(86_399_999_999).as_deref(),
            Some("23:59:59.999999")
        );
        assert_eq!(time_text(86_400_000_000).as_deref(), Some("24:00:00"));
        assert_eq!(time_text(86_400_000_001), None);
        assert_eq!(time_text(-1), None);
    }

    #[cfg(any(feature = "sqlx", feature = "pg-socket"))]
    #[test]
    fn a_numeric_keeps_the_scale_it_is_displayed_with() {
        // Digits in base 10000, then weight, sign and scale, as sent for the
        // value each is compared with.
        let text = |weight: i16, sign: u16, scale: u16, digits: &[u16]| {
            let mut raw = Vec::new();
            for word in [digits.len() as u16, weight as u16, sign, scale] {
                raw.extend(word.to_be_bytes());
            }
            raw.extend(digits.iter().flat_map(|digit| digit.to_be_bytes()));
            numeric_text(&raw)
        };
        assert_eq!(text(0, 0, 2, &[12, 5000]).as_deref(), Some("12.50"));
        assert_eq!(text(0, 0, 1, &[12, 5000]).as_deref(), Some("12.5"));
        assert_eq!(text(0, 0, 0, &[]).as_deref(), Some("0"));
        assert_eq!(text(0, 0, 2, &[]).as_deref(), Some("0.00"));
        assert_eq!(text(-1, 0x4000, 2, &[500]).as_deref(), Some("-0.05"));
        assert_eq!(text(-3, 0, 9, &[1200]).as_deref(), Some("0.000000001"));
        assert_eq!(text(1, 0, 0, &[1]).as_deref(), Some("10000"));
        assert_eq!(text(2, 0, 3, &[7, 0, 42]).as_deref(), Some("700000042.000"));
        assert_eq!(text(0, 0xC000, 0, &[]), None, "NaN");
        assert_eq!(text(0, 0xD000, 0, &[]), None, "Infinity");
        assert_eq!(text(0, 0, 0, &[10000]), None, "not a digit");
        assert_eq!(numeric_text(&[0, 1, 0, 0, 0, 0, 0, 0]), None, "cut short");
    }

    /// A connection that broke is the database being unavailable, whichever
    /// statement found out; anything else with no SQLSTATE is internal.
    #[test]
    fn a_broken_connection_is_reported_as_one() {
        let error = Error::from(DbError::connection("connection closed").queued());
        assert!(matches!(error, Error::ConnectionPool(_)), "{error:?}");
        let error = Error::from(DbError::other("could not decode"));
        assert!(matches!(error, Error::Internal(_)), "{error:?}");
    }
}
