use minigraf::{MinigrafError, QueryResult, Value};
use napi::bindgen_prelude::*;
use napi::{JsValue, sys};
use napi_derive::napi;
use std::cell::{Cell, RefCell, RefMut};
use std::collections::HashMap;
use std::rc::{Rc, Weak as RcWeak};
use std::sync::{Arc, Mutex, Weak};

mod udfs;

#[cfg(test)]
mod incoming_tests;

fn js_err(e: MinigrafError) -> Error {
    Error::new(Status::GenericFailure, e.to_string())
}

fn invalid(detail: String) -> Error {
    js_err(MinigrafError::invalid_argument(detail))
}

fn to_usize(n: i64, what: &str) -> Result<usize> {
    usize::try_from(n).map_err(|_| invalid(format!("{what} {n} is out of range")))
}

/// A limit: from `Number.MAX_SAFE_INTEGER` up, core's `usize::MAX` (no
/// limit), which a JS number cannot hold; a negative count is API-017.
fn to_limit(n: i64, what: &str) -> Result<usize> {
    if n >= MAX_SAFE_INTEGER {
        Ok(usize::MAX)
    } else {
        to_usize(n, what)
    }
}

fn bigint_to_i64(b: &BigInt, what: &str) -> Result<i64> {
    let (n, lossless) = b.get_i64();
    if lossless {
        Ok(n)
    } else {
        Err(invalid(format!(
            "{what} does not fit in a signed 64-bit integer"
        )))
    }
}

fn bigint_to_u64(b: &BigInt, what: &str) -> Result<u64> {
    let (negative, n, lossless) = b.get_u64();
    if lossless && !negative {
        Ok(n)
    } else {
        Err(invalid(format!(
            "{what} must be a non-negative 64-bit integer"
        )))
    }
}

fn parse_uuid(s: &str, what: &str) -> Result<minigraf::EntityId> {
    minigraf::EntityId::parse_str(s).map_err(|_| invalid(format!("{what} {s:?} is not a UUID")))
}

// ─── Value → JSON ─────────────────────────────────────────────────────────────

fn value_to_json(v: &Value) -> serde_json::Value {
    use serde_json::Value as J;
    match v {
        Value::String(s) => J::String(s.clone()),
        Value::Integer(i) => serde_json::json!(i),
        Value::Float(f) => serde_json::Number::from_f64(*f)
            .map(J::Number)
            .unwrap_or(J::Null),
        Value::Boolean(b) => J::Bool(*b),
        Value::Ref(u) => J::String(u.to_string()),
        Value::Keyword(k) => J::String(k.clone()),
        Value::Null => J::Null,
        Value::Set(set) => J::Array(set.iter().map(value_to_json).collect()),
        // A value kind newer than this binding: its debug form.
        other => J::String(format!("{other:?}")),
    }
}

fn query_result_to_json(result: QueryResult) -> String {
    let val = match result {
        QueryResult::Transacted(tx_id) => {
            serde_json::json!({"transacted": tx_id})
        }
        QueryResult::Retracted(tx_id) => {
            serde_json::json!({"retracted": tx_id})
        }
        QueryResult::Ok => serde_json::json!({"ok": true}),
        QueryResult::QueryResults { vars, results } => {
            let rows: Vec<Vec<serde_json::Value>> = results
                .iter()
                .map(|r| r.iter().map(value_to_json).collect())
                .collect();
            serde_json::json!({"variables": vars, "results": rows})
        }
    };
    val.to_string()
}

fn rows_to_json(rows: &[Vec<Value>]) -> String {
    let rows: Vec<Vec<serde_json::Value>> = rows
        .iter()
        .map(|r| r.iter().map(value_to_json).collect())
        .collect();
    serde_json::Value::from(rows).to_string()
}

// ─── Options, values and fact records ────────────────────────────────────────

/// `Number.MAX_SAFE_INTEGER`, the largest integer a JS number holds exactly.
/// From it up, `walCheckpointThreshold` never checkpoints and
/// `queryMemoryLimit` is no limit: core's `usize::MAX`.
const MAX_SAFE_INTEGER: i64 = (1 << 53) - 1;

/// Options for `MiniGrafDb.openWithOptions` and `LogWriter.create`. Every field
/// is optional; an absent field keeps the Rust default.
#[napi(object)]
#[derive(Default)]
pub struct OpenOptions {
    /// Open read-only: shared lock, nothing written, writes throw API-014.
    pub read_only: Option<bool>,
    /// Pages (4 KB each) in the page cache. Default 256.
    pub page_cache_size: Option<i64>,
    /// Open even when the filesystem cannot lock files. Default false.
    pub allow_unlocked: Option<bool>,
    /// WAL entries before an automatic checkpoint. Default 1000.
    /// `WAL_CHECKPOINT_NEVER` (2^53 - 1, `Number.MAX_SAFE_INTEGER`) or more
    /// means never: no automatic checkpoint and none when the handle closes.
    pub wal_checkpoint_threshold: Option<i64>,
    /// Facts a recursive rule may derive per iteration. Default 1,000,000.
    pub max_derived_facts: Option<i64>,
    /// Deprecated alias of `maxDerivedFacts`; the lower of the two applies.
    pub max_results: Option<i64>,
    /// WAL durability: `"full"` (default) or `"normal"`.
    #[napi(ts_type = "'full' | 'normal'")]
    pub synchronous: Option<String>,
    /// The most bytes one query may hold; a query that would hold more throws
    /// QRY-012. Default no limit; 2^53 - 1 (`Number.MAX_SAFE_INTEGER`) or more
    /// also means no limit.
    pub query_memory_limit: Option<i64>,
    /// The query keywords query text may use to override these settings.
    /// Absent: `OVERRIDABLE_DEFAULTS`. A list replaces the defaults; an empty
    /// one refuses every override keyword (API-025). An unknown name is
    /// API-017.
    #[napi(
        ts_type = "Array<'maxDerivedFacts' | 'maxResults' | 'queryMemoryLimit' | 'maxIterations'>"
    )]
    pub allow_overrides: Option<Vec<String>>,
    /// Facts one transaction stages before a file database writes them in
    /// chunks. Default 65,536; clamped to 1..=1,000,000.
    pub transaction_chunk_facts: Option<i64>,
    /// Rounds one stratum of a rule query may run; more throw INT-020.
    /// Default 1,000,000; 2^53 - 1 (`Number.MAX_SAFE_INTEGER`) or more means
    /// no limit.
    pub max_iterations: Option<i64>,
}

/// The names of `OpenOptions.allowOverrides`, in core's order.
const OVERRIDABLE: [(minigraf::Overridable, &str); 4] = [
    (minigraf::Overridable::MaxDerivedFacts, "maxDerivedFacts"),
    (minigraf::Overridable::MaxResults, "maxResults"),
    (minigraf::Overridable::QueryMemoryLimit, "queryMemoryLimit"),
    (minigraf::Overridable::MaxIterations, "maxIterations"),
];

/// The override list that applies when `allowOverrides` is absent: the
/// Rust `Overridable::DEFAULTS`. Exported as `OVERRIDABLE_DEFAULTS`.
#[napi(
    ts_return_type = "Array<'maxDerivedFacts' | 'maxResults' | 'queryMemoryLimit' | 'maxIterations'>"
)]
pub fn overridable_defaults() -> Vec<String> {
    minigraf::Overridable::DEFAULTS
        .iter()
        .filter_map(|d| OVERRIDABLE.iter().find(|(o, _)| o == d))
        .map(|(_, name)| (*name).to_string())
        .collect()
}

