use super::*;

const UPDATE: &str = "(update [:where [?e :task/status :draft] :retract [[?e $attr :draft]] :assert [[?e $attr $status]] :max-work $work :max-writes $writes])";
const QUERY: &str = "(query [:find ?s :where [?e :task/status ?s] :order-by [?s]])";

fn binds(work: i64, writes: i64) -> Vec<(String, minigraf::BindValue)> {
    use minigraf::BindValue::Val;
    vec![
        ("attr".into(), Val(Value::Keyword(":task/status".into()))),
        ("status".into(), Val(Value::Keyword(":ready".into()))),
        ("work".into(), Val(Value::Integer(work))),
        ("writes".into(), Val(Value::Integer(writes))),
    ]
}

fn run(
    tx: &WriteTransaction,
    q: &str,
    binds: Vec<(String, minigraf::BindValue)>,
) -> Result<String> {
    tx.execute_with_bindings(q, || Ok(binds))
}

fn code<T>(result: Result<T>, expected: &str) {
    let err = result.err().expect("must fail");
    assert!(
        err.reason.starts_with(&format!("[{expected}]")),
        "{}",
        err.reason
    );
}

#[test]
fn update_bindings_errors_and_atomic_retry() {
    let db = MiniGrafDb::in_memory().expect("open");
    code(db.execute(UPDATE.into()), "API-028");
    code(db.prepare(UPDATE.into()), "API-028");
    code(db.query(UPDATE.into()), "API-012");
    let tx = db.begin_write(None).expect("begin");
    tx.execute(
        "(transact [[:a :task/status :draft] [:b :task/status :draft] [:c :task/status :draft]])"
            .into(),
    )
    .expect("stage");
    let before = tx.execute(QUERY.into()).expect("before");
    for (work, writes, expected) in [(0, 6, "QRY-016"), (1000, 1, "QRY-017"), (-1, 6, "PRS-115")] {
        code(run(&tx, UPDATE, binds(work, writes)), expected);
        assert_eq!(tx.execute(QUERY.into()).expect("unchanged"), before);
    }
    code(run(&tx, UPDATE, vec![]), "API-022");
    let mut wrong = binds(1000, 6);
    wrong[0].1 = minigraf::BindValue::Val(Value::String(":task/status".into()));
    code(run(&tx, UPDATE, wrong), "API-024");
    code(tx.execute(UPDATE.into()), "API-010");
    for q in [
        "(transact [[:x :v 1]])",
        "(retract [[:a :task/status :draft]])",
        "(rule [(r ?e) [?e :task/status :draft]])",
    ] {
        code(run(&tx, q, vec![]), "API-029");
    }
    for (q, expected) in [
        (
            "(update [:where [?e :task/status ?s] :assert [[?e :x 1]] :retract [[?e :x 1]] :max-work 1000 :max-writes 0])",
            "QRY-018",
        ),
        (
            "(update [:where [?e :task/status ?s] :assert [[?e ?e 1]] :max-work 1000 :max-writes 10])",
            "QRY-020",
        ),
    ] {
        code(run(&tx, q, vec![]), expected);
        assert_eq!(tx.execute(QUERY.into()).expect("unchanged"), before);
    }
    assert_eq!(
        run(&tx, UPDATE, binds(1000, 6)).expect("retry"),
        "{\"ok\":true}"
    );
    let result: serde_json::Value = serde_json::from_str(&run(&tx, "(query [:find ?s :where [?e :task/status $status] [?e :task/status ?s] [(keyword? ?s)]])", binds(1000, 6)).expect("typed query")).expect("json");
    assert_eq!(
        result["results"],
        serde_json::json!([[":ready"], [":ready"], [":ready"]])
    );
    tx.commit().expect("commit");
    code(
        tx.execute_with_bindings("invalid", || panic!("conversion after finish")),
        "API-018",
    );
    let tx = db.begin_write(None).expect("begin");
    db.close().expect("close");
    code(
        tx.execute_with_bindings("invalid", || panic!("conversion after close")),
        "API-018",
    );
}

#[test]
fn update_reentry_and_udf_rejection() {
    let db = MiniGrafDb::in_memory().expect("open");
    let slot = Arc::new(Mutex::new(None::<Weak<WriteTransaction>>));
    let seen = Arc::new(Mutex::new(0));
    let callback_slot = slot.clone();
    let callback_seen = seen.clone();
    db.inner
        .lock()
        .expect("db")
        .as_ref()
        .expect("open")
        .register_predicate("reenter?", move |_: &Value| {
            let tx = callback_slot
                .lock()
                .expect("slot")
                .as_ref()
                .expect("tx")
                .upgrade()
                .expect("live");
            code(tx.execute("invalid".into()), "INT-001");
            code(
                tx.execute_with_bindings("invalid", || panic!("conversion during reentry")),
                "INT-001",
            );
            code(
                tx.incoming_refs_with(|| panic!("conversion during reentry")),
                "INT-001",
            );
            code(tx.commit(), "INT-001");
            code(tx.rollback(), "INT-001");
            *callback_seen.lock().expect("seen") += 1;
            true
        })
        .expect("register");
    let tx = Arc::new(db.begin_write(None).expect("begin"));
    *slot.lock().expect("slot") = Some(Arc::downgrade(&tx));
    tx.execute("(transact [[:a :task/status :draft]])".into())
        .expect("stage");
    let q = "(query [:find ?s :where [?e :task/status ?s] [(reenter? ?s)]])";
    tx.execute(q.into()).expect("execute query");
    run(&tx, q, vec![]).expect("typed query");
    assert_eq!(*seen.lock().expect("seen"), 2);
    code(
        run(
            &tx,
            "(update [:where [?e :task/status ?s] [(reenter? ?s)] :assert [[?e :x 1]] :max-work 100 :max-writes 10])",
            vec![],
        ),
        "QRY-019",
    );
    assert_eq!(*seen.lock().expect("seen"), 2);
    run(&tx, UPDATE, binds(1000, 2)).expect("still usable");
    tx.rollback().expect("rollback");
}

#[test]
fn empty_update_does_not_take_a_transaction_count() {
    let db = MiniGrafDb::in_memory().expect("open");
    let before = db.current_tx_count().expect("count").get_u64().1;
    let tx = db.begin_write(None).expect("begin");
    let q = "(update [:where [?e :absent ?v] :assert [[?e :copy ?v]] :max-work 0 :max-writes 0])";
    assert_eq!(tx.execute(q.into()).expect("literal"), "{\"ok\":true}");
    assert_eq!(run(&tx, q, vec![]).expect("typed"), "{\"ok\":true}");
    tx.commit().expect("commit");
    assert_eq!(db.current_tx_count().expect("count").get_u64().1, before);
    db.close().expect("close");
}
