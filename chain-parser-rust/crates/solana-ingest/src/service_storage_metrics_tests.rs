use super::*;

#[tokio::test]
async fn rocksdb_metrics_before_start_and_after_suspend() {
    let mut config =
        xone_config::load("../../config/config-test.yaml", "chain-parser-rust").unwrap();
    let root = std::env::temp_dir().join(format!(
        "xone-storage-metrics-{}-{}",
        std::process::id(),
        now_ms()
    ));
    config.config.state.path = root.to_string_lossy().into_owned();
    let parser = Parser::new(config).unwrap();
    let chain = &parser.config.config.chains[0].key;
    let label = format!("{{chain={chain:?}}}");
    let availability = format!("xone_rocksdb_metrics_available{label}");
    let mut busy = String::new();
    {
        let guard = parser.stores[chain].lock().unwrap();
        assert!(guard.current_ref().is_none());
        append_storage_metrics(&parser, &mut busy);
    }
    assert_eq!(busy, format!("{availability} 0\n"));

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/metrics", listener.local_addr().unwrap());
    let handler = parser.handler();
    let server = tokio::spawn(async move { axum::serve(listener, handler).await.unwrap() });
    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(5))
        .build()
        .unwrap();
    for suspended in [false, true] {
        if suspended {
            parser.close().await;
        }
        let response = client
            .get(&url)
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap();
        let text = response.text().await.unwrap();
        assert!(text.contains("xone_checkpoint_cycles_total "));
        let rows: Vec<_> = text
            .lines()
            .filter(|row| row.starts_with("xone_rocksdb_"))
            .collect();
        assert_eq!(rows.len(), 9);
        assert!(rows.contains(&format!("{availability} 1").as_str()));
        let prefix = format!("xone_rocksdb_wal_written_bytes_total{label} ");
        let written = rows
            .iter()
            .find_map(|row| row.strip_prefix(&prefix))
            .unwrap();
        // Opening the owner store durably advances the scope session before readiness.
        assert!(written.parse::<u64>().unwrap() > 0);
    }
    server.abort();
    let _ = server.await;
    drop(parser);
    std::fs::remove_dir_all(root).unwrap();
}