impl OpenOptions {
    fn to_core(&self) -> Result<minigraf::OpenOptions> {
        let mut o = minigraf::OpenOptions::new();
        if let Some(v) = self.read_only {
            o = o.read_only(v);
        }
        if let Some(v) = self.page_cache_size {
            o = o.page_cache_size(to_usize(v, "pageCacheSize")?);
        }
        if let Some(v) = self.allow_unlocked {
            o = o.allow_unlocked(v);
        }
        if let Some(v) = self.wal_checkpoint_threshold {
            // JS numbers cannot hold core's usize::MAX sentinel, so anything
            // from Number.MAX_SAFE_INTEGER up stands for it.
            let n = if v >= MAX_SAFE_INTEGER {
                usize::MAX
            } else {
                to_usize(v, "walCheckpointThreshold")?
            };
            o = o.wal_checkpoint_threshold(n);
        }
        if let Some(v) = self.max_derived_facts {
            o = o.max_derived_facts(to_usize(v, "maxDerivedFacts")?);
        }
        if let Some(v) = self.max_results {
            #[allow(deprecated)]
            {
                o = o.max_results(to_usize(v, "maxResults")?);
            }
        }
        if let Some(v) = self.query_memory_limit {
            // As for walCheckpointThreshold: anything from
            // Number.MAX_SAFE_INTEGER up stands for core's usize::MAX.
            let n = if v >= MAX_SAFE_INTEGER {
                usize::MAX
            } else {
                to_usize(v, "queryMemoryLimit")?
            };
            o = o.query_memory_limit(n);
        }
        if let Some(names) = &self.allow_overrides {
            let mut list = Vec::with_capacity(names.len());
            for name in names {
                match OVERRIDABLE.iter().find(|(_, n)| n == name) {
                    Some((o, _)) => list.push(*o),
                    None => {
                        return Err(invalid(format!(
                            "allowOverrides {name:?} is not 'maxDerivedFacts', 'maxResults', \
                             'queryMemoryLimit' or 'maxIterations'"
                        )));
                    }
                }
            }
            o = o.allow_overrides(list);
        }
        if let Some(v) = self.transaction_chunk_facts {
            o = o.transaction_chunk_facts(to_usize(v, "transactionChunkFacts")?);
        }
        if let Some(v) = self.max_iterations {
            o = o.max_iterations(to_limit(v, "maxIterations")?);
        }
        match self.synchronous.as_deref() {
            None => {}
            Some("full") => o = o.synchronous(minigraf::SyncMode::Full),
            Some("normal") => o = o.synchronous(minigraf::SyncMode::Normal),
            Some(other) => {
                return Err(invalid(format!(
                    "synchronous {other:?} is not 'full' or 'normal'"
                )));
            }
        }
        Ok(o)
    }
}

fn options_to_core(options: Option<OpenOptions>) -> Result<minigraf::OpenOptions> {
    options.unwrap_or_default().to_core()
}

/// A fact value with its type kept: `type` is one of `"string"`, `"integer"`
/// (`value` a bigint), `"float"`, `"boolean"`, `"ref"` (an entity UUID
/// string), `"keyword"`, `"null"` (no `value`) or `"set"` (`value` an array
/// of `FactValue`s, none a set, in canonical order; minigraf#316).
#[napi(object)]
pub struct FactValue {
    #[napi(
        js_name = "type",
        ts_type = "'string' | 'integer' | 'float' | 'boolean' | 'ref' | 'keyword' | 'null' | 'set'"
    )]
    pub kind: String,
    #[napi(ts_type = "string | number | bigint | boolean | Array<FactValue>")]
    pub value: Option<Either5<String, f64, BigInt, bool, Vec<FactValue>>>,
}

impl From<Value> for FactValue {
    fn from(v: Value) -> Self {
        let (kind, value) = match v {
            Value::String(s) => ("string", Some(Either5::A(s))),
            Value::Integer(i) => ("integer", Some(Either5::C(BigInt::from(i)))),
            Value::Float(f) => ("float", Some(Either5::B(f))),
            Value::Boolean(b) => ("boolean", Some(Either5::D(b))),
            Value::Ref(id) => ("ref", Some(Either5::A(id.to_string()))),
            Value::Keyword(k) => ("keyword", Some(Either5::A(k))),
            Value::Null => ("null", None),
            Value::Set(set) => (
                "set",
                Some(Either5::E(
                    set.iter().cloned().map(FactValue::from).collect(),
                )),
            ),
            // A value kind newer than this binding: its debug form.
            other => ("string", Some(Either5::A(format!("{other:?}")))),
        };
        FactValue {
            kind: kind.to_string(),
            value,
        }
    }
}

impl FactValue {
    fn to_core(&self) -> Result<Value> {
        let mismatch = || invalid(format!("value does not match its type {:?}", self.kind));
        Ok(match (self.kind.as_str(), &self.value) {
            ("string", Some(Either5::A(s))) => Value::String(s.clone()),
            ("integer", Some(Either5::C(b))) => Value::Integer(bigint_to_i64(b, "integer value")?),
            ("float", Some(Either5::B(f))) => Value::Float(*f),
            ("boolean", Some(Either5::D(b))) => Value::Boolean(*b),
            ("ref", Some(Either5::A(s))) => Value::Ref(parse_uuid(s, "ref value")?),
            ("keyword", Some(Either5::A(k))) => Value::Keyword(k.clone()),
            ("null", None) => Value::Null,
            ("set", Some(Either5::E(elements))) => Value::Set(
                minigraf::ValueSet::new(
                    elements
                        .iter()
                        .map(FactValue::to_core)
                        .collect::<Result<Vec<_>>>()?,
                )
                .map_err(js_err)?,
            ),
            _ => return Err(mismatch()),
        })
    }
}

/// One fact-log record: an assertion or a retraction, with its transaction
/// and valid-time bounds. `validTo` = 9223372036854775807n is forever.
#[napi(object)]
pub struct FactRecord {
    /// The entity UUID string.
    pub entity: String,
    pub attribute: String,
    pub value: FactValue,
    pub tx_count: BigInt,
    pub tx_id: BigInt,
    pub valid_from: BigInt,
    pub valid_to: BigInt,
    pub asserted: bool,
}

impl From<minigraf::FactRecord> for FactRecord {
    fn from(r: minigraf::FactRecord) -> Self {
        FactRecord {
            entity: r.entity.to_string(),
            attribute: r.attribute,
            value: r.value.into(),
            tx_count: BigInt::from(r.tx_count),
            tx_id: BigInt::from(r.tx_id),
            valid_from: BigInt::from(r.valid_from),
            valid_to: BigInt::from(r.valid_to),
            asserted: r.asserted,
        }
    }
}

impl FactRecord {
    fn to_core(&self) -> Result<minigraf::FactRecord> {
        Ok(minigraf::FactRecord {
            entity: parse_uuid(&self.entity, "entity")?,
            attribute: self.attribute.clone(),
            value: self.value.to_core()?,
            tx_count: bigint_to_u64(&self.tx_count, "txCount")?,
            tx_id: bigint_to_u64(&self.tx_id, "txId")?,
            valid_from: bigint_to_i64(&self.valid_from, "validFrom")?,
            valid_to: bigint_to_i64(&self.valid_to, "validTo")?,
            asserted: self.asserted,
        })
    }
}

/// Which records a fact log returns. Every field is optional; the ones that
/// are set must all match.
#[napi(object)]
#[derive(Default)]
pub struct FactFilter {
    /// Keep these attributes (combined with `attributePrefixes`, either matches).
    pub attributes: Option<Vec<String>>,
    /// Keep attributes starting with one of these, such as `":ingestion/"`.
    pub attribute_prefixes: Option<Vec<String>>,
    /// Keep these entity UUID strings.
    pub entities: Option<Vec<String>>,
    /// Lowest `txCount` kept (inclusive).
    pub tx_from: Option<BigInt>,
    /// Highest `txCount` kept (inclusive).
    pub tx_to: Option<BigInt>,
    /// `"tx"` (default: ascending `txCount`) or `"storage"` (cheapest order).
    #[napi(ts_type = "'tx' | 'storage'")]
    pub order: Option<String>,
    /// In `"tx"` order, the most records held in memory at once.
    pub window: Option<i64>,
}

impl FactFilter {
    fn to_core(&self) -> Result<minigraf::FactFilter> {
        let mut f = minigraf::FactFilter::new();
        if let Some(attrs) = &self.attributes {
            f = f.attributes(attrs.iter().cloned());
        }
        for prefix in self.attribute_prefixes.iter().flatten() {
            f = f.attribute_prefix(prefix);
        }
        if let Some(entities) = &self.entities {
            let ids = entities
                .iter()
                .map(|e| parse_uuid(e, "entity"))
                .collect::<Result<Vec<_>>>()?;
            f = f.entities(ids);
        }
        if self.tx_from.is_some() || self.tx_to.is_some() {
            let lo = self
                .tx_from
                .as_ref()
                .map_or(Ok(0), |b| bigint_to_u64(b, "txFrom"))?;
            let hi = self
                .tx_to
                .as_ref()
                .map_or(Ok(u64::MAX), |b| bigint_to_u64(b, "txTo"))?;
            f = f.tx_range(lo..=hi);
        }
        match self.order.as_deref() {
            None => {}
            Some("tx") => f = f.order(minigraf::FactOrder::Tx),
            Some("storage") => f = f.order(minigraf::FactOrder::Storage),
            Some(other) => {
                return Err(invalid(format!("order {other:?} is not 'tx' or 'storage'")));
            }
        }
        if let Some(w) = self.window {
            f = f.window(to_usize(w, "window")?);
        }
        Ok(f)
    }
}

