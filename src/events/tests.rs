use super::*;
use axum::{
    body::Body,
    http::{Request, StatusCode},
};
use hmac::{Hmac, KeyInit, Mac};
use sha2::Sha256;
use tower::ServiceExt;

const SECRET: &str = "test-secret-0123456789-abcdefghijklmnopqrstuvwxyz";
const PATH: &str = "/webhooks/grafana/alerts";

pub(crate) fn configured(pool: PgPool, enabled: bool) -> Events {
    Events::new(
        pool,
        &GrafanaConfig {
            origin: "https://grafana.example/".parse().unwrap(),
            token: Secret::for_test("different-token"),
            webhook_secret: enabled.then(|| Secret::for_test(SECRET)),
            event_retention_days: 7,
        },
    )
}

pub(crate) fn payload() -> Value {
    json!({
        "version":"1","receiver":"oncall","status":"firing","orgId":1,
        "groupKey":"{}:{team=\"ops\"}","groupLabels":{"team":"ops"},
        "commonLabels":{"team":"ops"},"commonAnnotations":{},
        "externalURL":"https://private.example", "truncatedAlerts":3, "state":"alerting",
        "title":"untrusted", "message":"untrusted", "futureField":true,
        "alerts":[
            {"status":"firing","fingerprint":"ab12",
             "labels":{"alertname":"HighCPU","team":"ops","fooURL":"untrusted"},
             "annotations":{"summary":"high","link":"https://private.example"},
             "startsAt":"2026-12-01T03:00:00+03:00","endsAt":"0001-01-01T00:00:00Z",
             "generatorURL":"https://private.example", "silenceURL":"https://private.example",
             "dashboardURL":"https://private.example", "panelURL":"https://private.example",
             "values":{"A":0.5,"B":null},"valueString":"untrusted"},
            {"status":"resolved","fingerprint":"cd34","labels":{"team":"ops"},"annotations":{},
             "startsAt":"2026-12-01T00:00:00Z","endsAt":"2026-12-01T01:00:00Z","values":null}
        ]
    })
}

pub(crate) fn signed(bytes: Vec<u8>, timestamp: i64) -> Request<Body> {
    let mut mac = Hmac::<Sha256>::new_from_slice(SECRET.as_bytes()).unwrap();
    mac.update(format!("{timestamp}:").as_bytes());
    mac.update(&bytes);
    Request::post(PATH)
        .header(
            "X-Grafana-Alerting-Signature",
            hex::encode(mac.finalize().into_bytes()),
        )
        .header("X-Grafana-Alerting-Timestamp", timestamp.to_string())
        .body(Body::from(bytes))
        .unwrap()
}

#[test]
fn default_notification_keeps_bounded_alerts_and_omits_raw_content() {
    let mut value = payload();
    let d = webhook::normalize(&serde_json::to_vec(&value).unwrap()).unwrap();
    assert_eq!(d.alerts.len(), 2);
    assert_eq!(d.alerts[0].1["startsAt"], "2026-12-01T00:00:00+00:00");
    assert_eq!(d.alerts[0].1["values"]["A"], 0.5);
    assert_eq!(d.notification["truncatedAlerts"], 3);
    let safe = format!("{:?} {}", d.alerts, d.notification);
    assert!(!safe.contains("untrusted") && !safe.contains("private.example"));
    value["alerts"][0]["annotations"]["summary"] = json!("changed");
    let changed = webhook::normalize(&serde_json::to_vec(&value).unwrap()).unwrap();
    assert_ne!(changed.alerts[0].0, d.alerts[0].0);
    assert_eq!(changed.alerts[1].0, d.alerts[1].0);
    for (path, invalid) in [
        ("/version", json!("2")),
        ("/version", json!(1)),
        ("/alerts", json!([])),
        ("/alerts/1/status", json!("unknown")),
        ("/alerts/1/startsAt", json!("never")),
        ("/alerts/1/endsAt", json!("0001-01-01T00:00:00Z")),
        ("/alerts/1/fingerprint", json!("../status")),
        ("/alerts/1/labels", json!({"v":5})),
        ("/alerts/1/values", json!({"A":"untrusted"})),
        ("/alerts/0/annotations", json!({"summary":"x".repeat(4097)})),
        (
            "/alerts",
            Value::Array(vec![value["alerts"][0].clone(); 101]),
        ),
    ] {
        let mut bad = value.clone();
        *bad.pointer_mut(path).unwrap() = invalid;
        assert!(
            webhook::normalize(&serde_json::to_vec(&bad).unwrap()).is_none(),
            "{path}"
        );
    }
}

