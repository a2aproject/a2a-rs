// Copyright AGNTCY Contributors (https://github.com/agntcy)
// Copyright A2A Contributors (https://github.com/a2aproject)
// SPDX-License-Identifier: Apache-2.0
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::Value;
use std::collections::{BTreeMap, HashMap};

use crate::types::{ProtocolVersion, TRANSPORT_PROTOCOL_GRPC, TransportProtocol};

// ---------------------------------------------------------------------------
// AgentCard
// ---------------------------------------------------------------------------

/// Self-describing manifest for an agent.
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "fuzzing", derive(arbitrary::Arbitrary))]
#[serde(rename_all = "camelCase")]
pub struct AgentCard {
    pub name: String,
    #[serde(default)]
    pub description: String,
    pub version: String,
    pub supported_interfaces: Vec<AgentInterface>,
    pub capabilities: AgentCapabilities,
    #[serde(default)]
    pub default_input_modes: Vec<String>,
    #[serde(default)]
    pub default_output_modes: Vec<String>,
    #[serde(default, deserialize_with = "deserialize_vec_null_as_default")]
    pub skills: Vec<AgentSkill>,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<AgentProvider>,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub documentation_url: Option<String>,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub icon_url: Option<String>,

    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        serialize_with = "serialize_optional_sorted_map"
    )]
    pub security_schemes: Option<HashMap<String, SecurityScheme>>,

    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        serialize_with = "serialize_optional_security_requirements",
        deserialize_with = "deserialize_optional_security_requirements"
    )]
    pub security_requirements: Option<Vec<SecurityRequirement>>,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signatures: Option<Vec<AgentCardSignature>>,
}

impl AgentCard {
    /// A card with no interfaces, modes or skills yet, and default capabilities.
    pub fn new(
        name: impl Into<String>,
        description: impl Into<String>,
        version: impl Into<String>,
    ) -> Self {
        AgentCard {
            name: name.into(),
            description: description.into(),
            version: version.into(),
            supported_interfaces: Vec::new(),
            capabilities: AgentCapabilities::default(),
            default_input_modes: Vec::new(),
            default_output_modes: Vec::new(),
            skills: Vec::new(),
            provider: None,
            documentation_url: None,
            icon_url: None,
            security_schemes: None,
            security_requirements: None,
            signatures: None,
        }
    }

    /// Sets [`supported_interfaces`](Self::supported_interfaces).
    pub fn with_supported_interfaces(mut self, supported_interfaces: Vec<AgentInterface>) -> Self {
        self.supported_interfaces = supported_interfaces;
        self
    }

    /// Sets [`capabilities`](Self::capabilities).
    pub fn with_capabilities(mut self, capabilities: AgentCapabilities) -> Self {
        self.capabilities = capabilities;
        self
    }

    /// Sets [`default_input_modes`](Self::default_input_modes).
    pub fn with_default_input_modes(mut self, default_input_modes: Vec<String>) -> Self {
        self.default_input_modes = default_input_modes;
        self
    }

    /// Sets [`default_output_modes`](Self::default_output_modes).
    pub fn with_default_output_modes(mut self, default_output_modes: Vec<String>) -> Self {
        self.default_output_modes = default_output_modes;
        self
    }

    /// Sets [`skills`](Self::skills).
    pub fn with_skills(mut self, skills: Vec<AgentSkill>) -> Self {
        self.skills = skills;
        self
    }

    /// Sets [`provider`](Self::provider).
    pub fn with_provider(mut self, provider: AgentProvider) -> Self {
        self.provider = Some(provider);
        self
    }

    /// Sets [`documentation_url`](Self::documentation_url).
    pub fn with_documentation_url(mut self, documentation_url: impl Into<String>) -> Self {
        self.documentation_url = Some(documentation_url.into());
        self
    }

    /// Sets [`icon_url`](Self::icon_url).
    pub fn with_icon_url(mut self, icon_url: impl Into<String>) -> Self {
        self.icon_url = Some(icon_url.into());
        self
    }

    /// Sets [`security_schemes`](Self::security_schemes).
    pub fn with_security_schemes(
        mut self,
        security_schemes: HashMap<String, SecurityScheme>,
    ) -> Self {
        self.security_schemes = Some(security_schemes);
        self
    }

    /// Sets [`security_requirements`](Self::security_requirements).
    pub fn with_security_requirements(
        mut self,
        security_requirements: Vec<SecurityRequirement>,
    ) -> Self {
        self.security_requirements = Some(security_requirements);
        self
    }

    /// Sets [`signatures`](Self::signatures).
    pub fn with_signatures(mut self, signatures: Vec<AgentCardSignature>) -> Self {
        self.signatures = Some(signatures);
        self
    }
}

fn deserialize_vec_null_as_default<'de, D, T>(deserializer: D) -> Result<Vec<T>, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de>,
{
    Ok(Option::<Vec<T>>::deserialize(deserializer)?.unwrap_or_default())
}

fn deserialize_optional_security_requirements<'de, D>(
    deserializer: D,
) -> Result<Option<Vec<SecurityRequirement>>, D::Error>
where
    D: Deserializer<'de>,
{
    let raw = Option::<Vec<Value>>::deserialize(deserializer)?;

    raw.map(|items| {
        items
            .into_iter()
            .map(parse_security_requirement_value)
            .collect()
    })
    .transpose()
}

fn serialize_optional_security_requirements<S>(
    requirements: &Option<Vec<SecurityRequirement>>,
    serializer: S,
) -> Result<S::Ok, S::Error>
where
    S: Serializer,
{
    match requirements {
        Some(requirements) => requirements
            .iter()
            .map(|requirement| {
                let schemes = requirement
                    .iter()
                    .map(|(scheme, scopes)| {
                        (scheme.as_str(), SerializedSecurityScopes { list: scopes })
                    })
                    .collect();
                SerializedSecurityRequirement { schemes }
            })
            .collect::<Vec<_>>()
            .serialize(serializer),
        None => serializer.serialize_none(),
    }
}

#[derive(Serialize)]
struct SerializedSecurityRequirement<'a> {
    // BTreeMap, not HashMap: a requirement with several schemes must serialize in
    // a stable key order so cards are byte-stable for diffs, caching and signing.
    schemes: BTreeMap<&'a str, SerializedSecurityScopes<'a>>,
}

#[derive(Serialize)]
struct SerializedSecurityScopes<'a> {
    // ProtoJSON (a2a-pb, Python SDK) omits an empty StringList, so an empty scope
    // list serializes as {} rather than {"list": []}. A proto reader treats them
    // the same; this pins the canonical form.
    #[serde(skip_serializing_if = "<[String]>::is_empty")]
    list: &'a [String],
}

/// Serialize a map with its keys in sorted order.
///
/// The card's maps are `HashMap`s, so iteration order differs between instances
/// and between processes. Sorting at the serialization boundary keeps the public
/// types unchanged while making a card reproducible for diffs and for a content
/// hash, which is one of the ETag forms section 8.6.1 allows. Signatures are not
/// affected: section 8.4.1 canonicalises with JCS, which already orders keys.
fn serialize_sorted_map<S, V>(map: &HashMap<String, V>, serializer: S) -> Result<S::Ok, S::Error>
where
    S: Serializer,
    V: Serialize,
{
    map.iter().collect::<BTreeMap<_, _>>().serialize(serializer)
}

/// [`serialize_sorted_map`] for an optional field.
fn serialize_optional_sorted_map<S, V>(
    map: &Option<HashMap<String, V>>,
    serializer: S,
) -> Result<S::Ok, S::Error>
where
    S: Serializer,
    V: Serialize,
{
    match map {
        Some(map) => serialize_sorted_map(map, serializer),
        None => serializer.serialize_none(),
    }
}

