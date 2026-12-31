use super::*;

const NUMBERS: &str = "(query [:find ?n :where [?e :n ?n]])";

/// Core's page reads fail once the file is cut short.
#[test]
fn a_failed_lookup_is_retried_while_reading_and_kept_after_the_end() {
    let dir = std::env::temp_dir().join(format!("minigraf-node-versions-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("dir");
    let path = dir.join("g.graph");
    {
        let db = minigraf::Minigraf::open(&path).expect("create");
        db.execute("(transact [[:e1 :n 1]])").expect("transact");
        db.checkpoint().expect("checkpoint");
    }
    let whole = std::fs::read(&path).expect("read");
    let options = OpenOptions {
        page_cache_size: Some(0),
        read_only: Some(true),
        ..Default::default()
    };
    let db = MiniGrafDb::open_with_options(path.to_str().expect("utf8").into(), Some(options))
        .expect("open");
    let reads = db.query(NUMBERS.into()).expect("query");
    let ends = db.query(NUMBERS.into()).expect("query");
    assert!(ends.next_batch(1).expect("batch").is_some());
    let file = std::fs::OpenOptions::new()
        .write(true)
        .open(&path)
        .expect("open the file");
    file.set_len(0).expect("cut");

    let first = reads
        .snapshot_version()
        .map(|v| v.words)
        .expect_err("no pages")
        .to_string();
    assert!(
        ends.next_batch(1)
            .expect("the end is not an error")
            .is_none()
    );
    assert!(matches!(
        *ends.slot.inner.borrow(),
        Some(CursorState::Ended(Err(_)))
    ));

    std::io::Write::write_all(&mut &file, &whole).expect("restore");
    let retried = reads.snapshot_version().expect("retried");
    assert_eq!(retried.get_u64(), (false, 1, true));
    for _ in 0..2 {
        assert!(ends.next_batch(1).expect("still ended").is_none());
        let kept = ends
            .snapshot_version()
            .map(|v| v.words)
            .expect_err("kept")
            .to_string();
        assert_eq!(kept, first);
    }
    ends.close();
    let closed = ends
        .snapshot_version()
        .map(|v| v.words)
        .expect_err("closed")
        .to_string();
    assert!(closed.contains("[API-018]"), "{closed}");
    db.close().expect("close");
    let _ = std::fs::remove_dir_all(&dir);
}
