// Copyright AGNTCY Contributors (https://github.com/agntcy)
// Copyright A2A Contributors (https://github.com/a2aproject)
// SPDX-License-Identifier: Apache-2.0
use a2a::*;
use std::collections::HashMap;
use std::sync::Arc;

use crate::client::A2AClient;
use crate::jsonrpc::JsonRpcTransportFactory;
use crate::middleware::CallInterceptor;
use crate::rest::RestTransportFactory;
use crate::transport::TransportFactory;

/// Key for looking up transport factories.
#[derive(Debug, Clone, Hash, PartialEq, Eq)]
struct TransportKey {
    protocol: String,
    major_version: u64,
}

impl TransportKey {
    fn from_interface(iface: &AgentInterface) -> Self {
        let major = iface
            .protocol_version
            .split('.')
            .next()
            .and_then(|s| s.parse::<u64>().ok())
            .unwrap_or(1);
        TransportKey {
            protocol: iface.protocol_binding.clone(),
            major_version: major,
        }
    }

    fn from_protocol(protocol: &str, version: &str) -> Self {
        let major = version
            .split('.')
            .next()
            .and_then(|s| s.parse::<u64>().ok())
            .unwrap_or(1);
        TransportKey {
            protocol: protocol.to_string(),
            major_version: major,
        }
    }
}

/// The version a client speaks to an interface that declares `declared`: the
/// newest this crate knows that is not newer than it. A declaration that does
/// not parse reads as 1.0, as it did before 1.1.
#[cfg(feature = "unstable-1-1")]
fn negotiated_version(declared: &str) -> A2AVersion {
    fn major_minor(version: &str) -> Option<(u64, u64)> {
        let mut parts = version.trim().split('.');
        let major = parts.next()?.parse().ok()?;
        let minor = parts.next().map_or(Some(0), |minor| minor.parse().ok())?;
        Some((major, minor))
    }
    let declared = major_minor(declared);
    A2AVersion::ALL
        .iter()
        .rev()
        .find(|version| declared >= major_minor(version.as_str()))
        .copied()
        .unwrap_or(A2AVersion::V1_0)
}

/// Without `unstable-1-1` a client speaks 1.0 whatever the interface declares.
#[cfg(not(feature = "unstable-1-1"))]
fn negotiated_version(_: &str) -> A2AVersion {
    A2AVersion::V1_0
}

/// Factory for creating [`A2AClient`] instances with automatic protocol negotiation.
///
/// Maintains a registry of [`TransportFactory`] implementations indexed by protocol
/// and major version. When creating a client from an [`AgentCard`], it selects the
/// best matching transport based on the agent's declared interfaces and the client's
/// preferred bindings. With the `unstable-1-1` feature it also picks the newest
/// protocol version the interface declares that the client speaks.
pub struct A2AClientFactory {
    factories: HashMap<TransportKey, Arc<dyn TransportFactory>>,
    preferred_bindings: Vec<String>,
    interceptors: Vec<Arc<dyn CallInterceptor>>,
    minimum_version: A2AVersion,
    maximum_version: Option<A2AVersion>,
}

impl A2AClientFactory {
    /// Create a builder for configuring the factory.
    pub fn builder() -> A2AClientFactoryBuilder {
        A2AClientFactoryBuilder::new()
    }

    /// Create a client by negotiating the best transport with the agent card.
    ///
    /// Selection algorithm (mirrors Go SDK):
    /// 1. For each interface in the agent card's `supported_interfaces`
    /// 2. Look up matching factory by (protocol, major_version)
    /// 3. Rank candidates: client preference order, then the card's order
    /// 4. Try connecting in rank order; first success wins
    ///
    /// With the `unstable-1-1` feature, the selection also knows versions:
    /// interfaces older than the builder's `minimum_version` or newer than its
    /// `maximum_version` are dropped, and among the interfaces kept a binding
    /// ranks where the card first lists it, then by the newest version. The
    /// client speaks the version of the interface it connects to
    /// (`A2AClient::version`), and sends it as `A2A-Version`. A card with no
    /// interface between the minimum and the maximum version is refused with
    /// `VersionNotSupportedError`. Without the feature, a client speaks 1.0.
    pub async fn create_from_card(
        &self,
        card: &AgentCard,
    ) -> Result<A2AClient<Box<dyn crate::Transport>>, A2AError> {
        self.create_from_card_selecting(card)
            .await
            .map(|(client, _)| client)
    }