fn parse_security_requirement_value<E>(value: Value) -> Result<SecurityRequirement, E>
where
    E: serde::de::Error,
{
    if let Ok(requirement) = serde_json::from_value::<SecurityRequirement>(value.clone()) {
        return Ok(requirement);
    }

    let Value::Object(mut object) = value else {
        return Err(E::custom("security requirement must be an object"));
    };

    if let Some(schemes) = object.remove("schemes") {
        return parse_security_requirement_map::<E>(schemes);
    }

    Err(E::custom("invalid security requirement shape"))
}

fn parse_security_requirement_map<E>(value: Value) -> Result<SecurityRequirement, E>
where
    E: serde::de::Error,
{
    let Value::Object(object) = value else {
        return Err(E::custom("security requirement schemes must be an object"));
    };

    let mut requirement = HashMap::new();
    for (scheme, scopes_value) in object {
        let scopes = match scopes_value {
            Value::Array(_) => serde_json::from_value::<Vec<String>>(scopes_value)
                .map_err(|e| E::custom(format!("invalid security scopes for {scheme}: {e}")))?,
            Value::Object(mut wrapped) => match wrapped.remove("list") {
                Some(list) => serde_json::from_value::<Vec<String>>(list).map_err(|e| {
                    E::custom(format!("invalid wrapped security scopes for {scheme}: {e}"))
                })?,
                // ProtoJSON omits an empty StringList, so {} is the same as {"list": []}.
                None if wrapped.is_empty() => Vec::new(),
                None => {
                    return Err(E::custom(format!(
                        "invalid wrapped security scopes for {scheme}"
                    )));
                }
            },
            _ => {
                return Err(E::custom(format!(
                    "security scopes for {scheme} must be a list"
                )));
            }
        };

        requirement.insert(scheme, scopes);
    }

    Ok(requirement)
}

// ---------------------------------------------------------------------------
// AgentInterface
// ---------------------------------------------------------------------------

/// A URL + protocol binding combination for reaching the agent.
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq)]
pub struct AgentInterface {
    pub url: String,
    pub protocol_binding: TransportProtocol,
    pub protocol_version: ProtocolVersion,
    pub tenant: Option<String>,
}

// A derived `Arbitrary` would fill `url` independently of `protocol_binding`,
// producing combinations `new()` never does (e.g. a `grpc` binding paired
// with an un-normalized `http://` URL) -- valid per the type but not
// round-trip-stable, since `Serialize`/`Deserialize` always normalize.
// Route through the same normalization instead, so a fuzz-generated value
// is exactly as a real caller's `new()` would have built it.
#[cfg(feature = "fuzzing")]
impl<'a> arbitrary::Arbitrary<'a> for AgentInterface {
    fn arbitrary(u: &mut arbitrary::Unstructured<'a>) -> arbitrary::Result<Self> {
        let url = String::arbitrary(u)?;
        let protocol_binding = TransportProtocol::arbitrary(u)?;
        Ok(AgentInterface {
            url: normalize_agent_interface_url(url, &protocol_binding),
            protocol_binding,
            protocol_version: ProtocolVersion::arbitrary(u)?,
            tenant: Option::<String>::arbitrary(u)?,
        })
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct AgentInterfaceSerde {
    url: String,
    protocol_binding: TransportProtocol,
    protocol_version: ProtocolVersion,
    #[serde(default)]
    tenant: Option<String>,
}

fn normalize_agent_interface_url(url: String, protocol_binding: &str) -> String {
    if protocol_binding.eq_ignore_ascii_case(TRANSPORT_PROTOCOL_GRPC) {
        if let Some(stripped) = url.strip_prefix("http://") {
            return stripped.to_string();
        }
    }

    url
}

impl AgentInterface {
    pub fn new(url: impl Into<String>, protocol_binding: impl Into<String>) -> Self {
        let protocol_binding = protocol_binding.into();
        AgentInterface {
            url: normalize_agent_interface_url(url.into(), &protocol_binding),
            protocol_binding,
            protocol_version: crate::VERSION.to_string(),
            tenant: None,
        }
    }

    /// Sets [`protocol_version`](Self::protocol_version).
    pub fn with_protocol_version(mut self, protocol_version: impl Into<String>) -> Self {
        self.protocol_version = protocol_version.into();
        self
    }

    /// Sets [`tenant`](Self::tenant).
    pub fn with_tenant(mut self, tenant: impl Into<String>) -> Self {
        self.tenant = Some(tenant.into());
        self
    }

    pub fn wire_url(&self) -> String {
        normalize_agent_interface_url(self.url.clone(), &self.protocol_binding)
    }
}

impl Serialize for AgentInterface {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeStruct;

        let mut state = serializer
            .serialize_struct("AgentInterface", if self.tenant.is_some() { 4 } else { 3 })?;
        state.serialize_field("url", &self.wire_url())?;
        state.serialize_field("protocolBinding", &self.protocol_binding)?;
        state.serialize_field("protocolVersion", &self.protocol_version)?;
        if let Some(tenant) = &self.tenant {
            state.serialize_field("tenant", tenant)?;
        }
        state.end()
    }
}

impl<'de> Deserialize<'de> for AgentInterface {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = AgentInterfaceSerde::deserialize(deserializer)?;

        Ok(Self {
            url: normalize_agent_interface_url(raw.url, &raw.protocol_binding),
            protocol_binding: raw.protocol_binding,
            protocol_version: raw.protocol_version,
            tenant: raw.tenant,
        })
    }
}

// ---------------------------------------------------------------------------
// AgentProvider
// ---------------------------------------------------------------------------

/// Information about the agent's service provider.
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "fuzzing", derive(arbitrary::Arbitrary))]
#[serde(rename_all = "camelCase")]
pub struct AgentProvider {
    pub organization: String,
    pub url: String,
}

impl AgentProvider {
    /// The organization behind the agent, with its website.
    pub fn new(organization: impl Into<String>, url: impl Into<String>) -> Self {
        AgentProvider {
            organization: organization.into(),
            url: url.into(),
        }
    }
}

// ---------------------------------------------------------------------------
// AgentCapabilities
// ---------------------------------------------------------------------------

/// Optional capabilities supported by an agent.
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[cfg_attr(feature = "fuzzing", derive(arbitrary::Arbitrary))]
#[serde(rename_all = "camelCase")]
pub struct AgentCapabilities {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub streaming: Option<bool>,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub push_notifications: Option<bool>,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub extensions: Option<Vec<AgentExtension>>,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub extended_agent_card: Option<bool>,

    /// Whether the agent accepts artifacts written by the client. The
    /// SDK's default request handler does not accept them yet.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user_artifacts: Option<bool>,
}

impl AgentCapabilities {
    /// Sets [`streaming`](Self::streaming).
    pub fn with_streaming(mut self, streaming: bool) -> Self {
        self.streaming = Some(streaming);
        self
    }

    /// Sets [`push_notifications`](Self::push_notifications).
    pub fn with_push_notifications(mut self, push_notifications: bool) -> Self {
        self.push_notifications = Some(push_notifications);
        self
    }

    /// Sets [`extensions`](Self::extensions).
    pub fn with_extensions(mut self, extensions: Vec<AgentExtension>) -> Self {
        self.extensions = Some(extensions);
        self
    }

    /// Sets [`extended_agent_card`](Self::extended_agent_card).
    pub fn with_extended_agent_card(mut self, extended_agent_card: bool) -> Self {
        self.extended_agent_card = Some(extended_agent_card);
        self
    }

