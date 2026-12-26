//! Only non-secret configuration projections leave the composition boundary.
use super::{ProviderConfigV1, ProviderCredential, ValidatedProviderConfig};
use crate::adapters::responses::WireApi;
use crate::domain::capabilities::Channel;

impl ValidatedProviderConfig {
    pub(crate) fn channels(&self) -> Vec<Channel> {
        self.0.channels()
    }
}

impl ProviderConfigV1 {
    pub(super) fn channels(&self) -> Vec<Channel> {
        self.providers.keys().map(|id| self.channel(id)).collect()
    }

    pub(super) fn channel(&self, id: &str) -> Channel {
        let provider = self.provider(id);
        let protocol = match provider.wire_api {
            WireApi::Responses => "responses",
            WireApi::ChatCompletions => "chat_completions",
        };
        // Length framing keeps the endpoint, protocol and credential scope distinct.
        // A configuration path is not an identity (the Web stages temporary copies).
        let mut identity = blake3::Hasher::new_derive_key("echidna.channel.v1");
        let mut part = |value: &[u8]| {
            identity.update(&(value.len() as u64).to_le_bytes());
            identity.update(value);
        };
        part(id.as_bytes());
        part(provider.base_url.trim_end_matches('/').as_bytes());
        part(protocol.as_bytes());
        match provider.credential() {
            ProviderCredential::Inline(key) => {
                part(b"inline");
                part(key.as_bytes());
            }
            ProviderCredential::Reference(reference) => {
                part(b"reference");
                part(reference.as_bytes());
            }
            ProviderCredential::CodexSubscription(s) => {
                part(b"codex");
                part(s.account.as_bytes());
                part(s.auth_store.as_os_str().as_encoded_bytes());
            }
            ProviderCredential::ChatGptSubscription(s) => {
                part(b"subscription");
                part(s.account.as_bytes());
                part(s.auth_store.as_os_str().as_encoded_bytes());
            }
        }
        let capabilities = self.capabilities(provider);
        let mapping = &self.capability_mappings[&provider.capability_mapping];
        let mut configured = serde_json::json!(capabilities);
        for (field, enabled) in [
            ("hosted_image_generation", mapping.hosted_image_generation),
            ("image_generation", mapping.image_generation),
            ("image_edit", mapping.image_edit),
            ("speech_generation", mapping.speech_generation),
            ("audio_transcription", mapping.audio_transcription),
        ] {
            configured[field] = enabled.into();
        }
        Channel {
            id: identity.finalize().to_hex()[..32].to_owned(),
            alias: provider.model.clone(),
            provider: id.to_owned(),
            protocol,
            config_id: blake3::hash(configured.to_string().as_bytes()).to_hex()[..32].to_owned(),
            mapping: provider.capability_mapping.clone(),
            configured,
        }
    }
}