// ─── MiniGrafDb ───────────────────────────────────────────────────────────────

/// Thrown by every method once `close()` has run.
const CLOSED_MSG: &str = "database is closed";

#[napi]
pub struct MiniGrafDb {
    /// `None` once `close()` has run. JavaScript has no deterministic
    /// destructor, so the handle needs an explicit way to be dropped — see
    /// `close()`.
    inner: Arc<Mutex<Option<minigraf::Minigraf>>>,
    /// Every prepared query made from this handle, emptied by `close()` so
    /// that none keeps the file open.
    prepared: Arc<Registry>,
    /// Every write transaction begun on this handle, rolled back by
    /// `close()` (minigraf#824).
    transactions: Arc<TxRegistry>,
    cursors: Rc<CursorRegistry>,
    logs: RefCell<Vec<RcWeak<LogSlot>>>,
}

type CursorRegistry = RefCell<Vec<RcWeak<CursorSlot>>>;
type LogSlot = RefCell<Option<minigraf::FactLog>>;

/// The write transactions of one handle, by weak reference.
type TxRegistry = Mutex<Vec<Weak<TxSlot>>>;

/// The prepared queries of one handle, by weak reference.
type Registry = Mutex<Vec<Weak<PreparedSlot>>>;

/// List `query` under `db`'s handle and return it, or `closed()` if the
/// handle is closed. Done under the handle's lock, so a `close()` either ran
/// before (and the query is dropped) or runs after and empties the slot.
fn register(
    db: &Arc<Mutex<Option<minigraf::Minigraf>>>,
    registry: &Arc<Registry>,
    cursors: &Rc<CursorRegistry>,
    query: Arc<minigraf::PreparedQuery>,
    closed: impl FnOnce() -> Error,
) -> Result<PreparedQuery> {
    let guard = db.lock().map_err(|_| poisoned())?;
    if guard.is_none() {
        return Err(closed());
    }
    let slot = Arc::new(Mutex::new(Some(query)));
    let mut prepared = registry.lock().map_err(|_| poisoned())?;
    prepared.retain(|w| w.strong_count() > 0);
    prepared.push(Arc::downgrade(&slot));
    Ok(PreparedQuery {
        slot,
        db: db.clone(),
        registry: registry.clone(),
        cursors: cursors.clone(),
    })
}

#[napi]
impl MiniGrafDb {
    /// Open a file-backed database. Throws on error.
    ///
    /// Only one handle per file may be open in a process at a time. Call
    /// `close()` before reopening the same path — see `close()`.
    #[napi(constructor)]
    pub fn new(path: String) -> Result<Self> {
        let db = minigraf::Minigraf::open(&path)
            .map_err(|e| Error::new(Status::GenericFailure, e.to_string()))?;
        Ok(Self {
            inner: Arc::new(Mutex::new(Some(db))),
            prepared: Arc::default(),
            transactions: Arc::default(),
            cursors: Rc::default(),
            logs: RefCell::default(),
        })
    }

    /// Open an in-memory database. Throws on error.
    #[napi(factory)]
    pub fn in_memory() -> Result<Self> {
        let db = minigraf::Minigraf::in_memory()
            .map_err(|e| Error::new(Status::GenericFailure, e.to_string()))?;
        Ok(Self {
            inner: Arc::new(Mutex::new(Some(db))),
            prepared: Arc::default(),
            transactions: Arc::default(),
            cursors: Rc::default(),
            logs: RefCell::default(),
        })
    }

    /// Open a file-backed database with `options`. Throws on error.
    ///
    /// `MiniGrafDb.openWithOptions(path, { readOnly: true })` opens the file
    /// read-only: any number of read-only handles can share it, and writes
    /// throw API-014.
    #[napi(factory)]
    pub fn open_with_options(path: String, options: Option<OpenOptions>) -> Result<Self> {
        let db = minigraf::Minigraf::open_with_options(&path, options_to_core(options)?)
            .map_err(js_err)?;
        Ok(Self {
            inner: Arc::new(Mutex::new(Some(db))),
            prepared: Arc::default(),
            transactions: Arc::default(),
            cursors: Rc::default(),
            logs: RefCell::default(),
        })
    }

    /// Open a cursor over a `(query ...)`. Its answer is fixed when it opens.
    #[napi]
    pub fn query(&self, datalog: String) -> Result<Cursor> {
        let cursor = self.db()?.query(&datalog).map_err(js_err)?;
        Cursor::new(cursor, &self.inner, &self.cursors)
    }

    /// Stream every fact record that `filter` keeps. Checkpoints wait until
    /// the log is closed or read to the end.
    #[napi]
    pub fn fact_log(&self, filter: Option<FactFilter>) -> Result<FactLog> {
        let filter = filter.unwrap_or_default().to_core()?;
        let log = self.db()?.fact_log(&filter).map_err(js_err)?;
        let inner = Rc::new(RefCell::new(Some(log)));
        let mut logs = self.logs.borrow_mut();
        logs.retain(|w| w.strong_count() > 0);
        logs.push(Rc::downgrade(&inner));
        Ok(FactLog { inner })
    }

    /// Parse and validate a `(query ...)` once, for running many times with
    /// different bind values in its `$name` slots. Throws API-005/006/007 for
    /// a transact, retract or rule, and API-023 for a slot in an attribute
    /// position.
    #[napi]
    pub fn prepare(&self, datalog: String) -> Result<PreparedQuery> {
        let query = Arc::new(self.db()?.prepare(&datalog).map_err(js_err)?);
        register(&self.inner, &self.prepared, &self.cursors, query, || {
            Error::new(Status::GenericFailure, CLOSED_MSG)
        })
    }

    /// The transaction counter that `:as-of N` compares against.
    #[napi]
    pub fn current_tx_count(&self) -> Result<BigInt> {
        Ok(BigInt::from(self.db()?.current_tx_count()))
    }

    /// Begin a write transaction (minigraf#824). `options.synchronous`
    /// (`'full'` or `'normal'`) and `options.chunkFacts` apply to this
    /// transaction only; absent, they are the database's.
    ///
    /// ```js
    /// const tx = db.beginWrite()
    /// try {
    ///   tx.execute('(transact [[:alice :balance 90]])')
    ///   tx.commit()
    /// } finally {
    ///   tx.rollback() // does nothing once committed
    /// }
    /// ```
    ///
    /// While it is open, every other call on this database that reads or
    /// writes (`execute`, `query`, `factLog`, `prepare`, `checkpoint`,
    /// another `beginWrite`, a prepared query's runs) throws INT-001: there
    /// is one JavaScript thread, so nothing ever waits. Throws API-014 on a
    /// read-only database and API-017 for a negative `chunkFacts`.
    #[napi]
    pub fn begin_write(&self, options: Option<TxOptions>) -> Result<WriteTransaction> {
        let options = options.unwrap_or_default().to_core()?;
        let tx = self.db()?.begin_write_owned_with(options).map_err(js_err)?;
        // Listed under the handle's lock, as prepared queries are: a close()
        // either ran before (and the transaction is rolled back here) or
        // runs after and finds it.
        let guard = self.inner.lock().map_err(|_| poisoned())?;
        if guard.is_none() {
            tx.rollback();
            return Err(Error::new(Status::GenericFailure, CLOSED_MSG));
        }
        let slot = Arc::new(Mutex::new(Some(tx)));
        let mut transactions = self.transactions.lock().map_err(|_| poisoned())?;
        transactions.retain(|w| w.strong_count() > 0);
        transactions.push(Arc::downgrade(&slot));
        Ok(WriteTransaction { slot })
    }

    /// Execute a Datalog string. Returns a JSON string. Throws on error.
    #[napi]
    pub fn execute(&self, datalog: String) -> Result<String> {
        let result = self.db()?.execute(&datalog).map_err(js_err)?;
        Ok(query_result_to_json(result))
    }

    /// Flush the WAL to disk. Throws on error.
    #[napi]
    pub fn checkpoint(&self) -> Result<()> {
        self.db()?.checkpoint().map_err(js_err)
    }