    /// Sets [`user_artifacts`](Self::user_artifacts).
    pub fn with_user_artifacts(mut self, user_artifacts: bool) -> Self {
        self.user_artifacts = Some(user_artifacts);
        self
    }
}

// ---------------------------------------------------------------------------
// AgentExtension
// ---------------------------------------------------------------------------

/// A protocol extension supported by the agent.
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "fuzzing", derive(arbitrary::Arbitrary))]
#[serde(rename_all = "camelCase")]
pub struct AgentExtension {
    pub uri: String,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub required: Option<bool>,

    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        serialize_with = "serialize_optional_sorted_map"
    )]
    #[cfg_attr(feature = "fuzzing", arbitrary(default))]
    pub params: Option<HashMap<String, Value>>,
}

impl AgentExtension {
    /// The extension identified by `uri`.
    pub fn new(uri: impl Into<String>) -> Self {
        AgentExtension {
            uri: uri.into(),
            description: None,
            required: None,
            params: None,
        }
    }

    /// Sets [`description`](Self::description).
    pub fn with_description(mut self, description: impl Into<String>) -> Self {
        self.description = Some(description.into());
        self
    }

    /// Sets [`required`](Self::required).
    pub fn with_required(mut self, required: bool) -> Self {
        self.required = Some(required);
        self
    }

    /// Sets [`params`](Self::params).
    pub fn with_params(mut self, params: HashMap<String, Value>) -> Self {
        self.params = Some(params);
        self
    }
}

// ---------------------------------------------------------------------------
// AgentSkill
// ---------------------------------------------------------------------------

/// A distinct capability or function that an agent can perform.
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "fuzzing", derive(arbitrary::Arbitrary))]
#[serde(rename_all = "camelCase")]
pub struct AgentSkill {
    pub id: String,
    pub name: String,
    pub description: String,
    pub tags: Vec<String>,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub examples: Option<Vec<String>>,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_modes: Option<Vec<String>>,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_modes: Option<Vec<String>>,

    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        serialize_with = "serialize_optional_security_requirements",
        deserialize_with = "deserialize_optional_security_requirements"
    )]
    pub security_requirements: Option<Vec<SecurityRequirement>>,
}

impl AgentSkill {
    /// A skill without examples, modes or security requirements of its own.
    pub fn new(
        id: impl Into<String>,
        name: impl Into<String>,
        description: impl Into<String>,
        tags: Vec<String>,
    ) -> Self {
        AgentSkill {
            id: id.into(),
            name: name.into(),
            description: description.into(),
            tags,
            examples: None,
            input_modes: None,
            output_modes: None,
            security_requirements: None,
        }
    }

    /// Sets [`examples`](Self::examples).
    pub fn with_examples(mut self, examples: Vec<String>) -> Self {
        self.examples = Some(examples);
        self
    }

    /// Sets [`input_modes`](Self::input_modes).
    pub fn with_input_modes(mut self, input_modes: Vec<String>) -> Self {
        self.input_modes = Some(input_modes);
        self
    }

    /// Sets [`output_modes`](Self::output_modes).
    pub fn with_output_modes(mut self, output_modes: Vec<String>) -> Self {
        self.output_modes = Some(output_modes);
        self
    }

    /// Sets [`security_requirements`](Self::security_requirements).
    pub fn with_security_requirements(
        mut self,
        security_requirements: Vec<SecurityRequirement>,
    ) -> Self {
        self.security_requirements = Some(security_requirements);
        self
    }
}

// ---------------------------------------------------------------------------
// SecurityScheme (field-presence union)
// ---------------------------------------------------------------------------

/// A security scheme for authorizing requests, following OpenAPI 3.0.
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq)]
#[cfg_attr(feature = "fuzzing", derive(arbitrary::Arbitrary))]
pub enum SecurityScheme {
    ApiKey(ApiKeySecurityScheme),
    HttpAuth(HttpAuthSecurityScheme),
    OAuth2(OAuth2SecurityScheme),
    OpenIdConnect(OpenIdConnectSecurityScheme),
    MutualTls(MutualTlsSecurityScheme),
}

impl Serialize for SecurityScheme {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeMap;
        let mut map = serializer.serialize_map(Some(1))?;
        match self {
            SecurityScheme::ApiKey(s) => map.serialize_entry("apiKeySecurityScheme", s)?,
            SecurityScheme::HttpAuth(s) => map.serialize_entry("httpAuthSecurityScheme", s)?,
            SecurityScheme::OAuth2(s) => map.serialize_entry("oauth2SecurityScheme", s)?,
            SecurityScheme::OpenIdConnect(s) => {
                map.serialize_entry("openIdConnectSecurityScheme", s)?
            }
            SecurityScheme::MutualTls(s) => map.serialize_entry("mtlsSecurityScheme", s)?,
        }
        map.end()
    }
}

impl<'de> Deserialize<'de> for SecurityScheme {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw: HashMap<String, Value> = HashMap::deserialize(deserializer)?;
        if let Some(v) = raw.get("apiKeySecurityScheme") {
            Ok(SecurityScheme::ApiKey(
                serde_json::from_value(v.clone()).map_err(serde::de::Error::custom)?,
            ))
        } else if let Some(v) = raw.get("httpAuthSecurityScheme") {
            Ok(SecurityScheme::HttpAuth(
                serde_json::from_value(v.clone()).map_err(serde::de::Error::custom)?,
            ))
        } else if let Some(v) = raw.get("oauth2SecurityScheme") {
            Ok(SecurityScheme::OAuth2(
                serde_json::from_value(v.clone()).map_err(serde::de::Error::custom)?,
            ))
        } else if let Some(v) = raw.get("openIdConnectSecurityScheme") {
            Ok(SecurityScheme::OpenIdConnect(
                serde_json::from_value(v.clone()).map_err(serde::de::Error::custom)?,
            ))
        } else if let Some(v) = raw.get("mtlsSecurityScheme") {
            Ok(SecurityScheme::MutualTls(
                serde_json::from_value(v.clone()).map_err(serde::de::Error::custom)?,
            ))
        } else {
            Err(serde::de::Error::custom("unknown security scheme variant"))
        }
    }
}

// ---------------------------------------------------------------------------
// Security scheme types
// ---------------------------------------------------------------------------

#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "fuzzing", derive(arbitrary::Arbitrary))]
#[serde(rename_all = "camelCase")]
pub struct ApiKeySecurityScheme {
    pub location: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

impl ApiKeySecurityScheme {
    /// An API key sent in `location` under `name`.
    pub fn new(location: impl Into<String>, name: impl Into<String>) -> Self {
        ApiKeySecurityScheme {
            location: location.into(),
            name: name.into(),
            description: None,
        }
    }

    /// Sets [`description`](Self::description).
    pub fn with_description(mut self, description: impl Into<String>) -> Self {
        self.description = Some(description.into());
        self
    }
}

#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "fuzzing", derive(arbitrary::Arbitrary))]
#[serde(rename_all = "camelCase")]
pub struct HttpAuthSecurityScheme {
    pub scheme: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bearer_format: Option<String>,
}

impl HttpAuthSecurityScheme {
    /// HTTP authentication with `scheme`, such as `Bearer`.
    pub fn new(scheme: impl Into<String>) -> Self {
        HttpAuthSecurityScheme {
            scheme: scheme.into(),
            description: None,
            bearer_format: None,
        }
    }

    /// Sets [`description`](Self::description).
    pub fn with_description(mut self, description: impl Into<String>) -> Self {
        self.description = Some(description.into());
        self
    }

