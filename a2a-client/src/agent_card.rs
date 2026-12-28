// Copyright AGNTCY Contributors (https://github.com/agntcy)
// Copyright A2A Contributors (https://github.com/a2aproject)
// SPDX-License-Identifier: Apache-2.0
use a2a::{A2AError, AgentCard};
use reqwest::Client;

/// Resolves agent cards from `.well-known/agent-card.json` endpoints.
pub struct AgentCardResolver {
    client: Client,
}

impl AgentCardResolver {
    pub fn new(client: Option<Client>) -> Self {
        AgentCardResolver {
            client: client
                .unwrap_or_else(|| crate::default_reqwest_client(None).expect("default client")),
        }
    }

    /// Resolve an agent card from the given base URL.
    ///
    /// Appends `/.well-known/agent-card.json` to the base path and preserves the query.
    pub async fn resolve(&self, base_url: &str) -> Result<AgentCard, A2AError> {
        let (base, suffix) = base_url.split_at(base_url.find(['?', '#']).unwrap_or(base_url.len()));
        let url = format!(
            "{}/.well-known/agent-card.json{suffix}",
            base.trim_end_matches('/')
        );

        let resp = self
            .client
            .get(&url)
            .send()
            .await
            .map_err(|e| A2AError::internal(format!("failed to fetch agent card: {e}")))?;

        if !resp.status().is_success() {
            return Err(A2AError::internal(format!(
                "agent card fetch returned HTTP {}",
                resp.status()
            )));
        }

        resp.json::<AgentCard>()
            .await
            .map_err(|e| A2AError::internal(format!("failed to parse agent card: {e}")))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::net::TcpListener;

    const TEST_CARD: &str = r#"{
        "name": "Test Agent",
        "description": "A test agent",
        "version": "1.0.0",
        "supportedInterfaces": [
            {
                "url": "http://127.0.0.1:3000/jsonrpc",
                "protocolBinding": "JSONRPC",
                "protocolVersion": "1.0"
            }
        ],
        "capabilities": { "streaming": true },
        "defaultInputModes": ["text/plain"],
        "defaultOutputModes": ["text/plain"],
        "skills": null
    }"#;

    async fn spawn_agent_card_server(
        body: &'static str,
    ) -> (String, tokio::task::JoinHandle<String>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let request = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let mut stream = BufReader::new(socket);
            let mut request_line = String::new();
            stream.read_line(&mut request_line).await.unwrap();
            let mut header = String::new();
            loop {
                header.clear();
                if stream.read_line(&mut header).await.unwrap() == 0 || header == "\r\n" {
                    break;
                }
            }

            let response = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
                body.len(),
                body,
            );
            stream
                .get_mut()
                .write_all(response.as_bytes())
                .await
                .unwrap();
            request_line.trim_end().to_owned()
        });

        (format!("http://{addr}"), request)
    }

    #[tokio::test]
    async fn test_resolve_accepts_null_skills() {
        let (server, request) = spawn_agent_card_server(TEST_CARD).await;

        let resolver = AgentCardResolver::new(None);
        let card = resolver.resolve(&server).await.unwrap();

        assert_eq!(
            request.await.unwrap(),
            "GET /.well-known/agent-card.json HTTP/1.1"
        );
        assert!(card.skills.is_empty());
        assert_eq!(card.supported_interfaces[0].protocol_binding, "JSONRPC");
    }

    #[tokio::test]
    async fn test_resolve_appends_card_path_before_query_and_fragment() {
        for (suffix, expected) in [
            (
                "/a2a/?route=eu%2Fwest&prefix=/&route=backup",
                "/a2a/.well-known/agent-card.json?route=eu%2Fwest&prefix=/&route=backup",
            ),
            ("/a2a#agent", "/a2a/.well-known/agent-card.json"),
            ("?route=eu#agent", "/.well-known/agent-card.json?route=eu"),
        ] {
            let (server, request) = spawn_agent_card_server(TEST_CARD).await;
            let card = AgentCardResolver::new(None)
                .resolve(&format!("{server}{suffix}"))
                .await
                .unwrap();
            assert_eq!(card.name, "Test Agent");
            assert_eq!(
                request.await.unwrap(),
                format!("GET {expected} HTTP/1.1"),
                "base URL suffix {suffix}"
            );
        }
    }
}