    /// Register `predicate` under `name`, called in a query as
    /// `[(name ?v)]`. It receives a `FactValue` and returns a boolean.
    ///
    /// ```js
    /// db.registerPredicate('adult?', (v) => v.type === 'integer' && v.value >= 18n)
    /// ```
    ///
    /// A throw, or a result that is not a boolean, fails the query with
    /// QRY-014. A query already open does not see the function; every query
    /// opened afterwards does. Throws a `TypeError` when `predicate` is not a
    /// function, and INT-040 when `name` is taken.
    #[napi]
    pub fn register_predicate(
        &self,
        env: Env,
        name: String,
        #[napi(ts_arg_type = "(value: FactValue) => boolean")] predicate: Unknown,
    ) -> Result<()> {
        let f = function(&env, &predicate, "the predicate")?;
        let db = self.db()?;
        let f = udfs::hold(&env, f)?;
        db.try_register_predicate(&name, move |v| udfs::test(&f, v))
            .map_err(js_err)
    }

    /// Register an aggregate under `name`, used in `:find` as `(name ?v)`
    /// and as a window function with `:over`. `init()` returns a new
    /// accumulator for each group or window partition. `step(acc, value)`
    /// returns the updated accumulator. `finish(acc, count)` returns the
    /// result; `count` is the number of values passed to `step`. Minigraf
    /// calls these functions without a `this` value. The result can be a
    /// plain value or the same typed form used for prepared query bindings.
    ///
    /// ```js
    /// db.registerAggregate('product', {
    ///   init: () => 1n,
    ///   step: (acc, v) => acc * v.value,
    ///   finish: (acc) => acc,
    /// })
    /// ```
    ///
    /// A throw fails the query with QRY-014. Throws a `TypeError` when
    /// `init`, `step` or `finish` is not a function, and INT-040 when `name`
    /// is taken.
    #[napi]
    pub fn register_aggregate(
        &self,
        env: Env,
        name: String,
        #[napi(
            ts_arg_type = "{ init: () => unknown; step: (acc: any, value: FactValue) => unknown; finish: (acc: any, count: number) => boolean | number | bigint | string | null | FactValue }"
        )]
        aggregate: Unknown,
    ) -> Result<()> {
        let member = |key: &str| -> Result<sys::napi_value> {
            let f = match aggregate.get_type()? {
                ValueType::Object => {
                    // SAFETY: get_type() said Object.
                    let object: Object = unsafe { aggregate.cast() }?;
                    object.get::<Unknown>(key)?
                }
                _ => None,
            };
            let what = format!("the aggregate's {key}");
            match f {
                Some(f) => function(&env, &f, &what),
                None => Err(type_error(&env, &format!("{what} must be a function"))),
            }
        };
        let (init, step, finish) = (member("init")?, member("step")?, member("finish")?);
        let db = self.db()?;
        let (init, step, finish) = (
            udfs::hold(&env, init)?,
            udfs::hold(&env, step)?,
            udfs::hold(&env, finish)?,
        );
        db.try_register_aggregate(
            &name,
            move || udfs::init(&init),
            move |acc: &mut udfs::Held, v| udfs::step(&step, acc, v),
            move |acc, count| udfs::finish(&finish, acc, count),
        )
        .map_err(js_err)
    }

    /// Close the database and its prepared queries, cursors and fact logs.
    /// Later cursor and log batches return `null`, and cursor versions throw
    /// API-018. A running cursor batch
    /// releases its snapshot when it returns; an `execute()` already running
    /// finishes before the file lock is released.
    ///
    /// Inside a write transaction's statement, throws INT-001 without closing
    /// anything. Otherwise rolls back open transactions (API-018 afterwards).
    ///
    /// Call `close()` to release the file immediately. Dropping the last
    /// JavaScript reference to a `MiniGrafDb` does not release the file
    /// immediately. V8 may collect the object much later or not at all before exit.
    ///
    /// That matters because minigraf permits only one live handle per file per
    /// process (two would each cache their own page table and corrupt each
    /// other), so opening the same path again throws until the first handle is
    /// really gone. `close()` is the only way to make that happen on demand.
    ///
    /// Call `checkpoint()` first if you need to know the WAL was compacted;
    /// closing does that too, but cannot report a failure.
    ///
    /// Idempotent — closing an already-closed database is a no-op. Every other
    /// database method throws after a successful close.
    ///
    /// ```js
    /// const db = new MiniGrafDb(path)
    /// db.execute('(transact [[:bob :name "Bob"]])')
    /// db.checkpoint()
    /// db.close()
    ///
    /// const db2 = new MiniGrafDb(path) // fine: the first handle is gone
    /// ```
    #[napi]
    pub fn close(&self) -> Result<()> {
        let mut guard = self
            .inner
            .lock()
            .map_err(|_| Error::new(Status::GenericFailure, "mutex poisoned"))?;
        let mut registry = self.transactions.lock().map_err(|_| poisoned())?;
        let transactions: Vec<_> = registry.iter().filter_map(Weak::upgrade).collect();
        // Refuse reentry before releasing anything, including the weak lists.
        let mut locked = transactions
            .iter()
            .map(|slot| lock_tx(slot))
            .collect::<Result<Vec<_>>>()?;
        registry.clear();
        for tx in &mut locked {
            if let Some(tx) = tx.take() {
                tx.rollback();
            }
        }
        // A prepared query holds the file open too (core's PreparedQuery
        // keeps the storage), so release every one first.
        let prepared = std::mem::take(&mut *self.prepared.lock().map_err(|_| poisoned())?);
        for slot in prepared.iter().filter_map(Weak::upgrade) {
            if let Ok(mut q) = slot.lock() {
                *q = None;
            }
        }
        for slot in self.cursors.take().iter().filter_map(RcWeak::upgrade) {
            slot.close();
        }
        for slot in self.logs.take().iter().filter_map(RcWeak::upgrade) {
            slot.borrow_mut().take();
        }
        // Dropping the last Minigraf clone runs its Drop impl: a best-effort
        // checkpoint, then release of the sidecar `.graph.lock`.
        *guard = None;
        Ok(())
    }
}

impl MiniGrafDb {
    /// The database, cloned out of the handle so that no binding lock is
    /// held while the core runs: a user function may call back into this
    /// handle, even `close()` it. A call already running keeps its clone.
    fn db(&self) -> Result<minigraf::Minigraf> {
        let guard = self.inner.lock().map_err(|_| poisoned())?;
        guard
            .clone()
            .ok_or_else(|| Error::new(Status::GenericFailure, CLOSED_MSG))
    }
}

/// `f` as a function's raw value, or a `TypeError` naming `what`.
fn function(env: &Env, f: &Unknown, what: &str) -> Result<sys::napi_value> {
    if f.get_type()? == ValueType::Function {
        Ok(f.raw())
    } else {
        Err(type_error(env, &format!("{what} must be a function")))
    }
}

/// Throw a `TypeError`, returning the error that tells napi it is pending.
fn type_error(env: &Env, msg: &str) -> Error {
    match env.throw_type_error(msg, None) {
        Ok(()) => Error::new(Status::PendingException, msg),
        Err(e) => e,
    }
}

fn poisoned() -> Error {
    Error::new(Status::GenericFailure, "mutex poisoned")
}

// ─── Write transactions (minigraf#824) ───────────────────────────────────────

/// Options for `MiniGrafDb.beginWrite`. Every field is optional; an absent
/// field is the database's value.
#[napi(object)]
#[derive(Default)]
pub struct TxOptions {
    /// This transaction's WAL durability: `"full"` or `"normal"`.
    #[napi(ts_type = "'full' | 'normal'")]
    pub synchronous: Option<String>,
    /// Facts this transaction stages before a file database writes them in
    /// chunks. Clamped to 1..=1,000,000; negative throws API-017.
    pub chunk_facts: Option<i64>,
}

impl TxOptions {
    fn to_core(&self) -> Result<minigraf::TxOptions> {
        let mut o = minigraf::TxOptions::new();
        match self.synchronous.as_deref() {
            None => {}
            Some("full") => o = o.synchronous(minigraf::SyncMode::Full),
            Some("normal") => o = o.synchronous(minigraf::SyncMode::Normal),
            Some(other) => {
                return Err(invalid(format!(
                    "synchronous {other:?} is not 'full' or 'normal'"
                )));
            }
        }
        if let Some(v) = self.chunk_facts {
            o = o.chunk_facts(to_usize(v, "chunkFacts")?);
        }
        Ok(o)
    }
}

/// An open transaction, `None` once finished.
type TxSlot = Mutex<Option<minigraf::OwnedWriteTransaction>>;

/// One incoming scalar Ref. Sources are canonical lowercase UUID strings.
#[napi(object, object_from_js = false)]
pub struct IncomingRef {
    pub source: String,
    pub attribute: String,
}

