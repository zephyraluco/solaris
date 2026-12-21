//! Product request options through official HTTP middleware. Framing stays in Rig.

use rig_core::{
    driver::{Exchange, Opening, Transport},
    error::ProviderError,
    http_client::{
        Bytes, DynHttpClient, Exchange as HttpExchange, HeaderMap, HttpMiddleware, Result,
    },
    wasm_compat::WasmBoxedFuture,
    wire::{Encoded, Wire, WireFrame},
};

impl crate::Backend {
    pub(crate) fn request_http(&self, repairs: &[crate::policy::Repair]) -> DynHttpClient {
        DynHttpClient::new(rig_reqwest::ReqwestClient::from(self.client.clone())).with_middleware(
            RequestOptions {
                headers: self.request_headers(),
                repairs: repairs.to_vec(),
            },
        )
    }
    // Validate all product headers before changing the outgoing request.
    fn request_headers(&self) -> std::result::Result<HeaderMap, String> {
        use reqwest::header::{HeaderName, HeaderValue};
        let mut headers = HeaderMap::new();
        if let Some(name) = self.endpoint.session_header {
            let name = HeaderName::from_bytes(name.as_bytes()).map_err(|e| e.to_string())?;
            let value = match self.session_id.as_deref() {
                Some(id) => HeaderValue::from_str(id).map_err(|e| e.to_string())?,
                None => HeaderValue::from_static(super::client::session_id()),
            };
            headers.insert(name, value);
        }
        if let Some((account, _)) = &self.chatgpt {
            let value = HeaderValue::from_str(account).map_err(|e| e.to_string())?;
            headers.insert("chatgpt-account-id", value);
            headers.insert("originator", HeaderValue::from_static("solaris"));
        }
        Ok(headers)
    }
}

struct RequestOptions {
    headers: std::result::Result<HeaderMap, String>,
    repairs: Vec<crate::policy::Repair>,
}
impl HttpMiddleware for RequestOptions {
    fn before_request_headers<'a>(
        &'a self,
        _: HttpExchange<'a>,
        headers: &'a mut HeaderMap,
    ) -> WasmBoxedFuture<'a, Result<()>> {
        Box::pin(async move {
            let prepared = self
                .headers
                .as_ref()
                .map_err(|message| rig_core::http_client::Error::permanent(message.clone()))?;
            for (name, value) in prepared {
                headers.insert(name.clone(), value.clone());
            }
            Ok(())
        })
    }
    fn before_request_body<'a>(
        &'a self,
        _: HttpExchange<'a>,
        _: &'a HeaderMap,
        bytes: Bytes,
    ) -> WasmBoxedFuture<'a, Result<Bytes>> {
        Box::pin(async move {
            if bytes.is_empty() || self.repairs.is_empty() {
                return Ok(bytes);
            }
            let mut body: serde_json::Value =
                serde_json::from_slice(&bytes).map_err(rig_core::http_client::Error::permanent)?;
            for repair in &self.repairs {
                crate::policy::apply_repair(&mut body, *repair);
            }
            Ok(serde_json::to_vec(&body)
                .map_err(rig_core::http_client::Error::permanent)?
                .into())
        })
    }
}

// Only a gateway's exact completion URL needs overriding: the official Messages
// wire otherwise always appends /v1/messages to its normalized API root.
// Headers, body policies, HTTP, framing and response decoding remain official.
#[derive(Clone)]
pub(crate) struct CompletionRoute {
    http: DynHttpClient,
    url: String,
}
impl CompletionRoute {
    pub fn new(http: DynHttpClient, url: String) -> Self {
        Self { http, url }
    }
}
impl<W: Wire<Payload = Encoded, Frame = WireFrame>> Transport<W> for CompletionRoute {
    fn send(&self, mut payload: Encoded, exchange: Exchange) -> Opening<WireFrame> {
        match self.url.parse() {
            Ok(uri) => *payload.request.uri_mut() = uri,
            Err(error) => {
                return Opening::failed(ProviderError::request(format!(
                    "invalid endpoint URL: {error}"
                )));
            }
        }
        <DynHttpClient as Transport<W>>::send(&self.http, payload, exchange)
    }
}
