use super::*;
use crate::events::{
    Events,
    tests::{configured, expire, payload, signed},
};
use chrono::Utc;
use mcp::{
    McpEventMessage, McpEventStreamRequest,
    client::{McpClient, McpClientHandler, McpClientOptions, McpTransportConfig},
};
use sqlx::PgPool;

struct Consumer;
impl McpClientHandler for Consumer {}

async fn connect(origin: &str, events: bool) -> McpClient {
    let mut options = McpClientOptions::new("homelab-test", "1", Duration::from_secs(5));
    if events {
        options = options.with_events();
    }
    McpClient::connect(
        "local",
        McpTransportConfig::StreamableHttp {
            endpoint: format!("{origin}/mcp"),
            bearer_token: None,
        },
        Arc::new(Consumer),
        options,
        Default::default(),
    )
    .await
    .unwrap()
}

async fn read(client: &McpClient, uri: &str) -> Value {
    let result = client.read_resource(uri, Default::default()).await.unwrap();
    serde_json::from_str(result.raw["contents"][0]["text"].as_str().unwrap()).unwrap()
}

fn subscription(cursor: Option<String>) -> McpEventStreamRequest {
    McpEventStreamRequest {
        name: "grafana.alert".into(),
        arguments: json!({"labels":{"team":"ops"},"status":"resolved"})
            .as_object()
            .cloned(),
        cursor,
        max_age_ms: None,
    }
}

#[tokio::test]
async fn discovery_requires_opt_in_and_reports_schemas() {
    let (handler, _, upstream) = test_handler().await;
    let (origin, server) = serve(streamable_http_router(handler)).await;
    let consumer = connect(&origin, true).await;
    let definitions = consumer
        .list_events(None, Default::default())
        .await
        .unwrap();
    assert_eq!(definitions.events.len(), 4);
    let event = definitions
        .events
        .iter()
        .find(|event| event.name == "grafana.alert")
        .unwrap();
    assert_eq!(
        event.input_schema.as_ref().unwrap()["properties"]["labels"]["type"],
        "object"
    );
    assert!(event.payload_schema.as_ref().unwrap()["properties"]["uri"].is_object());
    assert!(
        consumer
            .list_events(Some("invalid"), Default::default())
            .await
            .is_err()
    );
    consumer.shutdown().await.unwrap();
    let plain = connect(&origin, false).await;
    assert!(plain.list_events(None, Default::default()).await.is_err());
    assert_eq!(
        plain
            .list_resources(Default::default())
            .await
            .unwrap()
            .len(),
        17
    );
    assert_eq!(
        plain
            .list_resource_templates(Default::default())
            .await
            .unwrap()
            .len(),
        62
    );
    plain.shutdown().await.unwrap();
    server.abort();
    upstream.abort();
}

async fn start(events: Events, receiver: Events) -> (String, JoinHandle<()>, JoinHandle<()>) {
    let (mut handler, _, upstream) = test_handler().await;
    Arc::get_mut(&mut Arc::get_mut(&mut handler).unwrap().services)
        .unwrap()
        .events = events;
    let (origin, server) = serve(streamable_http_router(handler).merge(receiver.router())).await;
    (origin, server, upstream)
}

async fn post(origin: &str, data: &Value) {
    let bytes = serde_json::to_vec(data).unwrap();
    let request = signed(bytes.clone(), Utc::now().timestamp());
    let response = Client::new()
        .post(format!("{origin}{}", request.uri()))
        .headers(request.headers().clone())
        .body(bytes)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::NO_CONTENT);
}