#[tokio::test]
async fn receiver_rejects_unsigned_stale_ambiguous_large_and_invalid_before_storage() {
    let pool = PgPool::connect_lazy("postgres://127.0.0.1:1/unreachable").unwrap();
    let now = Utc::now().timestamp();
    let bytes = serde_json::to_vec(&payload()).unwrap();
    let disabled = configured(pool.clone(), false);
    assert_eq!(
        disabled
            .router()
            .oneshot(signed(bytes.clone(), now))
            .await
            .unwrap()
            .status(),
        StatusCode::NOT_FOUND
    );
    let events = configured(pool, true);
    let router = events.router();
    let send = |request: Request<Body>| {
        let app = router.clone();
        async move { app.oneshot(request).await.unwrap().status() }
    };
    let mut altered = signed(bytes.clone(), now);
    *altered.body_mut() = Body::from(format!("{} ", payload()));
    let mut duplicate = signed(bytes.clone(), now);
    duplicate
        .headers_mut()
        .append("X-Grafana-Alerting-Timestamp", now.into());
    let mut missing = signed(bytes.clone(), now);
    missing.headers_mut().remove("X-Grafana-Alerting-Signature");
    for invalid in [
        altered,
        duplicate,
        missing,
        signed(bytes.clone(), now - 301),
        signed(bytes.clone(), now + 600),
    ] {
        assert_eq!(send(invalid).await, StatusCode::UNAUTHORIZED);
    }
    assert_eq!(
        send(signed(b"{}".to_vec(), now)).await,
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        send(signed(vec![0; 1024 * 1024 + 1], now)).await,
        StatusCode::PAYLOAD_TOO_LARGE
    );
    let store = events.store().unwrap();
    assert_eq!(store.rejections.load(Ordering::Relaxed), 7);
    *store.rate.lock().unwrap() = (Instant::now(), 60);
    assert_eq!(
        send(signed(bytes, now)).await,
        StatusCode::TOO_MANY_REQUESTS
    );
}

#[test]
fn cursors_and_filters_are_strict() {
    for id in [0, 1, i64::MAX] {
        assert_eq!(position(Some(&cursor(id))).unwrap(), Some(id));
    }
    for invalid in ["", "1", "AAA", &cursor(-1)] {
        assert!(position(Some(invalid)).is_err());
    }
    assert!(list(Some("unknown".into())).is_err());
    let filter: Filter =
        serde_json::from_value(json!({"status":"firing","labels":{"team":"ops"}})).unwrap();
    assert!(filter.matches(&payload()["alerts"][0]));
    assert!(!filter.matches(&payload()["alerts"][1]));
    assert!(!filter.matches(&json!({"status":"firing","labels":{}})));
    for invalid in [
        json!({"extra":true}),
        json!({"status":"bad"}),
        json!({"labels":[1]}),
    ] {
        assert!(serde_json::from_value::<Filter>(invalid).is_err());
    }
}

pub(crate) async fn expire(events: &Events) {
    let store = events.store().unwrap();
    sqlx::query("UPDATE homelab.grafana_deliveries SET received_at = now() - interval '8 days'")
        .execute(&store.pool)
        .await
        .unwrap();
    assert!(store.prune().await.unwrap() > 0);
}
