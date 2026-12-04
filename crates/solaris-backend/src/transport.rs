//! Product request options through official HTTP middleware. Framing stays in Rig.
use std::borrow::Cow;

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
        let session = match &self.session_id {
            Some(id) => Cow::Owned(id.clone()),
            None => Cow::Borrowed(super::client::session_id()),
        };
        let session_header = self.endpoint.session_header.map(|name| {
            let parsed_name = reqwest::header::HeaderName::from_bytes(name.as_bytes());
            let parsed_value = match &session {
                Cow::Borrowed(static_id) => {
                    Ok(reqwest::header::HeaderValue::from_static(static_id))
                }
                Cow::Owned(id) => reqwest::header::HeaderValue::from_str(id),
            };
            (parsed_name, parsed_value)
        });
        let account = self
            .chatgpt
            .as_ref()
            .map(|(account, _)| account.parse::<reqwest::header::HeaderValue>());
        DynHttpClient::new(rig_reqwest::ReqwestClient::from(self.client.clone())).with_middleware(
            RequestOptions {
                session_header,
                account,
                repairs: repairs.to_vec(),
            },
        )
    }
}
struct RequestOptions {
    session_header: Option<(
        std::result::Result<reqwest::header::HeaderName, reqwest::header::InvalidHeaderName>,
        std::result::Result<reqwest::header::HeaderValue, reqwest::header::InvalidHeaderValue>,
    )>,
    account: Option<
        std::result::Result<reqwest::header::HeaderValue, reqwest::header::InvalidHeaderValue>,
    >,
    repairs: Vec<crate::policy::Repair>,
}
impl HttpMiddleware for RequestOptions {
    fn before_request_headers<'a>(
        &'a self,
        _: HttpExchange<'a>,
        headers: &'a mut HeaderMap,
    ) -> WasmBoxedFuture<'a, Result<()>> {
        Box::pin(async move {
            if let Some((name, value)) = &self.session_header {
                let name = name
                    .as_ref()
                    .map_err(|error| rig_core::http_client::Error::permanent(error.to_string()))?
                    .clone();
                let value = value
                    .as_ref()
                    .map_err(|error| rig_core::http_client::Error::permanent(error.to_string()))?
                    .clone();
                headers.insert(name, value);
            }
            if let Some(account) = &self.account {
                let value = account
                    .as_ref()
                    .map_err(|error| rig_core::http_client::Error::permanent(error.to_string()))?
                    .clone();
                headers.insert("chatgpt-account-id", value);
                headers.insert(
                    "originator",
                    reqwest::header::HeaderValue::from_static("solaris"),
                );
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