    /// Sets [`bearer_format`](Self::bearer_format).
    pub fn with_bearer_format(mut self, bearer_format: impl Into<String>) -> Self {
        self.bearer_format = Some(bearer_format.into());
        self
    }
}

#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "fuzzing", derive(arbitrary::Arbitrary))]
#[serde(rename_all = "camelCase")]
pub struct OAuth2SecurityScheme {
    pub flows: OAuthFlows,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub oauth2_metadata_url: Option<String>,
}

impl OAuth2SecurityScheme {
    /// OAuth 2.0 with the given flows.
    pub fn new(flows: OAuthFlows) -> Self {
        OAuth2SecurityScheme {
            flows,
            description: None,
            oauth2_metadata_url: None,
        }
    }

    /// Sets [`description`](Self::description).
    pub fn with_description(mut self, description: impl Into<String>) -> Self {
        self.description = Some(description.into());
        self
    }

    /// Sets [`oauth2_metadata_url`](Self::oauth2_metadata_url).
    pub fn with_oauth2_metadata_url(mut self, oauth2_metadata_url: impl Into<String>) -> Self {
        self.oauth2_metadata_url = Some(oauth2_metadata_url.into());
        self
    }
}

#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "fuzzing", derive(arbitrary::Arbitrary))]
#[serde(rename_all = "camelCase")]
pub struct OpenIdConnectSecurityScheme {
    pub open_id_connect_url: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

impl OpenIdConnectSecurityScheme {
    /// OpenID Connect discovered at `open_id_connect_url`.
    pub fn new(open_id_connect_url: impl Into<String>) -> Self {
        OpenIdConnectSecurityScheme {
            open_id_connect_url: open_id_connect_url.into(),
            description: None,
        }
    }

    /// Sets [`description`](Self::description).
    pub fn with_description(mut self, description: impl Into<String>) -> Self {
        self.description = Some(description.into());
        self
    }
}

#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
#[cfg_attr(feature = "fuzzing", derive(arbitrary::Arbitrary))]
#[serde(rename_all = "camelCase")]
pub struct MutualTlsSecurityScheme {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

impl MutualTlsSecurityScheme {
    /// Sets [`description`](Self::description).
    pub fn with_description(mut self, description: impl Into<String>) -> Self {
        self.description = Some(description.into());
        self
    }
}

// ---------------------------------------------------------------------------
// OAuth flows (field-presence union)
// ---------------------------------------------------------------------------

#[non_exhaustive]
#[derive(Debug, Clone, PartialEq)]
#[cfg_attr(feature = "fuzzing", derive(arbitrary::Arbitrary))]
pub enum OAuthFlows {
    AuthorizationCode(AuthorizationCodeOAuthFlow),
    ClientCredentials(ClientCredentialsOAuthFlow),
    DeviceCode(DeviceCodeOAuthFlow),
    Implicit(ImplicitOAuthFlow),
    Password(PasswordOAuthFlow),
}

impl Serialize for OAuthFlows {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeMap;
        let mut map = serializer.serialize_map(Some(1))?;
        match self {
            OAuthFlows::AuthorizationCode(f) => map.serialize_entry("authorizationCode", f)?,
            OAuthFlows::ClientCredentials(f) => map.serialize_entry("clientCredentials", f)?,
            OAuthFlows::DeviceCode(f) => map.serialize_entry("deviceCode", f)?,
            OAuthFlows::Implicit(f) => map.serialize_entry("implicit", f)?,
            OAuthFlows::Password(f) => map.serialize_entry("password", f)?,
        }
        map.end()
    }
}

impl<'de> Deserialize<'de> for OAuthFlows {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw: HashMap<String, Value> = HashMap::deserialize(deserializer)?;
        if let Some(v) = raw.get("authorizationCode") {
            Ok(OAuthFlows::AuthorizationCode(
                serde_json::from_value(v.clone()).map_err(serde::de::Error::custom)?,
            ))
        } else if let Some(v) = raw.get("clientCredentials") {
            Ok(OAuthFlows::ClientCredentials(
                serde_json::from_value(v.clone()).map_err(serde::de::Error::custom)?,
            ))
        } else if let Some(v) = raw.get("deviceCode") {
            Ok(OAuthFlows::DeviceCode(
                serde_json::from_value(v.clone()).map_err(serde::de::Error::custom)?,
            ))
        } else if let Some(v) = raw.get("implicit") {
            Ok(OAuthFlows::Implicit(
                serde_json::from_value(v.clone()).map_err(serde::de::Error::custom)?,
            ))
        } else if let Some(v) = raw.get("password") {
            Ok(OAuthFlows::Password(
                serde_json::from_value(v.clone()).map_err(serde::de::Error::custom)?,
            ))
        } else {
            Err(serde::de::Error::custom("unknown OAuth flow variant"))
        }
    }
}

#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "fuzzing", derive(arbitrary::Arbitrary))]
#[serde(rename_all = "camelCase")]
pub struct AuthorizationCodeOAuthFlow {
    pub authorization_url: String,
    pub token_url: String,
    #[serde(serialize_with = "serialize_sorted_map")]
    pub scopes: HashMap<String, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refresh_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pkce_required: Option<bool>,
}

impl AuthorizationCodeOAuthFlow {
    /// The authorization code flow.
    pub fn new(
        authorization_url: impl Into<String>,
        token_url: impl Into<String>,
        scopes: HashMap<String, String>,
    ) -> Self {
        AuthorizationCodeOAuthFlow {
            authorization_url: authorization_url.into(),
            token_url: token_url.into(),
            scopes,
            refresh_url: None,
            pkce_required: None,
        }
    }

    /// Sets [`refresh_url`](Self::refresh_url).
    pub fn with_refresh_url(mut self, refresh_url: impl Into<String>) -> Self {
        self.refresh_url = Some(refresh_url.into());
        self
    }

    /// Sets [`pkce_required`](Self::pkce_required).
    pub fn with_pkce_required(mut self, pkce_required: bool) -> Self {
        self.pkce_required = Some(pkce_required);
        self
    }
}

#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "fuzzing", derive(arbitrary::Arbitrary))]
#[serde(rename_all = "camelCase")]
pub struct ClientCredentialsOAuthFlow {
    pub token_url: String,
    #[serde(serialize_with = "serialize_sorted_map")]
    pub scopes: HashMap<String, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refresh_url: Option<String>,
}

impl ClientCredentialsOAuthFlow {
    /// The client credentials flow.
    pub fn new(token_url: impl Into<String>, scopes: HashMap<String, String>) -> Self {
        ClientCredentialsOAuthFlow {
            token_url: token_url.into(),
            scopes,
            refresh_url: None,
        }
    }

    /// Sets [`refresh_url`](Self::refresh_url).
    pub fn with_refresh_url(mut self, refresh_url: impl Into<String>) -> Self {
        self.refresh_url = Some(refresh_url.into());
        self
    }
}

#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "fuzzing", derive(arbitrary::Arbitrary))]
#[serde(rename_all = "camelCase")]
pub struct DeviceCodeOAuthFlow {
    pub device_authorization_url: String,
    pub token_url: String,
    #[serde(serialize_with = "serialize_sorted_map")]
    pub scopes: HashMap<String, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refresh_url: Option<String>,
}

impl DeviceCodeOAuthFlow {
    /// The device code flow.
    pub fn new(
        device_authorization_url: impl Into<String>,
        token_url: impl Into<String>,
        scopes: HashMap<String, String>,
    ) -> Self {
        DeviceCodeOAuthFlow {
            device_authorization_url: device_authorization_url.into(),
            token_url: token_url.into(),
            scopes,
            refresh_url: None,
        }
    }

