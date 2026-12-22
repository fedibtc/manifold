use std::io::Cursor;

use crate::{
    RpcError, RpcResult,
    frame::{RequestFrame, ResponseFrame, WIRE_VERSION},
};
use iroh::{
    Endpoint,
    endpoint::{Connection, ReadToEndError},
};
use serde::{Serialize, de::DeserializeOwned};

/// Refuses every connection dialed to `endpoint`, until it closes.
///
/// Run this for a long-lived endpoint that only dials out. iroh queues incoming
/// attempts, up to a high cap, until something takes them, so without this the
/// attempts and their packets pile up in memory.
pub async fn refuse_incoming(endpoint: Endpoint) {
    while let Some(incoming) = endpoint.accept().await {
        incoming.refuse();
    }
}

/// Low-level client for making encoded RPC calls over an existing iroh connection.
#[derive(Debug, Clone)]
pub struct RpcClient {
    connection: Connection,
    max_request_bytes: usize,
    max_response_bytes: usize,
}

impl RpcClient {
    /// Creates a client with 1 MiB request and response limits.
    #[must_use]
    pub fn new(connection: Connection) -> Self {
        Self {
            connection,
            max_request_bytes: 1024 * 1024,
            max_response_bytes: 1024 * 1024,
        }
    }

    /// Creates a client with explicit request and response byte limits.
    #[must_use]
    pub fn with_limits(
        connection: Connection,
        max_request_bytes: usize,
        max_response_bytes: usize,
    ) -> Self {
        Self {
            connection,
            max_request_bytes,
            max_response_bytes,
        }
    }

    /// Calls one method by opening one bidirectional stream.
    pub async fn call<Req, Ret>(&self, method: &str, request: Req) -> RpcResult<Ret>
    where
        Req: Serialize,
        Ret: DeserializeOwned,
    {
        let body = encode(&request)?;
        if self.max_request_bytes < body.len() {
            return Err(RpcError::RequestTooLarge);
        }

        let frame = RequestFrame::new(method, body);
        let request_bytes = encode(&frame)?;
        if self.max_request_bytes < request_bytes.len() {
            return Err(RpcError::RequestTooLarge);
        }

        let (mut send, mut recv) = self
            .connection
            .open_bi()
            .await
            .map_err(|err| RpcError::Iroh(err.to_string()))?;
        send.write_all(&request_bytes)
            .await
            .map_err(|err| RpcError::Iroh(err.to_string()))?;
        send.finish()
            .map_err(|err| RpcError::Iroh(err.to_string()))?;

        let response_bytes = recv
            .read_to_end(self.max_response_bytes)
            .await
            .map_err(map_response_read_error)?;
        match decode(&response_bytes)? {
            ResponseFrame::Service(body) => decode(&body),
            ResponseFrame::Transport(message) => Err(remote_error(method, message)),
        }
    }
}

/// Type a remote transport answer. A server that has no handler for `method`
/// answers with the text of [`RpcError::UnknownMethod`], which is the only
/// signal a peer from before a method existed can give, so it keeps its type.
fn remote_error(method: &str, message: String) -> RpcError {
    let unknown = RpcError::UnknownMethod(method.to_owned());
    if message == unknown.to_string() {
        unknown
    } else {
        RpcError::Remote(message)
    }
}

pub(crate) fn encode<T>(value: &T) -> RpcResult<Vec<u8>>
where
    T: Serialize,
{
    let mut bytes = Vec::new();
    ciborium::into_writer(value, &mut bytes).map_err(|err| RpcError::Encode(err.to_string()))?;
    Ok(bytes)
}

pub(crate) fn decode<T>(bytes: &[u8]) -> RpcResult<T>
where
    T: DeserializeOwned,
{
    let cursor = Cursor::new(bytes);
    ciborium::from_reader(cursor).map_err(|err| RpcError::Decode(err.to_string()))
}

pub(crate) fn decode_frame(bytes: &[u8]) -> RpcResult<RequestFrame> {
    let frame: RequestFrame = decode(bytes)?;
    if frame.version != WIRE_VERSION {
        return Err(RpcError::Decode(format!(
            "unsupported wire version {}",
            frame.version
        )));
    }
    Ok(frame)
}

fn map_response_read_error(error: ReadToEndError) -> RpcError {
    match error {
        ReadToEndError::TooLong => RpcError::ResponseTooLarge,
        ReadToEndError::Read(error) => RpcError::Iroh(error.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use iroh::{
        Endpoint,
        endpoint::{RelayMode, presets},
    };
    use serde::{Deserialize, Serialize};

    use crate::RpcError;
    use crate::frame::{RequestFrame, ResponseFrame};

    use super::{decode, encode, refuse_incoming, remote_error};

    /// Released servers answer a method they do not have with this exact
    /// text. The client must recognize it for the called method only.
    #[test]
    fn a_released_servers_unknown_method_answer_keeps_its_type() {
        let answer = "unknown RPC method: get_version".to_owned();
        assert!(matches!(
            remote_error("get_version", answer.clone()),
            RpcError::UnknownMethod(method) if method == "get_version"
        ));
        assert!(matches!(
            remote_error("get_status", answer.clone()),
            RpcError::Remote(message) if message == answer
        ));
        assert!(matches!(
            remote_error("get_version", "request did not finish".to_owned()),
            RpcError::Remote(_)
        ));
    }

    #[tokio::test]
    async fn a_dial_to_a_client_only_endpoint_is_refused() {
        async fn local() -> Endpoint {
            Endpoint::builder(presets::N0)
                .relay_mode(RelayMode::Disabled)
                .bind()
                .await
                .unwrap()
        }
        let client_only = local().await;
        tokio::spawn(refuse_incoming(client_only.clone()));

        let dialer = local().await;
        let attempt = dialer.connect(client_only.addr(), b"test");
        let error = tokio::time::timeout(Duration::from_secs(10), attempt)
            .await
            .expect("refused, not left waiting")
            .unwrap_err();
        assert!(
            format!("{error:?}").to_lowercase().contains("refused"),
            "{error:?}"
        );

        client_only.close().await;
        dialer.close().await;
    }

    #[test]
    fn raw_bodies_are_cbor_byte_strings_without_per_byte_amplification() {
        let body = vec![0x7f; 768 * 1024];
        let request = encode(&RequestFrame::new("bytes", body.clone())).unwrap();
        let response = encode(&ResponseFrame::Service(body)).unwrap();

        assert!(request.len() < 769 * 1024);
        assert!(response.len() < 769 * 1024);
    }

    #[test]
    fn byte_string_frames_still_decode_legacy_byte_arrays_and_vice_versa() {
        #[derive(Deserialize, Serialize)]
        struct LegacyRequestFrame {
            version: u16,
            method: String,
            body: Vec<u8>,
        }

        let legacy = LegacyRequestFrame {
            version: 1,
            method: "bytes".to_owned(),
            body: vec![1, 2, 3],
        };
        let current: RequestFrame = decode(&encode(&legacy).unwrap()).unwrap();
        assert_eq!(current.body, legacy.body);

        let current = RequestFrame::new("bytes", vec![4, 5, 6]);
        let legacy: LegacyRequestFrame = decode(&encode(&current).unwrap()).unwrap();
        assert_eq!(legacy.body, current.body);
    }
}