/// Complete discovery. Link order is unspecified.
#[napi(object, object_from_js = false)]
pub struct IncomingRefsComplete {
    #[napi(ts_type = "'complete'")]
    pub status: String,
    pub links: Vec<IncomingRef>,
    pub records_examined: f64,
}

/// Exhaustion contains no partial links. Retry or abandon the delete.
#[napi(object, object_from_js = false)]
pub struct IncomingRefsExhausted {
    #[napi(ts_type = "'exhausted'")]
    pub status: String,
    #[napi(ts_type = "'links' | 'records'")]
    pub budget: String,
    pub records_examined: f64,
}

/// Convert a nonnegative safe integer cap to `usize`. Zero is not unlimited.
fn incoming_budget(n: f64, what: &str) -> Result<usize> {
    if !n.is_finite() || n.fract() != 0.0 || !(0.0..=MAX_SAFE_INTEGER as f64).contains(&n) {
        return Err(invalid(format!(
            "{what} must be an integer in 0..=Number.MAX_SAFE_INTEGER"
        )));
    }
    // The checked range fits in u64 exactly; try_from also checks 32-bit usize.
    usize::try_from(n as u64).map_err(|_| invalid(format!("{what} exceeds the native usize range")))
}

fn incoming_number(value: &Unknown, what: &str) -> Result<f64> {
    if value.get_type()? != ValueType::Number {
        return Err(invalid(format!("{what} must be a number")));
    }
    // SAFETY: checked Number above. Do not coerce strings, objects or bigint.
    unsafe { value.cast::<f64>() }
}

fn incoming_outcome(
    outcome: minigraf::IncomingRefs,
) -> Result<Either<IncomingRefsComplete, IncomingRefsExhausted>> {
    let count = |n: usize| {
        if n as u64 > MAX_SAFE_INTEGER as u64 {
            Err(Error::new(
                Status::GenericFailure,
                "[INT-000] incoming-reference record count exceeds the JS range",
            ))
        } else {
            Ok(n as f64)
        }
    };
    match outcome {
        minigraf::IncomingRefs::Complete {
            links,
            records_examined,
        } => Ok(Either::A(IncomingRefsComplete {
            status: "complete".into(),
            links: links
                .into_iter()
                .map(|link| IncomingRef {
                    source: link.source.to_string(),
                    attribute: link.attribute,
                })
                .collect(),
            records_examined: count(records_examined)?,
        })),
        minigraf::IncomingRefs::Exhausted {
            budget,
            records_examined,
        } => Ok(Either::B(IncomingRefsExhausted {
            status: "exhausted".into(),
            budget: match budget {
                minigraf::IncomingRefBudget::Links => "links",
                minigraf::IncomingRefBudget::Records => "records",
                _ => {
                    return Err(Error::new(
                        Status::GenericFailure,
                        "[INT-000] unsupported incoming-reference budget",
                    ));
                }
            }
            .into(),
            records_examined: count(records_examined)?,
        })),
        _ => Err(Error::new(
            Status::GenericFailure,
            "[INT-000] unsupported incoming-reference outcome",
        )),
    }
}

/// A write transaction from `MiniGrafDb.beginWrite`.
///
/// `execute` runs one statement inside it: a `transact`/`retract`/`update` is staged
/// and returns `{"ok":true}`, a `query` reads the committed facts plus the
/// staged ones, and a `rule` is registered at once (a rollback keeps it). A
/// statement that throws stages nothing and leaves the transaction open.
/// `commit()` applies everything as one transaction; `rollback()` discards it.
///
/// After a commit (successful or not), a rollback, or the database's
/// `close()`, it is finished: `execute`, `executeWith`, `incomingRefs`, `commit`
/// and `commitWithVersion` throw API-018, and `rollback` does nothing. JavaScript's collector may never free an
/// abandoned one, which keeps the write lock: always end it, in a `finally`.
#[napi]
pub struct WriteTransaction {
    slot: Arc<TxSlot>,
}

#[napi]
impl WriteTransaction {
    /// Run one Datalog command inside the transaction. Returns the JSON
    /// `MiniGrafDb.execute` returns for the same core result.
    #[napi]
    pub fn execute(&self, datalog: String) -> Result<String> {
        let mut guard = lock_tx(&self.slot)?;
        let tx = guard.as_mut().ok_or_else(tx_finished)?;
        Ok(query_result_to_json(tx.execute(&datalog).map_err(js_err)?))
    }

    /// Run a query or bounded update with the same bind values as PreparedQuery.execute.
    /// Reentry throws INT-001, then finished/closed throws API-018, before conversion.
    #[napi]
    pub fn execute_with(
        &self,
        env: Env,
        datalog: String,
        #[napi(
            ts_arg_type = "Record<string, boolean | number | bigint | string | null | FactValue | Set<boolean | number | bigint | string | null | FactValue> | { type: 'set'; value: Array<boolean | number | bigint | string | null | FactValue> } | { type: 'entity'; value: string } | { type: 'txCount' | 'timestamp'; value: number | bigint } | { type: 'anyValidTime' }> | null"
        )]
        bindings: Option<Unknown>,
    ) -> Result<String> {
        self.execute_with_bindings(&datalog, || read_bindings(&env, bindings))
    }

    /// Discover scalar Refs in the current write view, ignoring valid time.
    /// Keywords, strings and refs inside sets are excluded. Both budgets must
    /// be finite integer numbers in 0..=Number.MAX_SAFE_INTEGER, also fitting
    /// native usize. Zero is a cap; no value disables either limit. Look up references before
    /// staging deletes. Continue only on complete; on exhausted, retry with
    /// higher limits or skip the deletes.
    /// Exhaustion does not undo earlier writes. Reentry throws INT-001, then
    /// finished/closed throws API-018, before invalid arguments throw API-017.
    #[napi]
    pub fn incoming_refs(
        &self,
        #[napi(ts_arg_type = "string")] target: Unknown,
        #[napi(ts_arg_type = "number")] max_links: Unknown,
        #[napi(ts_arg_type = "number")] max_records: Unknown,
    ) -> Result<Either<IncomingRefsComplete, IncomingRefsExhausted>> {
        self.incoming_refs_with(|| {
            if target.get_type()? != ValueType::String {
                return Err(invalid("target must be a UUID string".into()));
            }
            // SAFETY: checked String above; conversion is deferred past lifecycle checks.
            let target = unsafe { target.cast::<String>() }?;
            Ok((
                target,
                incoming_number(&max_links, "maxLinks")?,
                incoming_number(&max_records, "maxRecords")?,
            ))
        })
    }

    /// Commit the staged changes as one transaction. An error does not mean
    /// that the changes were rolled back: checkpointing and WAL cleanup can
    /// fail after the changes are applied. Once this method takes the
    /// transaction, it finishes it even on error.
    #[napi]
    pub fn commit(&self) -> Result<()> {
        self.commit_versioned().map(|_| ())
    }

    /// `commit()`, returning the transaction number recorded on the committed
    /// facts, or `null` when there were none. Compare it with a cursor's
    /// `snapshotVersion()` on the same open database. An error gives no
    /// number, even if reads already show the facts.
    #[napi(ts_return_type = "bigint | null")]
    pub fn commit_with_version(&self) -> Result<Option<BigInt>> {
        Ok(self.commit_versioned()?.map(BigInt::from))
    }

    /// Discard every staged change. Does nothing on a finished transaction.
    #[napi]
    pub fn rollback(&self) -> Result<()> {
        if let Some(tx) = lock_tx(&self.slot)?.take() {
            tx.rollback();
        }
        Ok(())
    }

    /// Whether the transaction is still open.
    #[napi(getter)]
    pub fn is_open(&self) -> bool {
        self.slot.lock().is_ok_and(|g| g.is_some())
    }
}

impl WriteTransaction {
    fn commit_versioned(&self) -> Result<Option<u64>> {
        let tx = lock_tx(&self.slot)?.take().ok_or_else(tx_finished)?;
        tx.commit_with_version().map_err(js_err)
    }

    fn execute_with_bindings(
        &self,
        datalog: &str,
        bindings: impl FnOnce() -> Result<Vec<(String, minigraf::BindValue)>>,
    ) -> Result<String> {
        let mut guard = lock_tx(&self.slot)?;
        let tx = guard.as_mut().ok_or_else(tx_finished)?;
        let binds = bindings()?;
        Ok(query_result_to_json(
            tx.execute_with(datalog, &as_slice(&binds))
                .map_err(js_err)?,
        ))
    }

