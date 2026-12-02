use inboxd_core::SqlHost;
use inboxd_storage::NativeHost;
use serde_json::{Value, json};

#[test]
fn owns_encrypted_connection_and_migrates_reopens_schema_v8() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("synthetic.db");
    let key = [0x41; 32];
    {
        let host = NativeHost::open_development(&path, &key).unwrap();
        assert_eq!(host.execute("store.migrate", &Value::Null).unwrap(), 8);
        assert_eq!(
            host.execute("store.diagnose", &Value::Null).unwrap()["ready"],
            true
        );
        SqlHost::new(&host)
            .run(
                "INSERT INTO chats VALUES (?, ?, ?, ?)",
                &[json!("p"), json!("a"), json!("c"), Value::Null],
            )
            .unwrap();
    }
    assert_ne!(&std::fs::read(&path).unwrap()[..16], b"SQLite format 3\0");
    let host = NativeHost::open_development(&path, &key).unwrap();
    assert_eq!(
        host.execute("daemon.chatList", &json!({})).unwrap()["chats"][0]["chat_id"],
        "c"
    );
}

#[test]
fn internal_feed_repair_removes_unread_and_search_but_preserves_real_messages() {
    let directory = tempfile::tempdir().unwrap();
    let host =
        NativeHost::open_development(&directory.path().join("feeds.db"), &[0x42; 32]).unwrap();
    host.execute("store.migrate", &Value::Null).unwrap();
    let sql = SqlHost::new(&host);
    for feed in [
        r#"{"logId":1,"targetRevision":1,"hidden":true,"feedType":25}"#,
        r#"{"logId":1,"byHost":false,"hidden":true,"feedType":14}"#,
    ] {
        sql.run("DELETE FROM messages_fts", &[]).unwrap();
        sql.run("DELETE FROM messages", &[]).unwrap();
        sql.run("DELETE FROM chats", &[]).unwrap();
        sql.run("INSERT INTO chats VALUES ('kakao','a','c',NULL)", &[])
            .unwrap();
        for (id, body) in [("1", "real unread"), ("2", feed)] {
            sql.run("INSERT INTO messages(platform,account,chat_id,msg_id,author_id,ts,body,revision_kind,revision_value) VALUES('kakao','a','c',?,'other',1,?,'string','old')", &[json!(id),json!(body)]).unwrap();
            sql.run("INSERT INTO messages_fts(platform,account,chat_id,msg_id,body) VALUES('kakao','a','c',?,?)", &[json!(id),json!(body)]).unwrap();
        }
        host.execute("observations.repair", &Value::Null).unwrap();
        host.execute("observations.repair", &Value::Null).unwrap();
        let result=host.execute("observations.store", &json!({"platform":"kakao","account":"a","observed_at":2,"messages":[{"chat_id":"c","id":"3","author_id":"other","body":feed,"ts":2}]})).unwrap();
        assert_eq!(result["stored"], 0);
        assert_eq!(result["inserted"], json!([]));
        let found = host
            .execute(
                "observations.search",
                &json!({"platform":"kakao","account":"a","query":"logId"}),
            )
            .unwrap();
        assert_eq!(found["messages"], json!([]));
    }
}