    /// Sets [`refresh_url`](Self::refresh_url).
    pub fn with_refresh_url(mut self, refresh_url: impl Into<String>) -> Self {
        self.refresh_url = Some(refresh_url.into());
        self
    }
}

#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "fuzzing", derive(arbitrary::Arbitrary))]
#[serde(rename_all = "camelCase")]
pub struct ImplicitOAuthFlow {
    pub authorization_url: String,
    #[serde(serialize_with = "serialize_sorted_map")]
    pub scopes: HashMap<String, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refresh_url: Option<String>,
}

impl ImplicitOAuthFlow {
    /// The implicit flow.
    pub fn new(authorization_url: impl Into<String>, scopes: HashMap<String, String>) -> Self {
        ImplicitOAuthFlow {
            authorization_url: authorization_url.into(),
            scopes,
            refresh_url: None,
        }
    }

    /// Sets [`refresh_url`](Self::refresh_url).
    pub fn with_refresh_url(mut self, refresh_url: impl Into<String>) -> Self {
        self.refresh_url = Some(refresh_url.into());
        self
    }
}

#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "fuzzing", derive(arbitrary::Arbitrary))]
#[serde(rename_all = "camelCase")]
pub struct PasswordOAuthFlow {
    pub token_url: String,
    #[serde(serialize_with = "serialize_sorted_map")]
    pub scopes: HashMap<String, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refresh_url: Option<String>,
}

impl PasswordOAuthFlow {
    /// The resource owner password flow.
    pub fn new(token_url: impl Into<String>, scopes: HashMap<String, String>) -> Self {
        PasswordOAuthFlow {
            token_url: token_url.into(),
            scopes,
            refresh_url: None,
        }
    }

    /// Sets [`refresh_url`](Self::refresh_url).
    pub fn with_refresh_url(mut self, refresh_url: impl Into<String>) -> Self {
        self.refresh_url = Some(refresh_url.into());
        self
    }
}

// ---------------------------------------------------------------------------
// Security requirement
// ---------------------------------------------------------------------------

/// A security requirement: map of scheme name → required scopes.
pub type SecurityRequirement = HashMap<String, Vec<String>>;

// ---------------------------------------------------------------------------
// AgentCardSignature
// ---------------------------------------------------------------------------

/// JWS signature for an AgentCard (RFC 7515).
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "fuzzing", derive(arbitrary::Arbitrary))]
#[serde(rename_all = "camelCase")]
pub struct AgentCardSignature {
    pub protected: String,
    pub signature: String,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        serialize_with = "serialize_optional_sorted_map"
    )]
    #[cfg_attr(feature = "fuzzing", arbitrary(default))]
    pub header: Option<HashMap<String, Value>>,
}

impl AgentCardSignature {
    /// A JWS signature: the protected header and the signature, both base64url.
    pub fn new(protected: impl Into<String>, signature: impl Into<String>) -> Self {
        AgentCardSignature {
            protected: protected.into(),
            signature: signature.into(),
            header: None,
        }
    }