    /// Same negotiation as [`Self::create_from_card`], but also returns the
    /// [`AgentInterface`] that was selected — needed by a caller that must
    /// honor that interface's own declared routing `tenant` (A2A §8.3.2) on
    /// every subsequent request, which the interface list alone doesn't
    /// otherwise surface once a client has been built.
    pub async fn create_from_card_with_interface(
        &self,
        card: &AgentCard,
    ) -> Result<(A2AClient<Box<dyn crate::Transport>>, AgentInterface), A2AError> {
        self.create_from_card_selecting(card).await
    }

    async fn create_from_card_selecting(
        &self,
        card: &AgentCard,
    ) -> Result<(A2AClient<Box<dyn crate::Transport>>, AgentInterface), A2AError> {
        // Binding preference, where the card lists the binding, newest version.
        type Rank = (usize, usize, std::cmp::Reverse<A2AVersion>);
        let mut candidates: Vec<(Rank, &AgentInterface, &Arc<dyn TransportFactory>)> = Vec::new();
        let (mut too_old, mut too_new) = (false, false);
        // Where each binding is first listed among the interfaces kept.
        #[cfg(feature = "unstable-1-1")]
        let mut first_kept: HashMap<&str, usize> = HashMap::new();

        for (position, iface) in card.supported_interfaces.iter().enumerate() {
            let key = TransportKey::from_interface(iface);
            if let Some(factory) = self.factories.get(&key) {
                let version = negotiated_version(&iface.protocol_version);
                if version < self.minimum_version {
                    too_old = true;
                    continue;
                }
                if self
                    .maximum_version
                    .is_some_and(|maximum| version > maximum)
                {
                    too_new = true;
                    continue;
                }
                // The binding ranks by the client's preference, then by where
                // the card first lists it among the interfaces kept; within
                // one, the newest version.
                let priority = self
                    .preferred_bindings
                    .iter()
                    .position(|b| b == &iface.protocol_binding)
                    .unwrap_or(usize::MAX);
                #[cfg(feature = "unstable-1-1")]
                let first_listed = *first_kept
                    .entry(iface.protocol_binding.as_str())
                    .or_insert(position);
                // Without 1.1 the card's order alone breaks a tie, as before.
                #[cfg(not(feature = "unstable-1-1"))]
                let first_listed = position;
                let rank = (priority, first_listed, std::cmp::Reverse(version));
                candidates.push((rank, iface, factory));
            }
        }

        if candidates.is_empty() {
            return Err(if too_old {
                A2AError::version_not_supported(self.minimum_version.as_str())
            } else if let Some(maximum) = self.maximum_version.filter(|_| too_new) {
                A2AError::version_not_supported(maximum.as_str())
            } else {
                A2AError::unsupported_operation(
                    "no compatible transport found for agent card interfaces",
                )
            });
        }

        // Sort by preference (lower is better); the sort is stable, so the
        // card's order breaks a tie.
        candidates.sort_by_key(|(rank, _, _)| *rank);

        let mut last_err = None;
        for (_rank, iface, factory) in &candidates {
            match factory.create(card, iface).await {
                Ok(transport) => {
                    let client = A2AClient::new(transport);
                    #[cfg(feature = "unstable-1-1")]
                    let client = client.with_version(negotiated_version(&iface.protocol_version));
                    let mut client = client.with_interceptors(self.interceptors.clone());
                    // A2A §8.3.2 rule 4: echo the tenant the selected
                    // interface declares on every request. An empty string
                    // is proto3's default for an unset field, so it means
                    // "not declared" rather than a tenant named "".
                    if let Some(tenant) = iface.tenant.as_deref().filter(|t| !t.is_empty()) {
                        client = client.with_tenant(tenant);
                    }
                    return Ok((client, (*iface).clone()));
                }
                Err(e) => {
                    tracing::debug!(
                        protocol = %iface.protocol_binding,
                        url = %iface.url,
                        error = %e,
                        "transport creation failed, trying next"
                    );
                    last_err = Some(e);
                }
            }
        }

        Err(last_err.unwrap_or_else(|| A2AError::internal("failed to create transport")))
    }
}