#[test]
fn historical_page_and_private_continuation_commit_atomically_and_survive_reopen() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("history.db");
    let key = [0x43; 32];
    let scope = json!({"platform":"kakao","account":"a","chat_id":"r"});
    let checkpoint = json!({"cursor":"provider-private","committed_pages":1,"terminal":false});
    {
        let host = NativeHost::open_development(&path, &key).unwrap();
        host.execute("store.migrate", &Value::Null).unwrap();
        assert_eq!(
            host.execute("observations.historyState", &scope).unwrap(),
            Value::Null
        );
        let batch = json!({"platform":"kakao","account":"a","chat_id":"r","observed_at":1,"messages":[{"id":"1","chat_id":"r","author_id":"u","ts":1,"body":"synthetic"}],"expected_history_checkpoint":null,"history_checkpoint":checkpoint});
        host.execute("observations.store", &batch).unwrap();
        let mut stale = batch;
        stale["messages"][0]["id"] = json!("must-rollback");
        assert!(host.execute("observations.store", &stale).is_err());
        let count = SqlHost::new(&host)
            .get(
                "SELECT COUNT(*) AS n FROM messages WHERE msg_id='must-rollback'",
                &[],
            )
            .unwrap();
        assert_eq!(count["n"], 0);
    }
    let host = NativeHost::open_development(&path, &key).unwrap();
    assert_eq!(
        host.execute("observations.historyState", &scope).unwrap(),
        checkpoint
    );
    let foreign = json!({"platform":"kakao","account":"other","chat_id":"r"});
    assert_eq!(
        host.execute("observations.historyState", &foreign).unwrap(),
        Value::Null
    );
    let raw = std::fs::read(path).unwrap();
    assert!(!raw.windows(16).any(|w| w == b"provider-private"));
}

#[test]
fn local_archive_replay_preserves_raw_source_and_existing_canonical_edits() {
    let dir = tempfile::tempdir().unwrap();
    let host = NativeHost::open_development(&dir.path().join("archive.db"), &[0x51; 32]).unwrap();
    host.execute("store.migrate", &Value::Null).unwrap();
    host.execute("observations.store",&json!({"platform":"kakao","account":"a","observed_at":2,"messages":[{"id":"1","chat_id":"archived","author_id":"u","ts":1,"body":"new canonical edit"}]})).unwrap();
    let source = json!({"snapshot_sha256":"a".repeat(64),"schema":"kakao-mac-sqlcipher-v1"});
    let batch = json!({"platform":"kakao","account":"a","chat_id":"archived","observed_at":3,"local_archive":{"page_id":"p1","digest":"digest1","source":source,"self_user_id":"u"},"messages":[{"id":"1","chat_id":"archived","author_id":"u","ts":1,"body":"older archive text","type":1},{"id":"2","chat_id":"archived","author_id":"u","ts":2,"body":"quoted reply","type":26,"parent_id":"1","archive_metadata":{"revision":7}},{"id":"3","chat_id":"archived","author_id":"u","ts":3,"body":"media caption","type":2,"archive_metadata":{"attachment":{"private_token":"synthetic private token"}}}]});
    let result = host.execute("observations.store", &batch).unwrap();
    assert_eq!(result["inserted"].as_array().unwrap().len(), 2);
    let replay = host.execute("observations.store", &batch).unwrap();
    assert_eq!(replay["replayed"], true);
    assert!(replay["inserted"].as_array().unwrap().is_empty());
    let summary=host.execute("observations.archiveSummary",&json!({"platform":"kakao","account":"a","source_id":"a".repeat(64),"self_user_id":"u"})).unwrap();
    assert_eq!(summary["raw_records"], 3);
    assert_eq!(summary["rooms"], 1);
    assert_eq!(summary["pages"], 1);
    assert_eq!(summary["acknowledged_events"], 3);
    assert_eq!(summary["canonical_inserted"], 2);
    assert_eq!(summary["self_records"], 3);
    assert_eq!(summary["self_exact_text_records"], 2);
    assert!(!summary.to_string().contains("private"));
    let sql = SqlHost::new(&host);
    assert_eq!(
        sql.get("SELECT COUNT(*) AS n FROM local_archive_records", &[])
            .unwrap()["n"],
        3
    );
    assert_eq!(
        sql.get("SELECT body FROM messages WHERE msg_id='1'", &[])
            .unwrap()["body"],
        "new canonical edit"
    );
    assert_eq!(
        sql.get("SELECT COUNT(*) AS n FROM messages WHERE msg_id='3'", &[])
            .unwrap()["n"],
        1
    );
    assert_eq!(
        sql.get("SELECT body FROM messages WHERE msg_id='3'", &[])
            .unwrap()["body"],
        "[사진]"
    );
    assert_eq!(sql.get("SELECT parent_msg_id,parent_platform,parent_account,parent_chat_id FROM messages WHERE msg_id='2'",&[]).unwrap(),json!({"parent_msg_id":"1","parent_platform":"kakao","parent_account":"a","parent_chat_id":"archived"}));
    let mut conflict = batch.clone();
    conflict["local_archive"]["digest"] = json!("different");
    assert!(host.execute("observations.store", &conflict).is_err());
    let mut invalid = batch;
    invalid["local_archive"]["page_id"] = json!("p2");
    invalid["messages"][1]["id"] = json!("4");
    invalid["messages"][1]["ts"] = Value::Null;
    assert!(host.execute("observations.store", &invalid).is_err());
    assert_eq!(
        sql.get(
            "SELECT COUNT(*) AS n FROM local_archive_records WHERE msg_id='4'",
            &[]
        )
        .unwrap()["n"],
        0
    );
    assert_eq!(
        sql.get(
            "SELECT COUNT(*) AS n FROM sqlite_master WHERE name='reply_suggestions'",
            &[]
        )
        .unwrap()["n"],
        0
    );
}

