use rulite_sql::SqlDb;
fn db() -> SqlDb {
    let mut db = SqlDb::new();
    db.execute("CREATE TABLE t(id INTEGER, label TEXT)")
        .unwrap();
    db.execute("INSERT INTO t VALUES (1,'ok')").unwrap();
    db
}
#[test]
fn quality_atomic_insert() {
    let mut db = db();
    for sql in [
        "INSERT INTO t VALUES (2,'temp'),(3,4)",
        "INSERT INTO t VALUES (2,'temp'),(3)",
    ] {
        assert!(db.execute(sql).is_err());
        assert_eq!(db.table("t").unwrap().rows(), 1);
    }
    db.execute("INSERT INTO t(label,id) VALUES ('next',2)")
        .unwrap();
    assert_eq!(db.table("t").unwrap().rows(), 2);
}
#[test]
fn quality_duplicate_targets() {
    let mut db = db();
    assert!(db.execute("INSERT INTO t(id,id) VALUES (2,3)").is_err());
    assert_eq!(db.table("t").unwrap().rows(), 1);
}
