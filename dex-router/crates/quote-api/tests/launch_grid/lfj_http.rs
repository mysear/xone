use axum::{
    body::{to_bytes, Body},
    http::{Request, StatusCode},
};
use serde_json::Value;
use tower::ServiceExt;
use xone_quote_api::Api;

pub(super) async fn build(api: &Api, q: &Value, body: Value, expected: StatusCode) -> Value {
    build_as(api, q, body, expected, &api.config.token).await
}

pub(super) async fn build_as(
    api: &Api,
    q: &Value,
    body: Value,
    expected: StatusCode,
    token: &str,
) -> Value {
    let id = q["quoteId"].as_str().unwrap();
    let response = api
        .handler()
        .oneshot(
            Request::post(format!("/v1/quotes/{id}/build"))
                .header("authorization", format!("Bearer {token}"))
                .header("content-type", "application/json")
                .body(Body::from(body.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    let value: Value =
        serde_json::from_slice(&to_bytes(response.into_body(), 1 << 20).await.unwrap()).unwrap();
    if let Some(wire) = body["checkLfjSigned"]["signedTransaction"].as_str() {
        assert!(
            !value
                .to_string()
                .to_ascii_lowercase()
                .contains(&wire[wire.len() - 48..]),
            "signature echoed"
        );
    }
    assert_eq!(status, expected, "{value}");
    value
}