#[tokio::test]
#[ignore = "requires a fresh disposable local homelab_events_test PostgreSQL database"]
async fn postgres_webhook_client_replay_and_expiry() {
    let url = std::env::var("HOMELAB_MCP_TEST_DATABASE_URL").unwrap();
    let parsed = url::Url::parse(&url).unwrap();
    assert_eq!(parsed.host_str(), Some("127.0.0.1"));
    assert_eq!(parsed.path(), "/homelab_events_test");
    assert!(parsed.query().is_none());
    let pool = PgPool::connect(&url).await.unwrap();
    assert!(
        !sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS (SELECT 1 FROM pg_namespace WHERE nspname='homelab')"
        )
        .fetch_one(&pool)
        .await
        .unwrap()
    );
    crate::database::migrate(&pool).await.unwrap();
    let events = configured(pool.clone(), true);
    let (stop, shutdown) = tokio::sync::watch::channel(false);
    let worker = events.clone();
    let listener = tokio::spawn(async move { worker.run(&url, shutdown).await });
    let (origin, server, upstream) = start(events.clone(), configured(pool.clone(), true)).await;
    let client = connect(&origin, true).await;
    let mut live = client
        .stream_events(subscription(None), Default::default())
        .await
        .unwrap();
    let Some(Ok(McpEventMessage::Active {
        cursor: Some(initial),
        truncated: false,
    })) = live.recv().await
    else {
        panic!("missing active notification");
    };
    let data = payload();
    tokio::join!(post(&origin, &data), post(&origin, &data));
    let event = tokio::time::timeout(Duration::from_secs(5), live.recv())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let McpEventMessage::Event {
        event_id,
        cursor: Some(checkpoint),
        data: alert,
        ..
    } = &event
    else {
        panic!("missing live notification");
    };
    assert_eq!(event_id, "2");
    assert_eq!(alert["status"], "resolved");
    assert_eq!(alert["truncatedAlerts"], 3);
    let detail = read(&client, alert["uri"].as_str().unwrap()).await;
    assert_eq!(detail["notification"]["receiver"], "oncall");
    assert!(!detail.to_string().contains("private.example"));
    live.shutdown().await;
    let mut regrouped = data.clone();
    regrouped["receiver"] = json!("second");
    post(&origin, &regrouped).await;
    let state = read(&client, "homelab://events/status").await;
    assert_eq!(state["retained"], 2);
    assert_eq!(state["latestCursor"], *checkpoint);
    let receiver = read(&client, "homelab://grafana/webhook/status").await;
    assert_eq!(receiver["enabled"], true);
    assert!(receiver["lastAcceptedAt"].is_string());
    let mut closing = client
        .stream_events(subscription(None), Default::default())
        .await
        .unwrap();
    assert!(matches!(
        closing.recv().await,
        Some(Ok(McpEventMessage::Active { .. }))
    ));
    stop.send_replace(true);
    listener.await.unwrap();
    assert!(
        tokio::time::timeout(Duration::from_secs(5), closing.recv())
            .await
            .unwrap()
            .is_none()
    );
    closing.shutdown().await;
    client.shutdown().await.unwrap();
    server.abort();
    upstream.abort();
    let restarted = configured(pool.clone(), false);
    let (origin, server, upstream) = start(restarted.clone(), restarted.clone()).await;
    let poller = connect(&origin, false).await;
    let page = read(&poller, "homelab://events?input=%7B%22limit%22%3A1%7D").await;
    assert_eq!(page["items"][0]["data"]["status"], "firing");
    assert_eq!(page["page"]["hasMore"], true);
    let next = page["page"]["nextCursor"].as_str().unwrap();
    let page = read(
        &poller,
        &format!("homelab://events?input=%7B%22cursor%22%3A%22{next}%22%7D"),
    )
    .await;
    let mut notification = serde_json::to_value(&event).unwrap();
    notification.as_object_mut().unwrap().remove("type");
    assert_eq!(page["items"][0], notification);
    assert_eq!(page["page"]["hasMore"], false);
    let unmatched = read(
        &poller,
        "homelab://events?input=%7B%22labels%22%3A%7B%22team%22%3A%22other%22%7D%7D",
    )
    .await;
    assert_eq!(unmatched["items"], json!([]));
    assert_eq!(unmatched["page"]["nextCursor"], *checkpoint);
    assert_eq!(unmatched["page"]["hasMore"], false);
    let client = connect(&origin, true).await;
    let mut replay = client
        .stream_events(subscription(Some(initial.clone())), Default::default())
        .await
        .unwrap();
    assert!(matches!(
        replay.recv().await,
        Some(Ok(McpEventMessage::Active {
            truncated: false,
            ..
        }))
    ));
    assert_eq!(replay.recv().await.unwrap().unwrap(), event);
    let heartbeat = tokio::time::timeout(Duration::from_secs(20), replay.recv())
        .await
        .unwrap();
    assert!(matches!(
        heartbeat,
        Some(Ok(McpEventMessage::Heartbeat { cursor: Some(id) })) if id == *checkpoint
    ));
    replay.shutdown().await;
    let mut age = subscription(None);
    age.max_age_ms = Some(60000);
    let mut aged = client.stream_events(age, Default::default()).await.unwrap();
    assert!(matches!(
        aged.recv().await,
        Some(Ok(McpEventMessage::Active {
            truncated: false,
            ..
        }))
    ));
    assert_eq!(aged.recv().await.unwrap().unwrap(), event);
    aged.shutdown().await;
    expire(&restarted).await;
    for (age_ms, expected_gap) in [(60_000, false), (9 * 86_400_000, true)] {
        let mut request = subscription(None);
        request.max_age_ms = Some(age_ms);
        let mut recent = client
            .stream_events(request, Default::default())
            .await
            .unwrap();
        assert!(matches!(
            recent.recv().await,
            Some(Ok(McpEventMessage::Active { truncated, cursor: Some(id) }))
                if truncated == expected_gap && id == *checkpoint
        ));
        recent.shutdown().await;
    }
    let mut gap = client
        .stream_events(subscription(Some(initial)), Default::default())
        .await
        .unwrap();
    assert!(
        matches!(gap.recv().await,Some(Ok(McpEventMessage::Active{truncated:true,cursor:Some(id)})) if id==*checkpoint)
    );
    let empty = read(&poller, "homelab://events").await;
    assert_eq!(empty["page"]["truncated"], true);
    assert_eq!(empty["page"]["nextCursor"], *checkpoint);
    assert!(
        client
            .read_resource("homelab://events/1", Default::default())
            .await
            .is_err()
    );
    gap.shutdown().await;
    client.shutdown().await.unwrap();
    poller.shutdown().await.unwrap();
    server.abort();
    upstream.abort();
    verify_large_pages_and_omissions(&pool, checkpoint).await;
    verify_inventory_resources(&pool).await;
    pool.close().await;
}