    /// Defer JS conversion so reentry and finished take precedence even over
    /// wrong argument types. Rust tests exercise the same guarded core path.
    fn incoming_refs_with(
        &self,
        arguments: impl FnOnce() -> Result<(String, f64, f64)>,
    ) -> Result<Either<IncomingRefsComplete, IncomingRefsExhausted>> {
        let mut guard = lock_tx(&self.slot)?;
        let tx = guard.as_mut().ok_or_else(tx_finished)?;
        let (target, max_links, max_records) = arguments()?;
        let target = parse_uuid(&target, "incoming-reference target")?;
        let limits = minigraf::IncomingRefLimits::new(
            incoming_budget(max_links, "maxLinks")?,
            incoming_budget(max_records, "maxRecords")?,
        );
        incoming_outcome(tx.incoming_refs(target, limits).map_err(js_err)?)
    }
}

// Only the JavaScript thread calls in; a held slot means callback reentry.
fn lock_tx(
    slot: &TxSlot,
) -> Result<std::sync::MutexGuard<'_, Option<minigraf::OwnedWriteTransaction>>> {
    match slot.try_lock() {
        Ok(guard) => Ok(guard),
        Err(std::sync::TryLockError::WouldBlock) => Err(Error::new(
            Status::GenericFailure,
            "[INT-001] a write transaction is already in progress on this thread; \
             a user function cannot call the transaction it runs in",
        )),
        Err(std::sync::TryLockError::Poisoned(_)) => Err(poisoned()),
    }
}

/// API-018: a call on a finished transaction.
fn tx_finished() -> Error {
    js_err(MinigrafError::closed("write transaction"))
}

// ─── Prepared queries ────────────────────────────────────────────────────────

/// A prepared query, `None` once its database is closed. Shared, so that a
/// run holds no lock: a user function may run the same query again.
type PreparedSlot = Mutex<Option<Arc<minigraf::PreparedQuery>>>;

/// A query parsed once by `MiniGrafDb.prepare`, run with bind values.
///
/// A boolean, a string, `null`, a `bigint` and a `number` (an integer when
/// `Number.isInteger` accepts it, else a float) bind as values. The typed
/// forms are `FactValue` (`{ type: 'float', value: 2 }` for a float with no
/// fraction, `'keyword'`, `'ref'`, ...), `{ type: 'entity', value: uuid }`,
/// `{ type: 'txCount' | 'timestamp', value }` and `{ type: 'anyValidTime' }`.
/// A set binds as `{ type: 'set', value: [...] }` or a JS `Set` (minigraf#316):
/// its elements are plain values or typed value forms; an element in another
/// form is API-017 and a set inside a set API-021.
/// Anything else is a `TypeError`. Each run reads the database as it is then;
/// after the database's `close()` every call throws API-018.
#[napi]
pub struct PreparedQuery {
    slot: Arc<PreparedSlot>,
    /// The handle and its registry, for the queries the setters derive.
    db: Arc<Mutex<Option<minigraf::Minigraf>>>,
    registry: Arc<Registry>,
    cursors: Rc<CursorRegistry>,
}

#[napi]
impl PreparedQuery {
    /// Run the query with `bindings` and return its result as JSON, encoded
    /// like `MiniGrafDb.execute`. A missing slot throws API-022 and a bind
    /// value of the wrong kind API-024.
    #[napi]
    pub fn execute(
        &self,
        env: Env,
        #[napi(
            ts_arg_type = "Record<string, boolean | number | bigint | string | null | FactValue | Set<boolean | number | bigint | string | null | FactValue> | { type: 'set'; value: Array<boolean | number | bigint | string | null | FactValue> } | { type: 'entity'; value: string } | { type: 'txCount' | 'timestamp'; value: number | bigint } | { type: 'anyValidTime' }>"
        )]
        bindings: Option<Unknown>,
    ) -> Result<String> {
        let binds = read_bindings(&env, bindings)?;
        let result = self.with_query(|q| q.execute(&as_slice(&binds)))?;
        Ok(query_result_to_json(result))
    }

    /// Run the query with `bindings` and return a cursor over its rows. The
    /// answer is fixed when the cursor opens.
    #[napi]
    pub fn query(
        &self,
        env: Env,
        #[napi(
            ts_arg_type = "Record<string, boolean | number | bigint | string | null | FactValue | Set<boolean | number | bigint | string | null | FactValue> | { type: 'set'; value: Array<boolean | number | bigint | string | null | FactValue> } | { type: 'entity'; value: string } | { type: 'txCount' | 'timestamp'; value: number | bigint } | { type: 'anyValidTime' }>"
        )]
        bindings: Option<Unknown>,
    ) -> Result<Cursor> {
        let binds = read_bindings(&env, bindings)?;
        let cursor = self.with_query(|q| q.query(&as_slice(&binds)))?;
        Cursor::new(cursor, &self.db, &self.cursors)
    }

    /// A new prepared query that may derive at most `n` facts; this one is
    /// unchanged. An allowed `:max-derived-facts` or `:max-results` in the
    /// query still overrides it. 2^53 - 1 (`Number.MAX_SAFE_INTEGER`) or more
    /// means no limit; negative is API-017. Not gated by `allowOverrides`.
    /// The database's `close()` closes it too (API-018 after).
    #[napi]
    pub fn with_max_derived_facts(&self, n: i64) -> Result<PreparedQuery> {
        let n = to_limit(n, "maxDerivedFacts")?;
        self.derive(|q| q.with_max_derived_facts(n))
    }

    /// A new prepared query that may hold at most `bytes` bytes (QRY-012
    /// beyond); this one is unchanged. `0` lets only queries that hold no
    /// state run. Takes its argument as `withMaxDerivedFacts` does.
    #[napi]
    pub fn with_query_memory_limit(&self, bytes: i64) -> Result<PreparedQuery> {
        let bytes = to_limit(bytes, "queryMemoryLimit")?;
        self.derive(|q| q.with_query_memory_limit(bytes))
    }

    /// A new prepared query whose rule strata may run at most `n` rounds
    /// (INT-020 beyond); this one is unchanged. An allowed `:max-iterations`
    /// in the query still overrides it. Takes its argument as
    /// `withMaxDerivedFacts` does.
    #[napi]
    pub fn with_max_iterations(&self, n: i64) -> Result<PreparedQuery> {
        let n = to_limit(n, "maxIterations")?;
        self.derive(|q| q.with_max_iterations(n))
    }
}

impl PreparedQuery {
    /// A copy with `set` applied, listed under the same handle.
    fn derive(
        &self,
        set: impl FnOnce(minigraf::PreparedQuery) -> minigraf::PreparedQuery,
    ) -> Result<PreparedQuery> {
        let q = self.with_query(|q| Ok(q.clone()))?;
        register(
            &self.db,
            &self.registry,
            &self.cursors,
            Arc::new(set(q)),
            || js_err(MinigrafError::closed("database")),
        )
    }

    fn with_query<T>(
        &self,
        f: impl FnOnce(&minigraf::PreparedQuery) -> std::result::Result<T, MinigrafError>,
    ) -> Result<T> {
        let q = self
            .slot
            .lock()
            .map_err(|_| poisoned())?
            .clone()
            .ok_or_else(|| js_err(MinigrafError::closed("database")))?;
        f(&q).map_err(js_err)
    }
}

fn as_slice(binds: &[(String, minigraf::BindValue)]) -> Vec<(&str, minigraf::BindValue)> {
    binds.iter().map(|(n, v)| (n.as_str(), v.clone())).collect()
}

/// Why a JavaScript value is not a bind value.
enum BindError {
    /// Not a bind value at all: thrown as a `TypeError`.
    Type(String),
    /// A typed value that does not fit its type, and other errors.
    Napi(Error),
}

impl From<Error> for BindError {
    fn from(e: Error) -> Self {
        BindError::Napi(e)
    }
}

fn read_bindings(
    env: &Env,
    bindings: Option<Unknown>,
) -> Result<Vec<(String, minigraf::BindValue)>> {
    read_bindings_inner(bindings).map_err(|e| match e {
        BindError::Napi(e) => e,
        BindError::Type(msg) => type_error(env, &msg),
    })
}

fn read_bindings_inner(
    bindings: Option<Unknown>,
) -> std::result::Result<Vec<(String, minigraf::BindValue)>, BindError> {
    let Some(bindings) = bindings else {
        return Ok(Vec::new());
    };
    match bindings.get_type()? {
        ValueType::Undefined | ValueType::Null => return Ok(Vec::new()),
        ValueType::Object if !bindings.is_array()? => {}
        _ => {
            return Err(BindError::Type(
                "bindings must be an object of slot name to bind value".into(),
            ));
        }
    }
    // SAFETY: get_type() said Object.
    let object: Object = unsafe { bindings.cast() }?;
    let values: HashMap<String, Unknown> = unsafe { bindings.cast() }?;
    Object::keys(&object)?
        .into_iter()
        .map(|name| {
            let v = values
                .get(&name)
                .ok_or_else(|| BindError::Type(format!("slot ${name} has no value")))?;
            let bind = bind_value(&format!("slot ${name}"), v)?;
            Ok((name, bind))
        })
        .collect()
}

