use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};

use axum::{
    Json, Router,
    extract::Path,
    routing::{get, post},
};
use serde_json::{Value, json};
use tokio::net::TcpListener;

use super::*;

#[tokio::test]
async fn submits_once_and_polls_the_matching_job_through_the_admin_base_path() {
    let attempts = Arc::new(AtomicUsize::new(0));
    let status_calls = attempts.clone();
    let id = Uuid::from_u128(7);
    let hash = format!("sha256:{}", "c".repeat(64));
    let request = json!({"recipe": {"fixture": true}, "publish_tags": []});
    let expected_request = request.clone();
    let expected_hash = hash.clone();
    let app = Router::new()
        .route(
            "/cluster-a/admin/api/v1/templates/agent-sandbox/builds",
            post(move |headers: header::HeaderMap, Json(body): Json<Value>| async move {
                assert_eq!(headers[header::AUTHORIZATION], "Bearer synthetic-admin-token");
                assert_eq!(body, expected_request);
                (StatusCode::ACCEPTED, Json(json!({"job_id": id, "template_name": TEMPLATE})))
            }),
        )
        .route(
            "/cluster-a/admin/api/v1/templates/agent-sandbox/builds/{job}",
            get(move |headers: header::HeaderMap, Path(job): Path<Uuid>| async move {
                assert_eq!(headers[header::AUTHORIZATION], "Bearer synthetic-admin-token");
                match status_calls.fetch_add(1, Ordering::SeqCst) {
                    0 => (StatusCode::SERVICE_UNAVAILABLE, Json(Value::Null)),
                    1 => (StatusCode::OK, Json(json!({"job_id": job, "template_name": TEMPLATE, "state": "running", "content_hash": null}))),
                    2 => (StatusCode::OK, Json(json!({"job_id": job, "template_name": TEMPLATE, "state": "succeeded", "content_hash": expected_hash}))),
                    _ => (StatusCode::OK, Json(json!({"job_id": id, "template_name": TEMPLATE, "state": "succeeded", "content_hash": expected_hash}))),
                }
            }),
        );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}/cluster-a", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let client = Client::new(&base, "synthetic-admin-token").unwrap();
    let job = client.submit(request.to_string()).await.unwrap();
    assert_eq!(job, id);
    let status = client
        .poll(job, Duration::from_secs(5), Duration::ZERO)
        .await
        .unwrap();
    assert_eq!(status.reference().unwrap(), format!("{TEMPLATE}@{hash}"));
    assert_eq!(attempts.load(Ordering::SeqCst), 3);

    assert!(matches!(
        client.status(Uuid::from_u128(8)).await,
        Err(RequestError::InvalidResponse)
    ));
    server.abort();
    assert!(server.await.unwrap_err().is_cancelled());
}