#[test]
fn actual_storage_actor_migrates_v6_collector_checkpoint_and_reopens_archive_schema() {
    use inboxd_storage::{StorageActor, StorageActorConfig, StorageOperation};
    let dir = tempfile::tempdir().unwrap();
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let path = dir.path().canonicalize().unwrap().join("upgrade.db");
    let key = [0x57; 32];
    let scope = json!({"platform":"kakao","account":"a","chat_id":"r"});
    let checkpoint = json!({"cursor":"preserved-private-provider-cursor","committed_pages":115,"terminal":false});
    {
        let host = NativeHost::open_development(&path, &key).unwrap();
        host.execute("store.migrate", &Value::Null).unwrap();
        let sql = SqlHost::new(&host);
        sql.exec(include_str!("fixtures/legacy-response-schema.sql"))
            .unwrap();
        sql.exec(
            "DROP TABLE local_archive_pages;DROP TABLE local_archive_records;PRAGMA user_version=6",
        )
        .unwrap();
        sql.run(
            "INSERT INTO account_history VALUES('kakao','a','r',?)",
            &[json!(checkpoint.to_string())],
        )
        .unwrap();
        host.execute("observations.store",&json!({"platform":"kakao","account":"a","observed_at":1,"messages":[{"id":"1","chat_id":"r","author_id":"u","ts":1,"body":"synthetic retained"}]})).unwrap();
    }
    {
        let mut actor = StorageActor::start(StorageActorConfig::new(&path, key)).unwrap();
        assert_eq!(
            actor.call(StorageOperation::Diagnose, Value::Null).unwrap()["schema_version"],
            8
        );
        assert_eq!(
            actor
                .call(StorageOperation::ReadHistoryState, scope.clone())
                .unwrap(),
            checkpoint
        );
        actor.call(StorageOperation::ObserveMessages,json!({"platform":"kakao","account":"a","chat_id":"r","observed_at":2,"local_archive":{"page_id":"p1","digest":"digest","source":{"snapshot_sha256":"a".repeat(64)},"self_user_id":"u"},"messages":[{"id":"2","chat_id":"r","author_id":"u","ts":2,"body":"imported","type":1}]})).unwrap();
        actor.shutdown().unwrap();
    }
    let mut actor = StorageActor::start(StorageActorConfig::new(&path, key)).unwrap();
    assert_eq!(
        actor.call(StorageOperation::Diagnose, Value::Null).unwrap()["ready"],
        true
    );
    let summary = actor
        .call(
            StorageOperation::ReadLocalArchiveSummary,
            json!({"platform":"kakao","account":"a","source_id":"a".repeat(64),"self_user_id":"u"}),
        )
        .unwrap();
    assert_eq!(summary["raw_records"], 1);
    assert_eq!(summary["pages"], 1);
    assert_eq!(
        actor
            .call(StorageOperation::ReadHistoryState, scope)
            .unwrap(),
        checkpoint
    );
    actor.shutdown().unwrap();
}