/// `v` as a bind value; `what` names it in errors, such as `slot $name`.
fn bind_value(what: &str, v: &Unknown) -> std::result::Result<minigraf::BindValue, BindError> {
    use minigraf::BindValue as B;
    // SAFETY: each cast follows the get_type() it matches.
    Ok(match v.get_type()? {
        ValueType::Boolean => B::Val(Value::Boolean(unsafe { v.cast::<bool>() }?)),
        ValueType::Null => B::Val(Value::Null),
        ValueType::String => B::Val(Value::String(unsafe { v.cast::<String>() }?)),
        ValueType::BigInt => B::Val(Value::Integer(bigint_to_i64(
            &unsafe { v.cast::<BigInt>() }?,
            what,
        )?)),
        ValueType::Number => {
            let f = unsafe { v.cast::<f64>() }?;
            if is_integer(f) {
                B::Val(Value::Integer(number_to_i64(f, what)?))
            } else {
                B::Val(Value::Float(f))
            }
        }
        ValueType::Object if !v.is_array()? => {
            let object: Object = unsafe { v.cast() }?;
            // A getter that throws propagates its error.
            let kind = match object.get::<Unknown>("type")? {
                Some(k) if k.get_type()? == ValueType::String => {
                    Some(unsafe { k.cast::<String>() }?)
                }
                _ => None,
            };
            match kind.and_then(|k| typed_value(what, &k, &object).transpose()) {
                Some(bind) => bind?,
                None => return Err(not_a_bind_value(what)),
            }
        }
        _ => return Err(not_a_bind_value(what)),
    })
}

fn not_a_bind_value(what: &str) -> BindError {
    BindError::Type(format!(
        "{what}: a bind value is a boolean, number, bigint, string, null or {{type, value}} object"
    ))
}

/// `Number.isInteger`.
fn is_integer(f: f64) -> bool {
    f.is_finite() && f.trunc() == f
}

/// A whole `number` as an `i64`; API-017 outside its range.
fn number_to_i64(f: f64, what: &str) -> Result<i64> {
    // -2^63 is exact as an f64, and 2^63 is the first whole f64 past i64::MAX.
    if (i64::MIN as f64..-(i64::MIN as f64)).contains(&f) {
        Ok(f as i64)
    } else {
        Err(invalid(format!(
            "{what}: {f} does not fit in a signed 64-bit integer"
        )))
    }
}

/// A typed `{ type, value }` form, or `None` if `kind` names no type.
fn typed_value(
    what: &str,
    kind: &str,
    object: &Object,
) -> std::result::Result<Option<minigraf::BindValue>, BindError> {
    use minigraf::BindValue as B;
    let element = |i: usize| format!("{what}[{i}]");
    let what = format!("{what} of type {kind:?}");
    let mismatch = || {
        BindError::Napi(invalid(format!(
            "{what}: the value does not match the type"
        )))
    };
    let value: Option<Unknown> = object.get("value")?;
    let string = || -> std::result::Result<String, BindError> {
        match &value {
            Some(v) if v.get_type()? == ValueType::String => Ok(unsafe { v.cast::<String>() }?),
            _ => Err(mismatch()),
        }
    };
    let integer = || -> std::result::Result<i64, BindError> {
        match &value {
            Some(v) if v.get_type()? == ValueType::BigInt => {
                Ok(bigint_to_i64(&unsafe { v.cast::<BigInt>() }?, &what)?)
            }
            Some(v) if v.get_type()? == ValueType::Number => {
                let f = unsafe { v.cast::<f64>() }?;
                if is_integer(f) {
                    Ok(number_to_i64(f, &what)?)
                } else {
                    Err(mismatch())
                }
            }
            _ => Err(mismatch()),
        }
    };
    Ok(Some(match kind {
        "string" => B::Val(Value::String(string()?)),
        "keyword" => B::Val(Value::Keyword(string()?)),
        "boolean" => match &value {
            Some(v) if v.get_type()? == ValueType::Boolean => {
                B::Val(Value::Boolean(unsafe { v.cast::<bool>() }?))
            }
            _ => return Err(mismatch()),
        },
        "integer" => B::Val(Value::Integer(integer()?)),
        "float" => match &value {
            Some(v) if v.get_type()? == ValueType::Number => {
                B::Val(Value::Float(unsafe { v.cast::<f64>() }?))
            }
            _ => return Err(mismatch()),
        },
        "ref" => B::Val(Value::Ref(parse_uuid(&string()?, &what)?)),
        "entity" => B::Entity(parse_uuid(&string()?, &what)?),
        "txCount" => {
            let n = integer()?;
            B::TxCount(u64::try_from(n).map_err(|_| invalid(format!("{what}: {n} is negative")))?)
        }
        "timestamp" => B::Timestamp(integer()?),
        "set" => match &value {
            Some(v) if v.is_array()? => {
                // SAFETY: is_array() said Array.
                let elements: Vec<Unknown> = unsafe { v.cast() }?;
                let values = elements
                    .iter()
                    .enumerate()
                    .map(|(i, e)| match bind_value(&element(i), e)? {
                        B::Val(v) => Ok(v),
                        _ => Err(BindError::Napi(invalid(format!(
                            "{what}: element {i} is not a value"
                        )))),
                    })
                    .collect::<std::result::Result<Vec<_>, BindError>>()?;
                B::Val(Value::Set(minigraf::ValueSet::new(values).map_err(js_err)?))
            }
            _ => return Err(mismatch()),
        },
        // These two take no value.
        "null" if value.is_none() => B::Val(Value::Null),
        "anyValidTime" if value.is_none() => B::AnyValidTime,
        "null" | "anyValidTime" => return Err(mismatch()),
        _ => return Ok(None),
    }))
}

// ─── Cursor ──────────────────────────────────────────────────────────────────

/// The rows of one query answer, in batches. Iterable over rows.
#[napi]
pub struct Cursor {
    vars: Vec<String>,
    slot: Rc<CursorSlot>,
}

enum CursorState {
    Reading(minigraf::Cursor),
    /// The end was reached. The core cursor is dropped to release its
    /// snapshot, so the outcome of its version lookup is kept.
    Ended(std::result::Result<u64, String>),
}

struct CursorSlot {
    /// `None` after `close()`. Borrowed while a batch is read, which may call
    /// a user function that reads this cursor again.
    inner: RefCell<Option<CursorState>>,
    /// Set by a `close()` made while a batch is read; the read then drops it.
    closed: Cell<bool>,
}

impl Cursor {
    fn new(
        cursor: minigraf::Cursor,
        db: &Mutex<Option<minigraf::Minigraf>>,
        registry: &CursorRegistry,
    ) -> Result<Self> {
        let guard = db.lock().map_err(|_| poisoned())?;
        if guard.is_none() {
            return Err(js_err(MinigrafError::closed("database")));
        }
        let vars = cursor.vars().to_vec();
        let slot = Rc::new(CursorSlot {
            inner: RefCell::new(Some(CursorState::Reading(cursor))),
            closed: Cell::new(false),
        });
        let mut cursors = registry.borrow_mut();
        cursors.retain(|w| w.strong_count() > 0);
        cursors.push(Rc::downgrade(&slot));
        Ok(Cursor { vars, slot })
    }
}

impl CursorSlot {
    fn state(&self) -> Result<RefMut<'_, Option<CursorState>>> {
        self.inner.try_borrow_mut().map_err(|_| {
            Error::new(
                Status::GenericFailure,
                "the cursor is already reading a batch",
            )
        })
    }

    fn close(&self) {
        self.closed.set(true);
        // While a batch is read, the read releases it when it returns.
        if let Ok(mut inner) = self.inner.try_borrow_mut() {
            *inner = None;
        }
    }
}

#[napi]
impl Cursor {
    /// The `:find` variables, in column order.
    #[napi]
    pub fn vars(&self) -> Vec<String> {
        self.vars.clone()
    }