    /// Sets [`header`](Self::header).
    pub fn with_header(mut self, header: HashMap<String, Value>) -> Self {
        self.header = Some(header);
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_agent_card_serde() {
        let card = AgentCard {
            name: "Test Agent".to_string(),
            description: "A test agent".to_string(),
            version: "1.0.0".to_string(),
            supported_interfaces: vec![AgentInterface::new("http://localhost:3000", "JSONRPC")],
            capabilities: AgentCapabilities {
                streaming: Some(true),
                push_notifications: Some(false),
                extensions: None,
                extended_agent_card: None,
                user_artifacts: None,
            },
            default_input_modes: vec!["text/plain".to_string()],
            default_output_modes: vec!["text/plain".to_string()],
            skills: vec![AgentSkill {
                id: "echo".to_string(),
                name: "Echo".to_string(),
                description: "Echoes input".to_string(),
                tags: vec!["test".to_string()],
                examples: Some(vec!["hello".to_string()]),
                input_modes: None,
                output_modes: None,
                security_requirements: None,
            }],
            provider: Some(AgentProvider {
                organization: "Test Corp".to_string(),
                url: "https://test.com".to_string(),
            }),
            documentation_url: None,
            icon_url: None,
            security_schemes: None,
            security_requirements: None,
            signatures: None,
        };

        let json = serde_json::to_string(&card).unwrap();
        let back: AgentCard = serde_json::from_str(&json).unwrap();
        assert_eq!(card, back);
    }

    #[test]
    fn test_agent_interface_new() {
        let iface = AgentInterface::new("http://localhost:3000", "JSONRPC");
        assert_eq!(iface.url, "http://localhost:3000");
        assert_eq!(iface.protocol_binding, "JSONRPC");
        assert!(!iface.protocol_version.is_empty());
    }

    #[test]
    fn test_agent_interface_new_normalizes_grpc_http_scheme() {
        let iface = AgentInterface::new("http://localhost:50051", TRANSPORT_PROTOCOL_GRPC);
        assert_eq!(iface.url, "localhost:50051");
        assert_eq!(iface.protocol_binding, TRANSPORT_PROTOCOL_GRPC);
    }

    #[test]
    fn test_agent_interface_new_preserves_grpc_https_scheme() {
        let iface = AgentInterface::new("https://localhost:50051", TRANSPORT_PROTOCOL_GRPC);
        assert_eq!(iface.url, "https://localhost:50051");
        assert_eq!(iface.protocol_binding, TRANSPORT_PROTOCOL_GRPC);
    }

    #[test]
    fn test_agent_interface_serde_normalizes_grpc_http_scheme() {
        let iface = AgentInterface {
            url: "http://localhost:50051".to_string(),
            protocol_binding: TRANSPORT_PROTOCOL_GRPC.to_string(),
            protocol_version: crate::VERSION.to_string(),
            tenant: Some("tenant-a".to_string()),
        };

        let json = serde_json::to_string(&iface).unwrap();
        assert!(json.contains("\"url\":\"localhost:50051\""));

        let back: AgentInterface = serde_json::from_str(&json).unwrap();
        assert_eq!(back.url, "localhost:50051");
        assert_eq!(back.protocol_binding, TRANSPORT_PROTOCOL_GRPC);
        assert_eq!(back.tenant.as_deref(), Some("tenant-a"));
    }

    // `agent_card_roundtrip`'s fuzz oracle assumes any arbitrary-generated
    // AgentCard is serde-round-trip-identical; a derived Arbitrary broke that
    // for exactly the state above (grpc binding + un-normalized http:// url),
    // since it fills fields independently of `new()`. Hitting that exact
    // combination by chance is astronomically unlikely (protocol_binding has
    // to land on the literal string "grpc"), so this drives `arbitrary`
    // directly with a byte sequence hand-derived from arbitrary 1.4's own
    // length-then-content encoding (see arbitrary_byte_size/arbitrary_str in
    // its `Unstructured`) to force exactly that combination, rather than
    // relying on a fixed seed or many random ones to stumble onto it.
    #[cfg(feature = "fuzzing")]
    #[test]
    fn test_agent_interface_arbitrary_never_produces_unnormalized_grpc_url() {
        use arbitrary::{Arbitrary, Unstructured};

        #[rustfmt::skip]
        let bytes: [u8; 14] = [
            b'h', b't', b't', b'p', b':', b'/', b'/', b'x', // url content: "http://x"
            b'g', b'r', b'p', b'c',                          // protocol_binding: "grpc"
            4, 8, // trailing length bytes, consumed back-to-front: proto=4, url=8
        ];
        let mut u = Unstructured::new(&bytes);
        let iface = AgentInterface::arbitrary(&mut u).unwrap();
        assert!(
            iface
                .protocol_binding
                .eq_ignore_ascii_case(TRANSPORT_PROTOCOL_GRPC)
        );
        assert_eq!(
            iface.url, "x",
            "arbitrary() must normalize the seed's http:// prefix away, same as new() would"
        );

        let json = serde_json::to_string(&iface).unwrap();
        let back: AgentInterface = serde_json::from_str(&json).unwrap();
        assert_eq!(iface, back, "did not round-trip: {json}");
    }

    #[test]
    fn test_agent_card_deserialize_null_skills_as_default() {
        let json = serde_json::json!({
            "name": "Test Agent",
            "description": "A test agent",
            "version": "1.0.0",
            "supportedInterfaces": [
                {
                    "url": "http://localhost:3000",
                    "protocolBinding": "JSONRPC",
                    "protocolVersion": crate::VERSION
                }
            ],
            "capabilities": {},
            "defaultInputModes": ["text/plain"],
            "defaultOutputModes": ["text/plain"],
            "skills": null
        });

        let card: AgentCard = serde_json::from_value(json).unwrap();
        assert!(card.skills.is_empty());
    }

    /// #275 (SHOULD-level): `description`, `defaultInputModes` and
    /// `defaultOutputModes` should default when absent rather than failing
    /// deserialization outright.
    #[test]
    fn test_agent_card_deserialize_defaults_optional_fields() {
        let json = serde_json::json!({
            "name": "Test Agent",
            "version": "1.0.0",
            "supportedInterfaces": [
                {
                    "url": "http://localhost:3000",
                    "protocolBinding": "JSONRPC",
                    "protocolVersion": crate::VERSION
                }
            ],
            "capabilities": {},
            "skills": []
        });

        let card: AgentCard = serde_json::from_value(json).unwrap();
        assert_eq!(card.description, "");
        assert!(card.default_input_modes.is_empty());
        assert!(card.default_output_modes.is_empty());
    }

    #[test]
    fn test_security_scheme_deserialize_unknown_variant_errors() {
        let err = serde_json::from_value::<SecurityScheme>(serde_json::json!({
            "unknown": {"value": true}
        }))
        .unwrap_err();

        assert!(err.to_string().contains("unknown security scheme variant"));
    }

    #[test]
    fn test_oauth_flows_deserialize_unknown_variant_errors() {
        let err = serde_json::from_value::<OAuthFlows>(serde_json::json!({
            "unknown": {"tokenUrl": "https://example.com/token"}
        }))
        .unwrap_err();

        assert!(err.to_string().contains("unknown OAuth flow variant"));
    }

    #[test]
    fn test_security_scheme_apikey_serde() {
        let ss = SecurityScheme::ApiKey(ApiKeySecurityScheme {
            location: "header".to_string(),
            name: "X-API-Key".to_string(),
            description: None,
        });
        let json = serde_json::to_string(&ss).unwrap();
        assert!(json.contains("apiKeySecurityScheme"));
        let back: SecurityScheme = serde_json::from_str(&json).unwrap();
        assert_eq!(ss, back);
    }

    #[test]
    fn test_security_scheme_httpauth_serde() {
        let ss = SecurityScheme::HttpAuth(HttpAuthSecurityScheme {
            scheme: "Bearer".to_string(),
            description: None,
            bearer_format: Some("JWT".to_string()),
        });
        let json = serde_json::to_string(&ss).unwrap();
        assert!(json.contains("httpAuthSecurityScheme"));
        let back: SecurityScheme = serde_json::from_str(&json).unwrap();
        assert_eq!(ss, back);
    }

    #[test]
    fn test_security_scheme_oauth2_serde() {
        let ss = SecurityScheme::OAuth2(OAuth2SecurityScheme {
            flows: OAuthFlows::ClientCredentials(ClientCredentialsOAuthFlow {
                token_url: "https://auth.example.com/token".to_string(),
                scopes: [("read".to_string(), "Read access".to_string())]
                    .into_iter()
                    .collect(),
                refresh_url: None,
            }),
            description: None,
            oauth2_metadata_url: None,
        });
        let json = serde_json::to_string(&ss).unwrap();
        let back: SecurityScheme = serde_json::from_str(&json).unwrap();
        assert_eq!(ss, back);
    }

    #[test]
    fn test_security_scheme_openidconnect_serde() {
        let ss = SecurityScheme::OpenIdConnect(OpenIdConnectSecurityScheme {
            open_id_connect_url: "https://example.com/.well-known/openid-configuration".to_string(),
            description: None,
        });
        let json = serde_json::to_string(&ss).unwrap();
        let back: SecurityScheme = serde_json::from_str(&json).unwrap();
        assert_eq!(ss, back);
    }

    #[test]
    fn test_security_scheme_mtls_serde() {
        let ss = SecurityScheme::MutualTls(MutualTlsSecurityScheme {
            description: Some("mTLS auth".to_string()),
        });
        let json = serde_json::to_string(&ss).unwrap();
        let back: SecurityScheme = serde_json::from_str(&json).unwrap();
        assert_eq!(ss, back);
    }

    #[test]
    fn test_oauth_flows_all_variants() {
        let flows = [
            OAuthFlows::AuthorizationCode(AuthorizationCodeOAuthFlow {
                authorization_url: "https://auth.example.com/authorize".to_string(),
                token_url: "https://auth.example.com/token".to_string(),
                scopes: HashMap::new(),
                refresh_url: None,
                pkce_required: Some(true),
            }),
            OAuthFlows::DeviceCode(DeviceCodeOAuthFlow {
                device_authorization_url: "https://auth.example.com/device".to_string(),
                token_url: "https://auth.example.com/token".to_string(),
                scopes: HashMap::new(),
                refresh_url: None,
            }),
            OAuthFlows::Implicit(ImplicitOAuthFlow {
                authorization_url: "https://auth.example.com/authorize".to_string(),
                scopes: HashMap::new(),
                refresh_url: None,
            }),
            OAuthFlows::Password(PasswordOAuthFlow {
                token_url: "https://auth.example.com/token".to_string(),
                scopes: HashMap::new(),
                refresh_url: None,
            }),
        ];
        for flow in flows {
            let json = serde_json::to_string(&flow).unwrap();
            let back: OAuthFlows = serde_json::from_str(&json).unwrap();
            assert_eq!(flow, back);
        }
    }

    #[test]
    fn test_security_scheme_optional_setters() {
        let oidc = OpenIdConnectSecurityScheme::new("https://auth.example.com/.well-known")
            .with_description("sign in");
        assert_eq!(oidc.description.as_deref(), Some("sign in"));

        let token = "https://auth.example.com/token";
        let refresh = "https://auth.example.com/refresh";
        let refresh_urls = [
            ClientCredentialsOAuthFlow::new(token, HashMap::new())
                .with_refresh_url(refresh)
                .refresh_url,
            DeviceCodeOAuthFlow::new("https://auth.example.com/device", token, HashMap::new())
                .with_refresh_url(refresh)
                .refresh_url,
            ImplicitOAuthFlow::new("https://auth.example.com/authorize", HashMap::new())
                .with_refresh_url(refresh)
                .refresh_url,
            PasswordOAuthFlow::new(token, HashMap::new())
                .with_refresh_url(refresh)
                .refresh_url,
        ];
        for url in refresh_urls {
            assert_eq!(url.as_deref(), Some(refresh));
        }
    }

    #[test]
    fn test_agent_capabilities_default() {
        let caps = AgentCapabilities::default();
        assert_eq!(caps.streaming, None);
        assert_eq!(caps.push_notifications, None);
        assert_eq!(caps.extensions, None);
        assert_eq!(caps.extended_agent_card, None);
    }

    #[test]
    fn test_agent_card_with_security_schemes() {
        let mut schemes = HashMap::new();
        schemes.insert(
            "bearer".to_string(),
            SecurityScheme::HttpAuth(HttpAuthSecurityScheme {
                scheme: "Bearer".to_string(),
                description: None,
                bearer_format: None,
            }),
        );
        let card = AgentCard {
            name: "Secure Agent".to_string(),
            description: "Agent with auth".to_string(),
            version: "1.0.0".to_string(),
            supported_interfaces: vec![],
            capabilities: AgentCapabilities::default(),
            default_input_modes: vec![],
            default_output_modes: vec![],
            skills: vec![],
            provider: None,
            documentation_url: None,
            icon_url: None,
            security_schemes: Some(schemes),
            security_requirements: Some(vec![
                [("bearer".to_string(), vec![])].into_iter().collect(),
            ]),
            signatures: None,
        };
        let value = serde_json::to_value(&card).unwrap();
        assert_eq!(
            value["securityRequirements"],
            // An empty scope list is omitted, matching ProtoJSON.
            serde_json::json!([{"schemes": {"bearer": {}}}])
        );
        let back: AgentCard = serde_json::from_value(value).unwrap();
        assert_eq!(card, back);
    }

    #[test]
    fn test_agent_skill_serializes_security_requirements() {
        let skill = AgentSkill {
            id: "secure-skill".to_string(),
            name: "Secure skill".to_string(),
            description: "Requires bearer authorization".to_string(),
            tags: vec![],
            examples: None,
            input_modes: None,
            output_modes: None,
            security_requirements: Some(vec![
                [("bearer".to_string(), vec!["read".to_string()])]
                    .into_iter()
                    .collect(),
            ]),
        };

        let value = serde_json::to_value(&skill).unwrap();
        assert_eq!(
            value["securityRequirements"],
            serde_json::json!([{"schemes": {"bearer": {"list": ["read"]}}}])
        );
        let back: AgentSkill = serde_json::from_value(value).unwrap();
        assert_eq!(skill, back);
    }

    /// A minimal card carrying the given security requirements, for the
    /// serialization tests below.
    fn card_with_requirements(requirements: Vec<SecurityRequirement>) -> AgentCard {
        AgentCard {
            name: "Secure Agent".to_string(),
            description: String::new(),
            version: "1.0.0".to_string(),
            supported_interfaces: vec![],
            capabilities: AgentCapabilities::default(),
            default_input_modes: vec![],
            default_output_modes: vec![],
            skills: vec![],
            provider: None,
            documentation_url: None,
            icon_url: None,
            security_schemes: None,
            security_requirements: Some(requirements),
            signatures: None,
        }
    }

    #[test]
    fn security_requirements_serialize_in_stable_sorted_order() {
        // A requirement with several schemes used to serialize in HashMap iteration
        // order, so the same card produced different bytes from run to run: 56
        // distinct strings over 60 clones of a six-scheme requirement (#361).
        let names = ["zeta", "alpha", "mike", "bravo", "yankee", "charlie"];
        let requirement: SecurityRequirement = names
            .iter()
            .map(|scheme| (scheme.to_string(), vec!["scope".to_string()]))
            .collect();
        let card = card_with_requirements(vec![requirement]);

        // The exact string, so the assertion checks order and framing together.
        assert_eq!(
            serde_json::to_string(&card).unwrap(),
            concat!(
                r#"{"name":"Secure Agent","description":"","version":"1.0.0","supportedInterfaces":[],"#,
                r#""capabilities":{},"defaultInputModes":[],"defaultOutputModes":[],"skills":[],"#,
                r#""securityRequirements":[{"schemes":{"alpha":{"list":["scope"]},"#,
                r#""bravo":{"list":["scope"]},"charlie":{"list":["scope"]},"mike":{"list":["scope"]},"#,
                r#""yankee":{"list":["scope"]},"zeta":{"list":["scope"]}}}]}"#
            )
        );
    }

    #[test]
    fn empty_scope_list_is_omitted_like_protojson() {
        let card =
            card_with_requirements(vec![[("bearer".to_string(), vec![])].into_iter().collect()]);
        let value = serde_json::to_value(&card).unwrap();
        assert_eq!(
            value["securityRequirements"],
            serde_json::json!([{"schemes": {"bearer": {}}}])
        );
    }

    #[test]
    fn scheme_literally_named_schemes_round_trips() {
        let card = card_with_requirements(vec![
            [("schemes".to_string(), vec!["read".to_string()])]
                .into_iter()
                .collect(),
        ]);
        let value = serde_json::to_value(&card).unwrap();
        assert_eq!(
            value["securityRequirements"],
            serde_json::json!([{"schemes": {"schemes": {"list": ["read"]}}}])
        );
        let back: AgentCard = serde_json::from_value(value).unwrap();
        assert_eq!(card, back);
    }

    #[test]
    fn empty_security_requirements_round_trip() {
        // Both the bare-object and the wrapped form mean "no scheme required".
        for requirement in [serde_json::json!({}), serde_json::json!({"schemes": {}})] {
            let card: AgentCard = serde_json::from_value(serde_json::json!({
                "name": "Secure Agent",
                "version": "1.0.0",
                "supportedInterfaces": [],
                "capabilities": {},
                "securityRequirements": [requirement.clone()],
            }))
            .unwrap_or_else(|e| panic!("{requirement} did not parse: {e}"));

            let requirements = card.security_requirements.clone().unwrap();
            assert_eq!(requirements.len(), 1);
            assert!(requirements[0].is_empty(), "{requirement} was not empty");

            let value = serde_json::to_value(&card).unwrap();
            assert_eq!(
                value["securityRequirements"],
                serde_json::json!([{"schemes": {}}]),
                "{requirement} did not round-trip"
            );
        }
    }

    #[test]
    fn legacy_flat_security_requirements_still_parse() {
        // Pre-1.0 cards carried the schemes at the top level of the requirement.
        let card: AgentCard = serde_json::from_value(serde_json::json!({
            "name": "Secure Agent",
            "version": "1.0.0",
            "supportedInterfaces": [],
            "capabilities": {},
            "securityRequirements": [{"bearer": ["read"]}],
        }))
        .unwrap();

        let requirements = card.security_requirements.unwrap();
        assert_eq!(requirements.len(), 1);
        assert_eq!(
            requirements[0].get("bearer"),
            Some(&vec!["read".to_string()])
        );
    }

    #[test]
    fn test_agent_card_deserializes_null_skills_as_empty() {
        let card: AgentCard = serde_json::from_str(
            r#"{
                "name": "Test Agent",
                "description": "A test agent",
                "version": "1.0.0",
                "supportedInterfaces": [
                    {
                        "url": "http://localhost:3000",
                        "protocolBinding": "JSONRPC",
                        "protocolVersion": "1.0"
                    }
                ],
                "capabilities": {
                    "streaming": true
                },
                "defaultInputModes": ["text/plain"],
                "defaultOutputModes": ["text/plain"],
                "skills": null
            }"#,
        )
        .unwrap();

        assert!(card.skills.is_empty());
    }