/// Builder for [`A2AClientFactory`].
#[cfg_attr(feature = "unstable-1-1", derive(Clone))]
pub struct A2AClientFactoryBuilder {
    factories: HashMap<TransportKey, Arc<dyn TransportFactory>>,
    preferred_bindings: Vec<String>,
    interceptors: Vec<Arc<dyn CallInterceptor>>,
    include_defaults: bool,
    minimum_version: A2AVersion,
    maximum_version: Option<A2AVersion>,
}

impl A2AClientFactoryBuilder {
    fn new() -> Self {
        A2AClientFactoryBuilder {
            factories: HashMap::new(),
            // §8.3.2: the card's order is the preference order unless the
            // caller states its own.
            preferred_bindings: Vec::new(),
            interceptors: Vec::new(),
            include_defaults: true,
            minimum_version: A2AVersion::V1_0,
            maximum_version: None,
        }
    }

    /// Register a transport factory for a protocol binding.
    pub fn register(mut self, factory: Arc<dyn TransportFactory>) -> Self {
        let key = TransportKey::from_protocol(factory.protocol(), VERSION);
        self.factories.insert(key, factory);
        self
    }

    /// Set preferred binding order. First is most preferred; a binding not
    /// listed ranks after every listed one, in the card's order. Empty, the
    /// default, follows the card's own order (§8.3.2).
    pub fn preferred_bindings(mut self, bindings: Vec<String>) -> Self {
        self.preferred_bindings = bindings;
        self
    }

    /// Add a call interceptor.
    pub fn with_interceptor(mut self, interceptor: Arc<dyn CallInterceptor>) -> Self {
        self.interceptors.push(interceptor);
        self
    }

    /// Refuse an interface older than `version`. The default, 1.0, takes any.
    /// `V1_1` stops a client that needs 1.1 from falling back to 1.0, which would
    /// quietly lose the features of 1.1 (spec §3.6.3): with no 1.1 interface on
    /// the card, [`create_from_card`](A2AClientFactory::create_from_card)
    /// fails with `VersionNotSupportedError`.
    #[cfg(feature = "unstable-1-1")]
    pub fn minimum_version(mut self, version: A2AVersion) -> Self {
        self.minimum_version = version;
        self
    }

    /// Refuse an interface newer than `version`, for a caller that signals its
    /// own version and would otherwise land on an interface that serves only a
    /// later one. The default is no limit. With every interface of a supported
    /// binding above `version`,
    /// [`create_from_card`](A2AClientFactory::create_from_card) fails with
    /// `VersionNotSupportedError`, naming `version`. A minimum above the
    /// maximum matches no interface and fails the same way.
    #[cfg(feature = "unstable-1-1")]
    pub fn maximum_version(mut self, version: A2AVersion) -> Self {
        self.maximum_version = Some(version);
        self
    }

    /// Disable default JSON-RPC and REST transport factories.
    pub fn no_defaults(mut self) -> Self {
        self.include_defaults = false;
        self
    }

