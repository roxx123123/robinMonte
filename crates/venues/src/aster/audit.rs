//! One allow-listed record per signed attempt, including dropped futures.
use super::*;
use serde_json::{Value, json};

pub(super) struct Audit(pub Value);

impl Audit {
    pub fn new(method: &Method, path: &str, nonce: u64, lane: Option<u8>) -> Self {
        Self(
            json!({"method":method.as_str(),"path":path,"request_id":nonce,
            "lane":lane,"started_ns":now_timestamp_ns(),"outcome":"aborted"}),
        )
    }
    pub fn headers(&mut self, status: StatusCode, h: &reqwest::header::HeaderMap) {
        self.0["status"] = json!(status.as_u16());
        self.0["headers_ns"] = json!(now_timestamp_ns());
        let mut fields = serde_json::Map::new();
        for (key, value) in h {
            let name = key.as_str();
            if (name.starts_with("x-mbx-used-weight")
                || name.starts_with("x-mbx-order-count")
                || matches!(
                    name,
                    "retry-after" | "x-request-id" | "x-trace-id" | "traceparent" | "cf-ray"
                ))
                && let Ok(s) = value.to_str()
                && s.len() <= 128
            {
                fields.insert(name.into(), json!(s));
            }
        }
        self.0["headers"] = Value::Object(fields);
    }
}
impl Drop for Audit {
    fn drop(&mut self) {
        self.0["finished_ns"] = json!(now_timestamp_ns());
        eprintln!("aster_rest {}", self.0);
    }
}

#[test]
fn quota_audit_only_logs_allowed_fields() {
    let mut event = Audit::new(&Method::DELETE, "/fapi/v3/order", 123, Some(9));
    let mut h = reqwest::header::HeaderMap::new();
    for k in [
        "retry-after",
        "x-mbx-used-weight-1m",
        "x-mbx-order-count-10s",
        "x-request-id",
    ] {
        h.insert(k, "12".parse().unwrap());
    }
    h.insert("authorization", "secret".parse().unwrap());
    h.insert("set-cookie", "secret".parse().unwrap());
    event.headers(StatusCode::TOO_MANY_REQUESTS, &h);
    assert_eq!(event.0["headers"].as_object().unwrap().len(), 4);
    assert_eq!(event.0["status"], 429);
    assert!(!event.0.to_string().contains("secret"));
}