async fn verify_inventory_resources(pool: &PgPool) {
    sqlx::query(
        "INSERT INTO homelab.machines (id, display_name, ssh_host)
         SELECT gen_random_uuid(), 'machine-' || i, 'test.example' FROM generate_series(1, 101) i",
    )
    .execute(pool)
    .await
    .unwrap();
    let (mut handler, _, upstream) = test_handler().await;
    Arc::get_mut(&mut Arc::get_mut(&mut handler).unwrap().services)
        .unwrap()
        .inventory = Arc::new(crate::inventory::MachineRepository::new(pool.clone()));
    let (origin, server) = serve(streamable_http_router(handler)).await;
    let client = connect(&origin, false).await;
    let page = read(
        &client,
        "homelab://machines?input=%7B%22limit%22%3A100%7D&filter=%7Bpage%2Ccount%3A%28.items%7Clength%29%2Cfirst%3A.items%5B0%5D%7D",
    ).await;
    assert_eq!(page["count"], 100);
    assert_eq!(page["page"]["truncated"], true);
    assert_eq!(page["page"]["hasMore"], true);
    let cursor = page["page"]["nextCursor"].as_str().unwrap();
    let last = read(
        &client,
        &format!(
            "homelab://machines?input=%7B%22limit%22%3A100%2C%22cursor%22%3A%22{cursor}%22%7D"
        ),
    )
    .await;
    assert_eq!(last["items"].as_array().unwrap().len(), 1);
    assert_eq!(last["items"][0]["display_name"], "machine-99");
    assert_eq!(last["page"]["hasMore"], false);
    assert!(last["page"]["nextCursor"].is_null());
    let detail = read(&client, page["first"]["resource_uri"].as_str().unwrap()).await;
    assert_eq!(detail["id"], page["first"]["id"]);
    assert_eq!(detail["display_name"], "machine-1");
    client.shutdown().await.unwrap();
    server.abort();
    upstream.abort();
}

