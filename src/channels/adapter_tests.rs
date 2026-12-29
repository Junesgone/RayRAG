//! Adapter tests against local mock HTTP servers (RAGFlow channel parity).

use super::*;
use crate::channels::common::*;
use base64::Engine as _;
use axum::{
    Json, Router,
    body::to_bytes,
    extract::{Request, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
};
use futures_util::future::BoxFuture;
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

#[derive(Clone, Debug)]
struct Captured {
    method: String,
    path: String,
    query: String,
    headers: Vec<(String, String)>,
    body: serde_json::Value,
}

type Responder = Arc<dyn Fn(&str, &str, &serde_json::Value) -> (StatusCode, serde_json::Value) + Send + Sync>;

struct Mock {
    base_url: String,
    captured: Arc<StdMutex<Vec<Captured>>>,
    handle: tokio::task::JoinHandle<()>,
}

impl Drop for Mock {
    fn drop(&mut self) {
        self.handle.abort();
    }
}

async fn spawn_mock(
    responder: impl Fn(&str, &str, &serde_json::Value) -> (StatusCode, serde_json::Value) + Send + Sync + 'static,
) -> Mock {
    let captured = Arc::new(StdMutex::new(Vec::new()));
    let state = (captured.clone(), Arc::new(responder) as Responder);
    async fn handler(
        State(state): State<(Arc<StdMutex<Vec<Captured>>>, Responder)>,
        request: Request,
    ) -> Response {
        let (parts, body) = request.into_parts();
        let bytes = to_bytes(body, 2 * 1024 * 1024).await.unwrap_or_default();
        let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null);
        let headers: Vec<(String, String)> = parts
            .headers
            .iter()
            .filter_map(|(name, value)| {
                value
                    .to_str()
                    .ok()
                    .map(|value| (name.as_str().to_string(), value.to_string()))
            })
            .collect();
        let method = parts.method.as_str().to_string();
        let path = parts.uri.path().to_string();
        let query = parts.uri.query().unwrap_or("").to_string();
        state.0.lock().unwrap().push(Captured {
            method: method.clone(),
            path: path.clone(),
            query,
            headers,
            body: json.clone(),
        });
        let (status, response) = (state.1)(&method, &path, &json);
        (status, Json(response)).into_response()
    }
    let app = Router::new().fallback(handler).with_state(state);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let handle = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    Mock {
        base_url: format!("http://{addr}"),
        captured,
        handle,
    }
}

impl Mock {
    fn requests(&self) -> Vec<Captured> {
        self.captured.lock().unwrap().clone()
    }

    fn find(&self, method: &str, path: &str) -> Vec<Captured> {
        self.requests()
            .into_iter()
            .filter(|request| request.method == method && request.path == path)
            .collect()
    }

    fn header<'a>(request: &'a Captured, name: &str) -> Option<&'a str> {
        request
            .headers
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }

    async fn wait_for(&self, predicate: impl Fn(&[Captured]) -> bool) -> Vec<Captured> {
        for _ in 0..300 {
            let requests = self.requests();
            if predicate(&requests) {
                return requests;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        self.requests()
    }
}

fn capture_handler() -> (MessageHandler, Arc<StdMutex<Vec<IncomingMessage>>>) {
    let received = Arc::new(StdMutex::new(Vec::new()));
    let clone = received.clone();
    let handler: MessageHandler = Arc::new(move |message: IncomingMessage| -> BoxFuture<'static, ()> {
        clone.lock().unwrap().push(message);
        Box::pin(async {})
    });
    (handler, received)
}

fn wecom_aes_key() -> String {
    base64::engine::general_purpose::STANDARD
        .encode([7u8; 32])
        .trim_end_matches('=')
        .to_string()
}





















fn inbound_request(headers: &[(&str, &str)], body: &[u8]) -> InboundHttp {
    let mut map = HeaderMap::new();
    for (name, value) in headers {
        map.append(
            name.parse::<axum::http::HeaderName>().unwrap(),
            value.parse::<axum::http::HeaderValue>().unwrap(),
        );
    }
    InboundHttp {
        method: "POST".into(),
        headers: map,
        query: Vec::new(),
        body: body.to_vec(),
    }
}



fn feishu_encrypt_for_test(encrypt_key: &str, plaintext: &str) -> String {
    use aes::Aes256;
    use aes::cipher::{BlockEncrypt, KeyInit, generic_array::GenericArray};
    use base64::Engine as _;
    use sha2::Digest as _;
    let key = sha2::Sha256::digest(encrypt_key.as_bytes());
    let cipher = Aes256::new(GenericArray::from_slice(&key));
    let iv = [0u8; 16];
    let mut padded = plaintext.as_bytes().to_vec();
    let padding = 16 - (padded.len() % 16);
    padded.extend(std::iter::repeat_n(padding as u8, padding));
    let mut previous = iv;
    let mut output = Vec::new();
    for chunk in padded.chunks_exact(16) {
        let mut block = GenericArray::clone_from_slice(chunk);
        for (index, byte) in block.iter_mut().enumerate() {
            *byte ^= previous[index];
        }
        cipher.encrypt_block(&mut block);
        output.extend_from_slice(&block);
        previous.copy_from_slice(&block);
    }
    let mut full = iv.to_vec();
    full.extend(output);
    base64::engine::general_purpose::STANDARD.encode(full)
}


