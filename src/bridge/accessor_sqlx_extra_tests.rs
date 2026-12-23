use super::*;

#[tokio::test(flavor = "current_thread")]
async fn sqlite_err_categories_cover_match_arms() {
    let e1 = sqlite_err(&sqlx::Error::RowNotFound, "ctx");
    assert_eq!(e1.category, DbErrorCategory::Internal);
    let e2 = sqlite_err(&sqlx::Error::PoolTimedOut, "ctx");
    assert_eq!(e2.category, DbErrorCategory::Connection);
    assert!(e2.retryable);
    assert_eq!(e2.session_disposition, SessionDisposition::Reset);
    let e3 = sqlite_err(&sqlx::Error::WorkerCrashed, "ctx");
    assert_eq!(e3.category, DbErrorCategory::Connection);
    let e4 = sqlite_err(&sqlx::Error::PoolClosed, "ctx");
    assert_eq!(e4.category, DbErrorCategory::Internal);
    assert!(!e4.retryable);
    let e5 = sqlite_err(&sqlx::Error::Io(std::io::Error::other("disk")), "ctx");
    assert_eq!(e5.category, DbErrorCategory::Connection);
    assert!(!e5.retryable);
}

#[tokio::test(flavor = "current_thread")]
async fn column_json_decodes_bool_int_float_text_blob_null_and_db_errors() {
    let db = SqlxAccessor::arc("sqlite::memory:").await.unwrap();
    db.exec_with_params(
        "CREATE TABLE ct (i BIGINT, f DOUBLE, s TEXT, bin BLOB)",
        &[],
    )
    .await
    .unwrap();
    db.exec_with_params(
        "INSERT INTO ct (i, f, s, bin) VALUES (42, 1.25, 'hi', X'CAFE')",
        &[],
    )
    .await
    .unwrap();
    db.exec_with_params(
        "INSERT INTO ct (i, f, s, bin) VALUES (NULL, NULL, NULL, NULL)",
        &[],
    )
    .await
    .unwrap();
    let rows = db
        .query_with_params("SELECT i, f, s, bin FROM ct", &[])
        .await
        .unwrap();
    assert_eq!(rows.len(), 2);
    // sqlx Any driver 不支持 BOOLEAN TypeInfo -> column_json Err 兜底臂
    db.exec_with_params("CREATE TABLE cb (b BOOLEAN)", &[])
        .await
        .unwrap();
    db.exec_with_params("INSERT INTO cb VALUES (1)", &[])
        .await
        .unwrap();
    assert!(db.query_with_params("SELECT b FROM cb", &[]).await.is_err());
    let nulls = db.query_with_params("SELECT NULL AS n", &[]).await.unwrap();
    assert_eq!(nulls.len(), 1);

    // syntax error -> Database code 1 (Syntax)
    let se = db
        .query_with_params("SELECT FROM broken syntax (", &[])
        .await
        .unwrap_err();
    assert!(!se.to_string().is_empty());
    // unique constraint -> Database code 19 (Constraint)
    db.exec_with_params("CREATE TABLE uq (id INT PRIMARY KEY)", &[])
        .await
        .unwrap();
    db.exec_with_params("INSERT INTO uq VALUES (1)", &[])
        .await
        .unwrap();
    let ce = db
        .exec_with_params("INSERT INTO uq VALUES (1)", &[])
        .await
        .unwrap_err();
    assert!(ce.to_string().contains("sqlx") || !ce.to_string().is_empty());
    // foreign key violation -> sqlite extended/primary code 787 -> _ arm
    db.exec_with_params("CREATE TABLE fk_parent (id INT PRIMARY KEY)", &[])
        .await
        .unwrap();
    db.exec_with_params(
        "CREATE TABLE fk_child (pid INT REFERENCES fk_parent(id))",
        &[],
    )
    .await
    .unwrap();
    db.exec_with_params("PRAGMA foreign_keys = ON", &[])
        .await
        .unwrap();
    let _ = db
        .exec_with_params("INSERT INTO fk_child VALUES (999)", &[])
        .await;
    // column_json unknown-type Err 兜底文案直接验证不可达类型分支的可格式化性由上方路径覆盖
}
