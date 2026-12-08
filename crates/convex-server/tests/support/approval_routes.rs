//! Requests to approval routes under required access, one identity per token: the token is
//! the subject's name. A suite including this names the access fixture `fixture`.
use crate::fixture::{claims, now, IssuerFixture};
use axum::body::Body;
use axum::http::{Request, StatusCode};
use axum::Router;
use convex_server::access::{DataScope, Grant, IdentityKind, Quotas, ResourceKind, Role};
use http_body_util::BodyExt;
use serde_json::Value;
use std::collections::BTreeMap;
use tower::ServiceExt;

/// A grant to each `(subject, kind, roles)`, with `data` and `resources`, each subject's token
/// issued by `issuer`.
pub fn grants(
    issuer: &IssuerFixture,
    subjects: Vec<(&str, IdentityKind, Vec<Role>)>,
    data: &[DataScope],
    resources: &BTreeMap<ResourceKind, Vec<String>>,
) -> Vec<Grant> {
    subjects
        .into_iter()
        .map(|(subject, kind, roles)| {
            issuer.change(subject, claims(subject));
            Grant {
                subject: subject.into(),
                kind,
                roles,
                data: data.to_vec(),
                resources: resources.clone(),
                token_scopes: vec!["convex.api".into()],
                valid_until: now() + 3600,
                quotas: Quotas::default(),
            }
        })
        .collect()
}

/// One request by `subject`, named `key` and replacing `version` when there is one. A null
/// body is sent empty.
pub async fn call(
    router: &Router,
    subject: &str,
    (method, path): (&str, &str),
    key: &str,
    version: Option<u64>,
    body: Value,
) -> (StatusCode, Value) {
    let mut request = Request::builder()
        .method(method)
        .uri(path)
        .header("content-type", "application/json")
        .header("authorization", format!("Bearer {subject}"))
        .header("idempotency-key", key);
    if let Some(version) = version {
        request = request.header("if-match", version.to_string());
    }
    let body = if body.is_null() {
        Body::empty()
    } else {
        Body::from(serde_json::to_vec(&body).unwrap())
    };
    let response = router
        .clone()
        .oneshot(request.body(body).unwrap())
        .await
        .unwrap();
    let status = response.status();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}
