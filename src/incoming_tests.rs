use super::*;
use std::collections::BTreeSet;

const TARGET: &str = "82958a33-8334-5ef8-ae38-de39ce3fab69";
const SOURCE: &str = "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee";

fn lookup(
    tx: &WriteTransaction,
    target: &str,
    links: f64,
    records: f64,
) -> Result<Either<IncomingRefsComplete, IncomingRefsExhausted>> {
    tx.incoming_refs_with(|| Ok((target.to_owned(), links, records)))
}

fn setup(tx: &WriteTransaction) {
    tx.execute(format!(
        r#"(transact [[#uuid "{SOURCE}" :edge #uuid "{TARGET}"]
        [#uuid "{SOURCE}" :other #uuid "{TARGET}"] [:alias :edge :target]
        [:text :edge "{TARGET}"] [:set :edge #{{#uuid "{TARGET}"}}]])"#
    ))
    .expect("stage");
}

fn complete(tx: &WriteTransaction, expected: &[&str]) {
    let max = (MAX_SAFE_INTEGER as u64).min(usize::MAX as u64) as f64;
    let Either::A(result) = lookup(tx, &TARGET.to_uppercase(), max, max).expect("lookup") else {
        panic!("expected complete");
    };
    assert_eq!(result.status, "complete");
    assert!(
        result.links.iter().all(|link| link.source == SOURCE),
        "canonical UUIDs"
    );
    assert_eq!(
        result
            .links
            .iter()
            .map(|link| link.attribute.as_str())
            .collect::<BTreeSet<_>>(),
        expected.iter().copied().collect()
    );
    assert_eq!(result.links.len(), expected.len());
    assert!(result.records_examined >= expected.len() as f64);
}

fn code<T>(result: Result<T>, code: &str) {
    let error = result.err().expect("must fail");
    assert!(
        error.reason.starts_with(&format!("[{code}]")),
        "{}",
        error.reason
    );
}

#[test]
fn incoming_refs_typed_outcomes_and_retry() {
    let db = MiniGrafDb::in_memory().expect("open");
    let tx = db.begin_write(None).expect("begin");
    let Either::A(empty) = lookup(&tx, TARGET, -0.0, 0.0).expect("empty") else {
        panic!("complete empty")
    };
    assert!(empty.links.is_empty());
    assert_eq!(empty.records_examined, 0.0);
    setup(&tx);
    complete(&tx, &[":edge", ":other"]);
    for (links, records, budget, examined) in [
        (1.0, 100.0, "links", 2.0),
        (2.0, 1.0, "records", 1.0),
        (0.0, 0.0, "records", 0.0),
    ] {
        let Either::B(result) = lookup(&tx, TARGET, links, records).expect("exhausted") else {
            panic!("expected exhaustion")
        };
        assert_eq!(result.status, "exhausted");
        assert_eq!(result.budget, budget);
        assert_eq!(result.records_examined, examined);
        assert!(result.records_examined <= records);
    }
    let Either::A(exact) = lookup(&tx, TARGET, 2.0, 100.0).expect("exact cap") else {
        panic!("expected complete")
    };
    assert_eq!(exact.links.len(), 2);
    complete(&tx, &[":edge", ":other"]);
    tx.rollback().expect("rollback");
    let next = db.begin_write(None).expect("begin");
    complete(&next, &[]);
}

#[test]
fn incoming_refs_commit_reopen_and_rollback() {
    let dir = std::env::temp_dir().join(format!("minigraf_node_incoming_{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("dir");
    let path = dir.join("g.graph").to_str().expect("utf-8").to_owned();
    let db = MiniGrafDb::new(path.clone()).expect("open");
    let tx = db.begin_write(None).expect("begin");
    setup(&tx);
    complete(&tx, &[":edge", ":other"]);
    tx.commit().expect("commit");
    code(lookup(&tx, "invalid", -1.0, f64::NAN), "API-018");
    db.close().expect("close");
    let db = MiniGrafDb::new(path).expect("reopen");
    let before = db.current_tx_count().expect("count").get_u64().1;
    let tx = db.begin_write(None).expect("begin");
    complete(&tx, &[":edge", ":other"]);
    tx.commit().expect("read-only commit");
    assert_eq!(db.current_tx_count().expect("count").get_u64().1, before);
    let tx = db.begin_write(None).expect("begin");
    tx.execute(format!(
        r#"(retract [[#uuid "{SOURCE}" :edge #uuid "{TARGET}"]])"#
    ))
    .expect("retract");
    complete(&tx, &[":other"]);
    tx.rollback().expect("rollback");
    code(lookup(&tx, "invalid", -1.0, -1.0), "API-018");
    let next = db.begin_write(None).expect("begin");
    complete(&next, &[":edge", ":other"]);
    db.close().expect("close");
    code(lookup(&next, "invalid", -1.0, -1.0), "API-018");
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn incoming_refs_invalid_arguments() {
    let db = MiniGrafDb::in_memory().expect("open");
    let tx = db.begin_write(None).expect("begin");
    code(lookup(&tx, "invalid", 1.0, 1.0), "API-017");
    for bad in [
        -1.0,
        0.5,
        f64::NAN,
        f64::INFINITY,
        f64::NEG_INFINITY,
        MAX_SAFE_INTEGER as f64 + 1.0,
        f64::MAX,
    ] {
        code(lookup(&tx, TARGET, bad, 1.0), "API-017");
        code(lookup(&tx, TARGET, 1.0, bad), "API-017");
    }
    #[cfg(target_pointer_width = "32")]
    for bad in [u32::MAX as f64 + 1.0, MAX_SAFE_INTEGER as f64] {
        code(lookup(&tx, TARGET, bad, 1.0), "API-017");
        code(lookup(&tx, TARGET, 1.0, bad), "API-017");
    }
    #[cfg(target_pointer_width = "64")]
    assert_eq!(
        incoming_budget(MAX_SAFE_INTEGER as f64, "budget").expect("exact cap"),
        MAX_SAFE_INTEGER as usize
    );
    assert!(tx.is_open());
    setup(&tx);
    complete(&tx, &[":edge", ":other"]);
    tx.commit().expect("commit after errors");
}

#[test]
fn incoming_refs_reentry_precedes_validation() {
    let db = MiniGrafDb::in_memory().expect("open");
    let slot = Arc::new(Mutex::new(None::<Weak<WriteTransaction>>));
    let seen = Arc::new(Mutex::new(0));
    let calls_tx = slot.clone();
    let calls_seen = seen.clone();
    db.inner
        .lock()
        .expect("db")
        .as_ref()
        .expect("open")
        .register_predicate("calls-its-tx?", move |_: &Value| {
            let tx = calls_tx
                .lock()
                .expect("slot")
                .as_ref()
                .expect("tx")
                .upgrade()
                .expect("live");
            code(lookup(&tx, TARGET, 2.0, 100.0), "INT-001");
            code(lookup(&tx, "invalid", -1.0, f64::NAN), "INT-001");
            code(
                tx.incoming_refs_with(|| panic!("validation ran during reentry")),
                "INT-001",
            );
            *calls_seen.lock().expect("seen") += 1;
            true
        })
        .expect("register");
    let tx = Arc::new(db.begin_write(None).expect("begin"));
    *slot.lock().expect("slot") = Some(Arc::downgrade(&tx));
    tx.execute("(transact [[:a :name \"A\"]])".into())
        .expect("stage");
    tx.execute("(query [:find ?n :where [?e :name ?n] [(calls-its-tx? ?n)]])".into())
        .expect("query");
    assert_eq!(*seen.lock().expect("seen"), 1);
    setup(&tx);
    complete(&tx, &[":edge", ":other"]);
    tx.commit().expect("commit");
    code(
        tx.incoming_refs_with(|| panic!("validation ran after finish")),
        "API-018",
    );
}