    /// The next batch of at most `maxRows` rows (0 counts as 1), as a JSON
    /// array of rows encoded like `execute()`'s `results`; `null` at the end
    /// or after the cursor or its database is closed. A batch is never empty.
    ///
    /// A callback's `nextBatch()` call fails if it calls the cursor that
    /// invoked it and the cursor is still open.
    #[napi]
    pub fn next_batch(&self, max_rows: u32) -> Result<Option<String>> {
        if self.slot.closed.get() {
            return Ok(None);
        }
        let mut inner = self.slot.state()?;
        let Some(CursorState::Reading(cursor)) = inner.as_mut() else {
            return Ok(None);
        };
        let batch = cursor.next_batch(max_rows as usize);
        if self.slot.closed.get() {
            *inner = None;
            return Ok(None);
        }
        match batch.map_err(js_err)? {
            Some(batch) => Ok(Some(rows_to_json(batch.rows()))),
            None => {
                let version = cursor.snapshot_version().map_err(|e| e.to_string());
                *inner = Some(CursorState::Ended(version));
                Ok(None)
            }
        }
    }

    /// The newest transaction number recorded in the history this cursor
    /// reads, or `0n` for an empty history. Filters, later commits and the
    /// rows read so far do not change it. On one open database, until its
    /// counter runs out, this is at least the number from
    /// `commitWithVersion()` exactly when the history includes that commit.
    ///
    /// Throws API-018 after the cursor or its database is closed. A failed
    /// lookup can be retried while rows remain. If the lookup made at the end
    /// fails, this throws that error from then on.
    ///
    /// A callback's `snapshotVersion()` call fails if it calls the cursor
    /// that invoked it and the cursor is still open.
    #[napi(ts_return_type = "bigint")]
    pub fn snapshot_version(&self) -> Result<BigInt> {
        let closed = || js_err(MinigrafError::closed("cursor"));
        if self.slot.closed.get() {
            return Err(closed());
        }
        let version = match self.slot.state()?.as_ref().ok_or_else(closed)? {
            CursorState::Reading(cursor) => cursor.snapshot_version().map_err(js_err)?,
            CursorState::Ended(version) => version
                .clone()
                .map_err(|e| Error::new(Status::GenericFailure, e))?,
        };
        Ok(BigInt::from(version))
    }

    /// Release the cursor. Later `nextBatch()` calls return `null`, and
    /// `snapshotVersion()` throws API-018.
    #[napi]
    pub fn close(&self) {
        self.slot.close();
    }
}

// ─── FactLog ─────────────────────────────────────────────────────────────────

/// A forward-only stream of fact records from `MiniGrafDb.factLog`.
/// Iterable over records.
#[napi]
pub struct FactLog {
    inner: Rc<LogSlot>,
}

#[napi]
impl FactLog {
    /// The next batch of at most `maxRecords` records (0 counts as 1); `null`
    /// at the end or after the log or its database is closed. A batch is never empty.
    #[napi]
    pub fn next_batch(&mut self, max_records: u32) -> Result<Option<Vec<FactRecord>>> {
        let mut inner = self.inner.borrow_mut();
        let Some(log) = inner.as_mut() else {
            return Ok(None);
        };
        match log.next_batch(max_records as usize) {
            Ok(Some(batch)) => Ok(Some(batch.into_iter().map(FactRecord::from).collect())),
            Ok(None) => {
                *inner = None;
                Ok(None)
            }
            Err(e) => {
                *inner = None;
                Err(js_err(e))
            }
        }
    }

    /// Stop reading and release the database.
    #[napi]
    pub fn close(&mut self) {
        self.inner.borrow_mut().take();
    }
}

// ─── LogWriter ───────────────────────────────────────────────────────────────

/// Builds a new database file from fact records, keeping their transaction
/// and valid-time bounds. The file is built at `<path>.partial` and renamed
/// into place by `finish()`. Call `close()` (for example in `finally`) to
/// abandon an unfinished build; it is a no-op after `finish()`.
#[napi]
pub struct LogWriter {
    /// `None` after `finish()` or `close()`.
    inner: Option<minigraf::LogWriter>,
}

fn writer_closed() -> Error {
    js_err(MinigrafError::closed("log writer"))
}

#[napi]
impl LogWriter {
    /// Start building a new database at `path` (STG-043 if it exists).
    #[napi(factory)]
    pub fn create(path: String, options: Option<OpenOptions>) -> Result<Self> {
        let writer =
            minigraf::LogWriter::create(&path, options_to_core(options)?).map_err(js_err)?;
        Ok(Self {
            inner: Some(writer),
        })
    }

    /// Append one record. A rejected record changes nothing.
    #[napi]
    pub fn append(&mut self, record: FactRecord) -> Result<()> {
        let record = record.to_core()?;
        let writer = self.inner.as_mut().ok_or_else(writer_closed)?;
        writer.append(&record).map_err(js_err)
    }

    /// Append `records` in order, stopping at the first rejected one. Its
    /// error ends with `(batch index N)`; the records before it stay appended.
    #[napi]
    pub fn append_batch(&mut self, records: Vec<FactRecord>) -> Result<()> {
        let writer = self.inner.as_mut().ok_or_else(writer_closed)?;
        for (i, record) in records.iter().enumerate() {
            record
                .to_core()
                .and_then(|r| writer.append(&r).map_err(js_err))
                .map_err(|e| Error::new(e.status, format!("{} (batch index {i})", e.reason)))?;
        }
        Ok(())
    }

    /// Close the open transaction and raise the counter to `txCount`.
    #[napi]
    pub fn advance_tx_count(&mut self, tx_count: BigInt) -> Result<()> {
        let tx_count = bigint_to_u64(&tx_count, "txCount")?;
        let writer = self.inner.as_mut().ok_or_else(writer_closed)?;
        writer.advance_tx_count(tx_count).map_err(js_err)
    }

    /// The highest `txCount` appended or advanced to.
    #[napi]
    pub fn tx_count(&self) -> Result<BigInt> {
        let writer = self.inner.as_ref().ok_or_else(writer_closed)?;
        Ok(BigInt::from(writer.tx_count()))
    }

    /// Commit every record and rename the file into place. Later calls throw
    /// API-018.
    #[napi]
    pub fn finish(&mut self) -> Result<()> {
        let writer = self.inner.take().ok_or_else(writer_closed)?;
        writer.finish().map_err(js_err)
    }

    /// Abandon an unfinished build, deleting `<path>.partial`. A no-op after
    /// `finish()` or `close()`.
    #[napi]
    pub fn close(&mut self) {
        self.inner = None;
    }

    /// `false` once `finish()` or `close()` has been called.
    #[napi]
    pub fn is_open(&self) -> bool {
        self.inner.is_some()
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod transaction_tests {
    use super::*;

    const NAMES: &str = "(query [:find ?n :where [?e :person/name ?n]])";

    fn names(db: &MiniGrafDb) -> String {
        db.execute(NAMES.into()).expect("query")
    }

    /// Dropping the last reference to an open transaction (what napi's
    /// finalizer does) rolls it back and frees the write lock (minigraf#824).
    #[test]
    fn dropped_transaction_rolls_back_and_frees_the_lock() {
        let db = MiniGrafDb::in_memory().expect("open");
        db.execute(r#"(transact [[:alice :person/name "Alice"]])"#.into())
            .expect("setup");
        let tx = db.begin_write(None).expect("begin");
        tx.execute(r#"(transact [[:bob :person/name "Bob"]])"#.into())
            .expect("stage");
        drop(tx);
        assert!(
            !names(&db).contains("Bob"),
            "the dropped transaction rolled back"
        );
        db.execute(r#"(transact [[:carol :person/name "Carol"]])"#.into())
            .expect("the write lock is free");
        let tx = db.begin_write(None).expect("a new begin works");
        tx.rollback().expect("rollback");
    }

    /// A transaction dropped after `close()` was already finished by it; the
    /// drop does nothing, and the file reopens.
    #[test]
    fn dropped_after_close_is_harmless() {
        let dir = std::env::temp_dir().join(format!("minigraf_node_tx_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("dir");
        let path = dir.join("g.graph").to_str().expect("utf-8").to_string();
        let db = MiniGrafDb::new(path.clone()).expect("open");
        let tx = db.begin_write(None).expect("begin");
        tx.execute(r#"(transact [[:bob :person/name "Bob"]])"#.into())
            .expect("stage");
        db.close().expect("close");
        assert!(!tx.is_open(), "close finished it");
        drop(tx);
        let again = MiniGrafDb::new(path).expect("reopen");
        assert!(!names(&again).contains("Bob"), "nothing of the transaction");
        again.close().expect("close");
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod update_tests;

#[cfg(all(test, unix))]
mod version_tests;