    /// Build the factory.
    pub fn build(mut self) -> A2AClientFactory {
        if self.include_defaults {
            let jsonrpc_key = TransportKey::from_protocol(TRANSPORT_PROTOCOL_JSONRPC, VERSION);
            self.factories
                .entry(jsonrpc_key)
                .or_insert_with(|| Arc::new(JsonRpcTransportFactory::new(None)));

            let rest_key = TransportKey::from_protocol(TRANSPORT_PROTOCOL_HTTP_JSON, VERSION);
            self.factories
                .entry(rest_key)
                .or_insert_with(|| Arc::new(RestTransportFactory::new(None)));
        }

        A2AClientFactory {
            factories: self.factories,
            preferred_bindings: self.preferred_bindings,
            interceptors: self.interceptors,
            minimum_version: self.minimum_version,
            maximum_version: self.maximum_version,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_transport_key_from_interface() {
        let iface = AgentInterface::new("http://localhost", "jsonrpc");
        let key = TransportKey::from_interface(&iface);
        assert_eq!(key.protocol, "jsonrpc");
    }

    #[test]
    fn test_transport_key_from_interface_no_version() {
        let mut iface = AgentInterface::new("http://localhost", "rest");
        iface.protocol_version = "bad".to_string();
        let key = TransportKey::from_interface(&iface);
        assert_eq!(key.major_version, 1); // defaults to 1
    }

    #[test]
    fn test_transport_key_from_protocol() {
        let key = TransportKey::from_protocol("jsonrpc", "2.3.4");
        assert_eq!(key.protocol, "jsonrpc");
        assert_eq!(key.major_version, 2);
    }

    #[test]
    fn test_builder_defaults() {
        let factory = A2AClientFactory::builder().build();
        assert_eq!(factory.factories.len(), 2); // jsonrpc + rest
        assert!(factory.preferred_bindings.is_empty());
    }

    fn card_with_interfaces(interfaces: Vec<AgentInterface>) -> AgentCard {
        let mut card = card_with_tenant(None);
        card.supported_interfaces = interfaces;
        card
    }

    /// §8.3.2: the first supported interface the card lists is selected;
    /// the client's own order applies only when it states one.
    #[tokio::test]
    async fn test_create_from_card_follows_the_card_order() {
        let card = card_with_interfaces(vec![
            AgentInterface::new("http://localhost/rest", TRANSPORT_PROTOCOL_HTTP_JSON),
            AgentInterface::new("http://localhost/jsonrpc", TRANSPORT_PROTOCOL_JSONRPC),
        ]);

        let (_, selected) = A2AClientFactory::builder()
            .build()
            .create_from_card_with_interface(&card)
            .await
            .unwrap();
        assert_eq!(selected.protocol_binding, TRANSPORT_PROTOCOL_HTTP_JSON);

        let (_, selected) = A2AClientFactory::builder()
            .preferred_bindings(vec![TRANSPORT_PROTOCOL_JSONRPC.to_string()])
            .build()
            .create_from_card_with_interface(&card)
            .await
            .unwrap();
        assert_eq!(selected.protocol_binding, TRANSPORT_PROTOCOL_JSONRPC);
    }

    /// The version a client sends to a card that lists 1.0 and then 1.1: the
    /// newest with `unstable-1-1`, and without it 1.0 at the interface listed
    /// first, as before 1.1.
    #[tokio::test]
    async fn test_the_version_sent_follows_the_feature() {
        use crate::middleware::CallInterceptor;
        use std::sync::Mutex;

        struct Sees(Arc<Mutex<Vec<String>>>);

        #[async_trait::async_trait]
        impl CallInterceptor for Sees {
            async fn before(
                &self,
                _: &str,
                params: &mut crate::ServiceParams,
            ) -> Result<(), A2AError> {
                self.0
                    .lock()
                    .unwrap()
                    .extend(params[SVC_PARAM_VERSION].clone());
                Ok(())
            }
        }

        let interface = |path: &str, version: &str| {
            AgentInterface::new(
                format!("http://127.0.0.1:1/{path}"),
                TRANSPORT_PROTOCOL_JSONRPC,
            )
            .with_protocol_version(version)
        };
        let card = card_with_interfaces(vec![interface("old", "1.0"), interface("new", "1.1")]);
        let seen = Arc::new(Mutex::new(Vec::new()));
        let factory = A2AClientFactory::builder()
            .with_interceptor(Arc::new(Sees(seen.clone())))
            .build();
        let (client, selected) = factory
            .create_from_card_with_interface(&card)
            .await
            .unwrap();
        // Nothing listens: what matters is the version the call set out with.
        let _ = client.get_task(&GetTaskRequest::new("t1")).await;

        let (version, path) = if cfg!(feature = "unstable-1-1") {
            ("1.1", "new")
        } else {
            ("1.0", "old")
        };
        assert_eq!(*seen.lock().unwrap(), [version]);
        assert!(selected.url.ends_with(path), "{}", selected.url);
    }

    /// When the interface listed first cannot be reached, the next is tried:
    /// the card's order without `unstable-1-1`, and with it the interfaces of
    /// one binding together, as the card first lists the binding.
    #[tokio::test]
    async fn test_a_failed_connect_falls_back_in_the_order_the_feature_gives() {
        struct Down(Arc<dyn TransportFactory>, &'static str);

        #[async_trait::async_trait]
        impl TransportFactory for Down {
            fn protocol(&self) -> &str {
                self.0.protocol()
            }

            async fn create(
                &self,
                card: &AgentCard,
                iface: &AgentInterface,
            ) -> Result<Box<dyn crate::Transport>, A2AError> {
                if iface.url == self.1 {
                    return Err(A2AError::internal("down"));
                }
                self.0.create(card, iface).await
            }
        }

        let rest: Arc<dyn TransportFactory> =
            Arc::new(crate::rest::RestTransportFactory::new(None));
        let json_rpc = crate::jsonrpc::JsonRpcTransportFactory::new(None);
        let factory = A2AClientFactory::builder()
            .no_defaults()
            .register(Arc::new(Down(rest, "http://localhost/rest-a")))
            .register(Arc::new(json_rpc))
            .build();
        let card = card_with_interfaces(vec![
            AgentInterface::new("http://localhost/rest-a", TRANSPORT_PROTOCOL_HTTP_JSON),
            AgentInterface::new("http://localhost/jsonrpc-b", TRANSPORT_PROTOCOL_JSONRPC),
            AgentInterface::new("http://localhost/rest-c", TRANSPORT_PROTOCOL_HTTP_JSON),
        ]);
        let (_, selected) = factory
            .create_from_card_with_interface(&card)
            .await
            .unwrap();
        let expected = if cfg!(feature = "unstable-1-1") {
            "http://localhost/rest-c"
        } else {
            "http://localhost/jsonrpc-b"
        };
        assert_eq!(selected.url, expected);
    }

    #[test]
    fn test_builder_no_defaults() {
        let factory = A2AClientFactory::builder().no_defaults().build();
        assert!(factory.factories.is_empty());
    }

    #[test]
    fn test_builder_preferred_bindings() {
        let factory = A2AClientFactory::builder()
            .preferred_bindings(vec!["grpc".to_string()])
            .build();
        assert_eq!(factory.preferred_bindings, vec!["grpc"]);
    }

    #[test]
    fn test_builder_with_interceptor() {
        use crate::middleware::LoggingInterceptor;
        let factory = A2AClientFactory::builder()
            .with_interceptor(Arc::new(LoggingInterceptor))
            .build();
        assert_eq!(factory.interceptors.len(), 1);
    }

    #[tokio::test]
    async fn test_create_from_card_no_matching_transport() {
        let factory = A2AClientFactory::builder().no_defaults().build();
        let card = AgentCard::new("test", "test agent", "1.0")
            .with_supported_interfaces(vec![AgentInterface::new("http://localhost", "unknown")])
            .with_default_input_modes(vec!["text".into()])
            .with_default_output_modes(vec!["text".into()]);
        let result = factory.create_from_card(&card).await;
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn test_create_from_card_with_interface_returns_selected_interface() {
        let factory = A2AClientFactory::builder().build();
        let mut iface = AgentInterface::new("http://localhost/jsonrpc", TRANSPORT_PROTOCOL_JSONRPC);
        iface.tenant = Some("tenant-42".to_string());
        let card = AgentCard::new("test", "test agent", "1.0")
            .with_supported_interfaces(vec![iface])
            .with_default_input_modes(vec!["text".into()])
            .with_default_output_modes(vec!["text".into()]);

        let (_client, selected) = factory
            .create_from_card_with_interface(&card)
            .await
            .unwrap();
        assert_eq!(selected.protocol_binding, TRANSPORT_PROTOCOL_JSONRPC);
        assert_eq!(selected.tenant.as_deref(), Some("tenant-42"));
    }

    fn card_with_tenant(tenant: Option<&str>) -> AgentCard {
        let mut iface = AgentInterface::new("http://localhost/jsonrpc", TRANSPORT_PROTOCOL_JSONRPC);
        iface.tenant = tenant.map(str::to_string);
        AgentCard::new("test", "test agent", "1.0")
            .with_supported_interfaces(vec![iface])
            .with_default_input_modes(vec!["text".into()])
            .with_default_output_modes(vec!["text".into()])
    }

    /// A2A §8.3.2 rule 4: the factory carries the declared tenant onto the
    /// client, so every request echoes it without the caller doing anything.
    #[tokio::test]
    async fn test_create_from_card_applies_the_declared_tenant() {
        let factory = A2AClientFactory::builder().build();
        let client = factory
            .create_from_card(&card_with_tenant(Some("tenant-42")))
            .await
            .unwrap();
        assert_eq!(client.tenant(), Some("tenant-42"));
    }

    /// An entry that declares no tenant leaves the client with none, so the
    /// field stays omitted rather than being defaulted.
    #[tokio::test]
    async fn test_create_from_card_without_a_declared_tenant() {
        let factory = A2AClientFactory::builder().build();
        let client = factory
            .create_from_card(&card_with_tenant(None))
            .await
            .unwrap();
        assert_eq!(client.tenant(), None);
    }

    /// The empty string is proto3's default for an unset field, so it means
    /// "not declared" — not a tenant named "".
    #[tokio::test]
    async fn test_create_from_card_treats_an_empty_tenant_as_undeclared() {
        let factory = A2AClientFactory::builder().build();
        let client = factory
            .create_from_card(&card_with_tenant(Some("")))
            .await
            .unwrap();
        assert_eq!(client.tenant(), None);
    }

    #[cfg(feature = "unstable-1-1")]
    #[test]
    fn test_negotiated_version() {
        for (declared, version) in [
            ("1.0", A2AVersion::V1_0),
            ("1.1", A2AVersion::V1_1),
            ("1.0.1", A2AVersion::V1_0),
            ("1", A2AVersion::V1_0),
            // A later minor is spoken as the newest this client knows.
            ("1.2", A2AVersion::V1_1),
            // What does not parse reads as 1.0, as before 1.1.
            ("", A2AVersion::V1_0),
            ("bad", A2AVersion::V1_0),
        ] {
            assert_eq!(negotiated_version(declared), version, "{declared:?}");
        }
    }

    #[cfg(feature = "unstable-1-1")]
    fn at(binding: &str, version: &str) -> AgentInterface {
        AgentInterface::new(format!("http://localhost/{binding}/{version}"), binding)
            .with_protocol_version(version)
    }

    #[cfg(feature = "unstable-1-1")]
    async fn selected(
        factory: &A2AClientFactory,
        interfaces: Vec<AgentInterface>,
    ) -> Result<(A2AVersion, AgentInterface), A2AError> {
        let (client, interface) = factory
            .create_from_card_with_interface(&card_with_interfaces(interfaces))
            .await?;
        Ok((client.version(), interface))
    }

    /// The newest version of the binding is spoken, whatever the card's order,
    /// and a 1.0 card gives the 1.0 client it always did.
    #[cfg(feature = "unstable-1-1")]
    #[tokio::test]
    async fn test_create_from_card_speaks_the_newest_version() {
        let factory = A2AClientFactory::builder().build();
        for interfaces in [
            vec![
                at(TRANSPORT_PROTOCOL_JSONRPC, "1.0"),
                at(TRANSPORT_PROTOCOL_JSONRPC, "1.1"),
            ],
            vec![
                at(TRANSPORT_PROTOCOL_JSONRPC, "1.1"),
                at(TRANSPORT_PROTOCOL_JSONRPC, "1.0"),
            ],
        ] {
            let (version, interface) = selected(&factory, interfaces).await.unwrap();
            assert_eq!(version, A2AVersion::V1_1);
            assert_eq!(interface.protocol_version, "1.1");
        }
        let only_1_0 = vec![at(TRANSPORT_PROTOCOL_JSONRPC, "1.0")];
        let (version, _) = selected(&factory, only_1_0).await.unwrap();
        assert_eq!(version, A2AVersion::V1_0);
    }

    /// The card's order still picks the binding: a newer version of a binding
    /// the card lists later does not outrank the first.
    #[cfg(feature = "unstable-1-1")]
    #[tokio::test]
    async fn test_create_from_card_picks_the_binding_before_the_version() {
        let interfaces = || {
            vec![
                at(TRANSPORT_PROTOCOL_HTTP_JSON, "1.0"),
                at(TRANSPORT_PROTOCOL_JSONRPC, "1.1"),
            ]
        };
        let (version, interface) = selected(&A2AClientFactory::builder().build(), interfaces())
            .await
            .unwrap();
        assert_eq!(version, A2AVersion::V1_0);
        assert_eq!(interface.protocol_binding, TRANSPORT_PROTOCOL_HTTP_JSON);

        // Refusing 1.0 takes the binding that offers 1.1.
        let factory = A2AClientFactory::builder()
            .minimum_version(A2AVersion::V1_1)
            .build();
        let (version, interface) = selected(&factory, interfaces()).await.unwrap();
        assert_eq!(version, A2AVersion::V1_1);
        assert_eq!(interface.protocol_binding, TRANSPORT_PROTOCOL_JSONRPC);
    }

    #[cfg(feature = "unstable-1-1")]
    #[tokio::test]
    async fn test_minimum_version_refuses_a_card_without_it() {
        let factory = A2AClientFactory::builder()
            .minimum_version(A2AVersion::V1_1)
            .build();
        let error = selected(&factory, vec![at(TRANSPORT_PROTOCOL_JSONRPC, "1.0")])
            .await
            .unwrap_err();
        assert_eq!(error.code, error_code::VERSION_NOT_SUPPORTED);

        // Not a version problem: nothing there speaks this binding at all.
        let error = selected(&factory, vec![at("unknown", "1.1")])
            .await
            .unwrap_err();
        assert_eq!(error.code, error_code::UNSUPPORTED_OPERATION);
    }

    /// A client that signals its own version stays off an interface of a
    /// later one, whatever the card's order, and takes it when the limit is
    /// lifted.
    #[cfg(feature = "unstable-1-1")]
    #[tokio::test]
    async fn test_maximum_version_keeps_a_client_off_a_newer_interface() {
        let json_rpc = |version| at(TRANSPORT_PROTOCOL_JSONRPC, version);
        for interfaces in [
            vec![json_rpc("1.0"), json_rpc("1.1")],
            vec![json_rpc("1.1"), json_rpc("1.0")],
        ] {
            let (version, interface) = selected(
                &A2AClientFactory::builder()
                    .maximum_version(A2AVersion::V1_0)
                    .build(),
                interfaces.clone(),
            )
            .await
            .unwrap();
            assert_eq!(version, A2AVersion::V1_0);
            assert!(interface.url.ends_with("/1.0"), "{}", interface.url);

            let (version, interface) = selected(&A2AClientFactory::builder().build(), interfaces)
                .await
                .unwrap();
            assert_eq!(version, A2AVersion::V1_1);
            assert!(interface.url.ends_with("/1.1"), "{}", interface.url);
        }

        // The limit applies to every binding: the first one listed is passed over.
        let interfaces = vec![
            at(TRANSPORT_PROTOCOL_JSONRPC, "1.1"),
            at(TRANSPORT_PROTOCOL_HTTP_JSON, "1.0"),
        ];
        let factory = A2AClientFactory::builder()
            .maximum_version(A2AVersion::V1_0)
            .build();
        let (_, interface) = selected(&factory, interfaces).await.unwrap();
        assert_eq!(interface.protocol_binding, TRANSPORT_PROTOCOL_HTTP_JSON);
    }

    /// An interface the client cannot use does not move its binding up the
    /// card's order: the first usable one decides, as before 1.1.
    #[cfg(feature = "unstable-1-1")]
    #[tokio::test]
    async fn test_an_interface_left_out_does_not_rank_its_binding() {
        let (rest, json_rpc) = (TRANSPORT_PROTOCOL_HTTP_JSON, TRANSPORT_PROTOCOL_JSONRPC);
        // A later major has no factory.
        let interfaces = vec![at(rest, "2.0"), at(json_rpc, "1.0"), at(rest, "1.0")];
        let (_, interface) = selected(&A2AClientFactory::builder().build(), interfaces)
            .await
            .unwrap();
        assert_eq!(interface.protocol_binding, json_rpc);

        // Neither has one above the client's maximum.
        let interfaces = vec![at(rest, "1.1"), at(json_rpc, "1.0"), at(rest, "1.0")];
        let factory = A2AClientFactory::builder()
            .maximum_version(A2AVersion::V1_0)
            .build();
        let (_, interface) = selected(&factory, interfaces).await.unwrap();
        assert_eq!(interface.protocol_binding, json_rpc);

        // Nor one below its minimum.
        let interfaces = vec![at(rest, "1.0"), at(json_rpc, "1.1"), at(rest, "1.1")];
        let factory = A2AClientFactory::builder()
            .minimum_version(A2AVersion::V1_1)
            .build();
        let (_, interface) = selected(&factory, interfaces).await.unwrap();
        assert_eq!(interface.protocol_binding, json_rpc);
    }

    #[cfg(feature = "unstable-1-1")]
    #[tokio::test]
    async fn test_maximum_version_refuses_a_card_with_only_newer_interfaces() {
        let factory = A2AClientFactory::builder()
            .maximum_version(A2AVersion::V1_0)
            .build();
        let error = selected(&factory, vec![at(TRANSPORT_PROTOCOL_JSONRPC, "1.1")])
            .await
            .unwrap_err();
        assert_eq!(error.code, error_code::VERSION_NOT_SUPPORTED);
        assert!(error.message.ends_with("1.0"), "{}", error.message);

        // Not a version problem: nothing there speaks this binding at all.
        let error = selected(&factory, vec![at("unknown", "1.1")])
            .await
            .unwrap_err();
        assert_eq!(error.code, error_code::UNSUPPORTED_OPERATION);
    }

    /// A minimum above the maximum matches nothing, and is an error, not a panic.
    #[cfg(feature = "unstable-1-1")]
    #[tokio::test]
    async fn test_a_minimum_above_the_maximum_matches_no_interface() {
        let factory = A2AClientFactory::builder()
            .minimum_version(A2AVersion::V1_1)
            .maximum_version(A2AVersion::V1_0)
            .build();
        for version in ["1.0", "1.1"] {
            let interfaces = vec![at(TRANSPORT_PROTOCOL_JSONRPC, version)];
            let error = selected(&factory, interfaces).await.unwrap_err();
            assert_eq!(error.code, error_code::VERSION_NOT_SUPPORTED, "{version}");
        }
    }
}