    #[test]
    fn test_agent_card_deserializes_missing_skills_as_empty() {
        let card: AgentCard = serde_json::from_str(
            r#"{
                "name": "Test Agent",
                "description": "A test agent",
                "version": "1.0.0",
                "supportedInterfaces": [
                    {
                        "url": "http://localhost:3000",
                        "protocolBinding": "JSONRPC",
                        "protocolVersion": "1.0"
                    }
                ],
                "capabilities": {
                    "streaming": true
                },
                "defaultInputModes": ["text/plain"],
                "defaultOutputModes": ["text/plain"]
            }"#,
        )
        .unwrap();

        assert!(card.skills.is_empty());
    }

    #[test]
    fn test_agent_card_deserializes_wrapped_security_requirements() {
        let card: AgentCard = serde_json::from_str(
            r#"{
                "name": "Spec Agent",
                "description": "A test agent",
                "version": "1.0.0",
                "supportedInterfaces": [
                    {
                        "url": "https://example.com/spec",
                        "protocolBinding": "JSONRPC",
                        "protocolVersion": "1.0"
                    }
                ],
                "capabilities": {
                    "streaming": true
                },
                "defaultInputModes": ["text/plain"],
                "defaultOutputModes": ["text/plain"],
                "skills": [],
                "securityRequirements": [
                    {
                        "schemes": {
                            "bearer_token": {
                                "list": []
                            }
                        }
                    }
                ]
            }"#,
        )
        .unwrap();

        let requirements = card.security_requirements.unwrap();
        assert_eq!(requirements.len(), 1);
        assert_eq!(requirements[0].get("bearer_token"), Some(&Vec::new()));
    }

    #[test]
    fn test_agent_card_deserializes_omitted_empty_security_scope_list() {
        let card: AgentCard = serde_json::from_str(
            r#"{
                "name": "Spec Agent",
                "description": "A test agent",
                "version": "1.0.0",
                "supportedInterfaces": [
                    {
                        "url": "https://example.com/spec",
                        "protocolBinding": "JSONRPC",
                        "protocolVersion": "1.0"
                    }
                ],
                "capabilities": {
                    "streaming": true
                },
                "defaultInputModes": ["text/plain"],
                "defaultOutputModes": ["text/plain"],
                "skills": [],
                "securityRequirements": [
                    {
                        "schemes": {
                            "bearerAuth": {}
                        }
                    }
                ]
            }"#,
        )
        .unwrap();

        let requirements = card.security_requirements.unwrap();
        assert_eq!(requirements.len(), 1);
        assert_eq!(requirements[0].get("bearerAuth"), Some(&Vec::new()));
    }

    #[test]
    fn test_agent_card_rejects_security_scope_wrapper_without_list() {
        let err = serde_json::from_str::<AgentCard>(
            r#"{
                "name": "Spec Agent",
                "description": "A test agent",
                "version": "1.0.0",
                "supportedInterfaces": [
                    {
                        "url": "https://example.com/spec",
                        "protocolBinding": "JSONRPC",
                        "protocolVersion": "1.0"
                    }
                ],
                "capabilities": {},
                "defaultInputModes": ["text/plain"],
                "defaultOutputModes": ["text/plain"],
                "skills": [],
                "securityRequirements": [
                    {
                        "schemes": {
                            "bearerAuth": { "scopes": ["read"] }
                        }
                    }
                ]
            }"#,
        )
        .unwrap_err();

        assert!(
            err.to_string()
                .contains("invalid wrapped security scopes for bearerAuth"),
            "{err}"
        );
    }

    /// A card populated with every map the card graph serializes, so a
    /// determinism test can see all of them.
    fn card_with_every_map() -> AgentCard {
        let mut schemes = HashMap::new();
        for name in ["zeta", "alpha", "mike", "bravo", "yankee", "charlie"] {
            schemes.insert(
                name.to_string(),
                SecurityScheme::HttpAuth(HttpAuthSecurityScheme {
                    scheme: format!("{name}-scheme"),
                    description: None,
                    bearer_format: None,
                }),
            );
        }
        let mut scopes = HashMap::new();
        for name in ["omega", "beta", "delta"] {
            scopes.insert(name.to_string(), format!("{name} scope"));
        }
        schemes.insert(
            "oauth".to_string(),
            SecurityScheme::OAuth2(OAuth2SecurityScheme {
                flows: OAuthFlows::AuthorizationCode(AuthorizationCodeOAuthFlow {
                    authorization_url: "https://example.com/authorize".to_string(),
                    token_url: "https://example.com/token".to_string(),
                    scopes,
                    refresh_url: None,
                    pkce_required: None,
                }),
                description: None,
                oauth2_metadata_url: None,
            }),
        );

        let mut params = HashMap::new();
        for name in ["zeta", "alpha", "mike", "bravo"] {
            params.insert(name.to_string(), Value::String(format!("{name}-param")));
        }

        let mut header = HashMap::new();
        for name in ["zeta", "alpha"] {
            header.insert(name.to_string(), Value::String(format!("{name}-header")));
        }

        AgentCard {
            name: "Secure Agent".to_string(),
            description: String::new(),
            version: "1.0.0".to_string(),
            supported_interfaces: vec![],
            capabilities: AgentCapabilities {
                extensions: Some(vec![AgentExtension {
                    uri: "https://example.com/ext".to_string(),
                    description: None,
                    required: Some(false),
                    params: Some(params),
                }]),
                ..AgentCapabilities::default()
            },
            default_input_modes: vec![],
            default_output_modes: vec![],
            skills: vec![],
            provider: None,
            documentation_url: None,
            icon_url: None,
            security_schemes: Some(schemes),
            security_requirements: Some(vec![
                [
                    ("zeta".to_string(), vec!["write".to_string()]),
                    ("alpha".to_string(), vec!["read".to_string()]),
                ]
                .into_iter()
                .collect(),
            ]),
            signatures: Some(vec![AgentCardSignature {
                protected: "protected-header".to_string(),
                signature: "c2ln".to_string(),
                header: Some(header),
            }]),
        }
    }

    #[test]
    fn agent_card_serializes_byte_identically_on_every_run() {
        // #361 acceptance: a card serializes identically on every run. Rebuilding
        // this card 60 times used to yield 60 distinct strings, because every map
        // in the card graph iterated in HashMap order: securitySchemes alone was
        // 60 distinct, extension params 22, and the signature header 2. The
        // requirement's own schemes were fixed first and stayed at 1.
        const EXPECTED: &str = concat!(
            r#"{"name":"Secure Agent","description":"","version":"1.0.0","supportedInterfaces":[],"#,
            r#""capabilities":{"extensions":[{"uri":"https://example.com/ext","required":false,"#,
            r#""params":{"alpha":"alpha-param","bravo":"bravo-param","mike":"mike-param","zeta":"zeta-param"}}]},"#,
            r#""defaultInputModes":[],"defaultOutputModes":[],"skills":[],"securitySchemes":{"#,
            r#""alpha":{"httpAuthSecurityScheme":{"scheme":"alpha-scheme"}},"#,
            r#""bravo":{"httpAuthSecurityScheme":{"scheme":"bravo-scheme"}},"#,
            r#""charlie":{"httpAuthSecurityScheme":{"scheme":"charlie-scheme"}},"#,
            r#""mike":{"httpAuthSecurityScheme":{"scheme":"mike-scheme"}},"#,
            r#""oauth":{"oauth2SecurityScheme":{"flows":{"authorizationCode":{"#,
            r#""authorizationUrl":"https://example.com/authorize","tokenUrl":"https://example.com/token","#,
            r#""scopes":{"beta":"beta scope","delta":"delta scope","omega":"omega scope"}}}}},"#,
            r#""yankee":{"httpAuthSecurityScheme":{"scheme":"yankee-scheme"}},"#,
            r#""zeta":{"httpAuthSecurityScheme":{"scheme":"zeta-scheme"}}},"#,
            r#""securityRequirements":[{"schemes":{"alpha":{"list":["read"]},"zeta":{"list":["write"]}}}],"#,
            r#""signatures":[{"protected":"protected-header","signature":"c2ln","#,
            r#""header":{"alpha":"alpha-header","zeta":"zeta-header"}}]}"#
        );

        for run in 0..60 {
            assert_eq!(
                serde_json::to_string(&card_with_every_map()).unwrap(),
                EXPECTED,
                "serialization differed on run {run}"
            );
        }
    }
}