async fn verify_large_pages_and_omissions(pool: &PgPool, checkpoint: &str) {
    let events = configured(pool.clone(), true);
    let (origin, server, upstream) = start(events.clone(), events).await;
    let client = connect(&origin, true).await;
    let poller = connect(&origin, false).await;
    let mut stream = client
        .stream_events(subscription(None), Default::default())
        .await
        .unwrap();
    assert!(matches!(
        stream.recv().await,
        Some(Ok(McpEventMessage::Active { .. }))
    ));
    let mut group = payload();
    group["alerts"] = json!([group["alerts"][1]]);
    for count in [0, 1] {
        group["truncatedAlerts"] = json!(count);
        post(&origin, &group).await;
        post(&origin, &group).await;
        let Ok(Some(Ok(McpEventMessage::Event { data, .. }))) =
            tokio::time::timeout(Duration::from_secs(5), stream.recv()).await
        else {
            panic!("missing omission count change");
        };
        assert_eq!(data["truncatedAlerts"], count);
    }
    stream.shutdown().await;
    let page = read(
        &poller,
        &format!("homelab://events?input=%7B%22cursor%22%3A%22{checkpoint}%22%7D"),
    )
    .await;
    assert_eq!(page["items"].as_array().unwrap().len(), 2);
    assert_eq!(page["items"][0]["data"]["truncatedAlerts"], 0);
    assert_eq!(page["items"][1]["data"]["truncatedAlerts"], 1);
    let mut cursor = page["page"]["nextCursor"].as_str().unwrap().to_owned();
    group["commonAnnotations"] = json!({"a":"x".repeat(4096),"b":"y".repeat(4096)});
    group["commonLabels"] = json!({"a":"a".repeat(4096)});
    group["alerts"] = Value::Array((0..25).map(|i| {
        let mut alert = payload()["alerts"][0].clone();
        alert["fingerprint"] = json!(format!("large-{i}"));
        alert["annotations"] = if i == 0 {
            json!({"a":"\"".repeat(3200),"b":"\\".repeat(3200),"c":"c".repeat(4096),"d":"d".repeat(4096)})
        } else {
            json!({"summary":"\"".repeat(3000)})
        };
        alert
    }).collect());
    post(&origin, &group).await;
    let mut seen = 0;
    for _ in 0..25 {
        let page = read(
            &poller,
            &format!("homelab://events?input=%7B%22cursor%22%3A%22{cursor}%22%7D"),
        )
        .await;
        let items = page["items"].as_array().unwrap();
        assert!(!items.is_empty());
        if seen == 0 {
            assert_eq!(page["page"]["hasMore"], true);
            let detail = read(&poller, items[0]["data"]["uri"].as_str().unwrap()).await;
            assert_eq!(detail["notification"]["metadataTruncated"], true);
            assert_eq!(detail["data"], items[0]["data"]);
        }
        for item in items {
            assert_eq!(item["data"]["fingerprint"], format!("large-{seen}"));
            seen += 1;
        }
        cursor = page["page"]["nextCursor"].as_str().unwrap().to_owned();
        assert_eq!(items.last().unwrap()["cursor"], cursor);
        assert_eq!(page["page"]["hasMore"], seen < 25);
        if seen == 25 {
            break;
        }
    }
    assert_eq!(seen, 25);
    client.shutdown().await.unwrap();
    poller.shutdown().await.unwrap();
    server.abort();
    upstream.abort();
}
