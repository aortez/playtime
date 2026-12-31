use playtime_core::Sha256Digest;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::{Failure, FailureKind, Result, Settings};

pub(crate) fn digest(value: &[u8]) -> Sha256Digest {
    Sha256Digest::new(
        Sha256::digest(value)
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect::<String>(),
    )
    .unwrap()
}

/// Verified by the host owner before lending its endpoint. HTTP metadata cannot
/// establish weights, engine executable or launch-environment byte identity.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct HostIdentity {
    pub backend: String,
    pub quantization: String,
    pub engine_sha256: Sha256Digest,
    pub artifacts_manifest_sha256: Sha256Digest,
    pub launch_configuration_sha256: Sha256Digest,
    /// Digest of the Python Responses module that Strata and Basalt serve from.
    /// llama-server has none; its API is part of the engine.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub responses_source_sha256: Option<Sha256Digest>,
    /// Digest of the manifest of every file in the Strata server release the API
    /// server runs from. Locks made before the verifier checked the release omit
    /// it, so their bytes are unchanged.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub server_release_manifest_sha256: Option<Sha256Digest>,
    /// The llama.cpp commit that a llama-server engine was built from.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_commit: Option<String>,
    /// Digest of a llama-server engine's build record: its source commit, build
    /// options, toolchain, linked system libraries and binary digest.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub build_manifest_sha256: Option<Sha256Digest>,
}

/// Each reviewed Strata server release, by the engine version its server reports,
/// its `serve/responses.py` digest, and the digest of its complete file manifest.
const STRATA_RELEASES: [(&str, &str, &str); 5] = [
    (
        "0.1.57",
        "aba98b4aba933fe55cf699985add2e1014a66dacb55ed768ca9aa404c3fcb29b",
        "0e18282520906d8c01153ea0f6cf14fc2746847d06bf9ed5b96ae63f1a294797",
    ),
    (
        "0.1.58",
        "aba98b4aba933fe55cf699985add2e1014a66dacb55ed768ca9aa404c3fcb29b",
        "f49826e2c75d33790f0bce86651e740c0b40fe34c9e63e31b1134155e79466b6",
    ),
    (
        "0.1.73",
        "581b23a8b0a51b4073414c7e520d350eccc30412dfdd17c961a70557d9fef258",
        "a293c5e6ee062bad323ac9646a016fda57bc8d5a9c0a43f3ade30150b29b1277",
    ),
    (
        "0.1.73",
        "581b23a8b0a51b4073414c7e520d350eccc30412dfdd17c961a70557d9fef258",
        "6a0a0491f659ad4bb75a68cc692ae3b23af7f47bed95780f74f496cce9c26dd3",
    ),
    (
        "0.1.79",
        "581b23a8b0a51b4073414c7e520d350eccc30412dfdd17c961a70557d9fef258",
        "6a0a0491f659ad4bb75a68cc692ae3b23af7f47bed95780f74f496cce9c26dd3",
    ),
];

/// Each reviewed Basalt server release, by the engine version it reports,
/// its `bin/basalt` binary digest, and its `serve/api/responses.py` digest.
const BASALT_RELEASES: [(&str, &str, &str); 7] = [
    (
        "0.4.1",
        "5a15f95f8bf41fbd61c8e7299910d08049243eb32b26699b0b7a6f7976ad92e8",
        "c1ba29dd88ac98f052b34e75de46106737a559871c75eb565fb852930e7bcf23",
    ),
    (
        "0.7.3",
        "f68650d11dade472a1214d088317205b3f1526a61160388fab43bdf06055e5ce",
        "869bb3b514a2a61d8acc3555f3a6fb9d9ef3db5a41be0af4bdd6d94fbfad3a7d",
    ),
    (
        "0.8.0",
        "1fdb5f84289a67e703add4ab7c04630fc7b9697ef357ea162d9eea73a41d8e19",
        "bf417297616e98fc66aa33ef2bea5bc6140f82495daa0142d5f4871880c0288c",
    ),
    (
        "0.9.0",
        "6e9f3faa09e02a6a82585713fab0e3370f6ace1e75219c24dd49dfcf05dfecd2",
        "f63d3dabcbff6cec90c8c3a30a5fc3b21f9d60d2e9ae66217cf1fd83c2715cda",
    ),
    (
        "0.10.0",
        "9f9d68c2c240eda08e487700414e8cc1d847e246f4e3be6ff6a292a618785fc7",
        "394598e2fb639fb743fa86d9b2b456922ef7ecafa8959c23ee19a941fb78b43e",
    ),
    (
        "0.11.0",
        "a800521d84f2d1353120210d5892ebb39d31cfc3e5059e9d5976f3b122c44eb7",
        "5c4cd9f18328e0b78db172ff18bf5a952b4b734670e38f436ec7a22325c42e9a",
    ),
    (
        "0.12.0",
        "9bf8138d9216e973a76b739c3573ffb35cc3cf8d735a8dc83ed98833f53a20e5",
        "cb53cad95001e6a76f2ad123a972d40e8333dd21bc7b4b4b6e3b76698fd33931",
    ),
];

/// Each reviewed llama.cpp release, by its tag, the commit it names, and its reviewed backend.
const LLAMA_SERVER_RELEASES: [(&str, &str, &str); 4] = [
    ("v1.0.0", "b1b770d90d94cad9e9ea5b993bdbc383a522fb28", "cpu"),
    ("b13465", "42d85ab2dbb15e92b62028d8a2857da30c64ce54", "cuda"),
    ("b13598", "a1798caa4710c4e0a59bdad63f2e8aae69e1b65f", "cuda"),
    ("b13850", "75a8b7209d1adc93c2f358eb4cc312706d2b1116", "cuda"),
];

fn is_false(value: &bool) -> bool {
    !*value
}

/// Stable fields of the server's metadata, excluding activity and process age.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Identity {
    /// Omitted for historical Strata locks so their saved fingerprints stay stable.
    #[serde(default, skip_serializing_if = "Service::is_strata")]
    pub service: Service,
    #[serde(default = "one_slot", skip_serializing_if = "is_one_slot")]
    pub parallel: u64,
    pub model: String,
    pub engine: String,
    pub context_tokens: u64,
    pub model_path: String,
    pub template_sha256: Sha256Digest,
    pub defaults: Value,
    pub template_capabilities: Value,
    pub shared_settings: Value,
    /// llama-server's other stable /props fields and its model's /v1/models
    /// metadata. Strata and Basalt locks omit it, so their bytes are unchanged.
    #[serde(default, skip_serializing_if = "Value::is_null")]
    pub server: Value,
    /// Whether the locked server advertises vision/image input capability.
    /// Omitted when false so historical text-only lock fingerprints stay stable.
    #[serde(default, skip_serializing_if = "is_false")]
    pub vision: bool,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Service {
    #[default]
    Strata,
    Basalt,
    /// llama.cpp's llama-server, which serves Chat Completions.
    LlamaServer,
}
impl Service {
    fn is_strata(&self) -> bool {
        *self == Self::Strata
    }
}
fn one_slot() -> u64 {
    1
}
fn is_one_slot(value: &u64) -> bool {
    *value == 1
}

impl Identity {
    pub fn inspect(props: &Value, status: &Value, settings: &Value) -> Result<Self> {
        let error = || {
            Failure::new(
                FailureKind::Identity,
                "unsupported or unloaded Responses server metadata",
            )
        };
        let text = |v: &Value| {
            v.as_str()
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .ok_or_else(error)
        };
        let model = text(&status["model"])?;
        let engine = text(&status["engine"])?;
        let (service, build) = match status["service"].as_str() {
            Some("strata") => (Service::Strata, format!("Strata {engine}")),
            Some("basalt") => (Service::Basalt, format!("basalt {engine}")),
            _ => return Err(error()),
        };
        let parallel = status["concurrency"]["serving"]
            .as_u64()
            .ok_or_else(error)?;
        let context_tokens = status["context"]["native"]
            .as_u64()
            .filter(|n| *n > 0)
            .ok_or_else(error)?;
        if status["loaded"] != true
            || props["is_sleeping"] != false
            || props["model_alias"] != model
            || props["build_info"] != build
            || props["default_generation_settings"]["n_ctx"] != context_tokens
            || status["context"]["max_positions"] != context_tokens
            || props["total_slots"] != parallel
            || !(1..=4).contains(&parallel)
            || (service == Service::Strata && parallel != 1)
            || !status["dialects"]
                .as_array()
                .is_some_and(|a| a.contains(&json!("/v1/responses")))
        {
            return Err(error());
        }
        let defaults = props["default_generation_settings"]["params"].clone();
        if !defaults.is_object()
            || !props["chat_template_caps"].is_object()
            || (service == Service::Strata
                && (!settings["defaults"].is_object() || !settings["shared"].is_boolean()))
            || (service == Service::Basalt && !settings.is_null())
        {
            return Err(error());
        }
        Ok(Self {
            service,
            parallel,
            model,
            engine,
            context_tokens,
            model_path: text(&props["model_path"])?,
            template_sha256: digest(text(&props["chat_template"])?.as_bytes()),
            defaults,
            template_capabilities: props["chat_template_caps"].clone(),
            shared_settings: if service == Service::Basalt {
                Value::Null
            } else {
                json!({"shared":settings["shared"],"defaults":settings["defaults"]})
            },
            server: Value::Null,
            vision: props["modalities"]["vision"] == true,
        })
    }

    /// llama-server's identity from its /props, /slots and /v1/models. Only a
    /// loaded, awake, single-model server (text-only or vision-enabled, never
    /// audio) with read-only properties qualifies.
    pub fn inspect_llama(props: &Value, slots: &Value, models: &Value) -> Result<Self> {
        let error = || {
            Failure::new(
                FailureKind::Identity,
                "unsupported or unloaded llama-server metadata",
            )
        };
        let text = |v: &Value| {
            v.as_str()
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .ok_or_else(error)
        };
        let model = text(&props["model_alias"])?;
        let engine = text(&props["build_info"])?;
        let parallel = props["total_slots"].as_u64().ok_or_else(error)?;
        let context_tokens = props["default_generation_settings"]["n_ctx"]
            .as_u64()
            .filter(|n| *n > 0)
            .ok_or_else(error)?;
        let defaults = props["default_generation_settings"]["params"].clone();
        let listed = models["data"].as_array().ok_or_else(error)?;
        let modalities = props["modalities"].as_object().ok_or_else(error)?;
        let vision = match (
            modalities.get("vision").and_then(Value::as_bool),
            modalities.get("video").and_then(Value::as_bool),
            modalities.get("audio").and_then(Value::as_bool),
        ) {
            (Some(false), Some(false), Some(false)) => false,
            (Some(true), Some(_), Some(false)) => true,
            _ => return Err(error()),
        };
        if props["is_sleeping"] != false
            || parallel != 1
            || !defaults.is_object()
            || !props["chat_template_caps"].is_object()
            || props["endpoint_props"] != false
            || props["endpoint_slots"] != true
            || slots.as_array().is_none_or(|s| s.len() as u64 != parallel)
            || listed.len() != 1
            || listed[0]["id"] != model
            || !listed[0]["meta"].is_object()
            || listed[0]["meta"]["n_ctx"] != context_tokens
        {
            return Err(error());
        }
        let mut server = serde_json::Map::new();
        for key in [
            "model_ftype",
            "bos_token",
            "eos_token",
            "endpoint_metrics",
            "ui",
            "ui_settings",
            "cors_proxy_enabled",
        ] {
            server.insert(key.into(), props.get(key).ok_or_else(error)?.clone());
        }
        server.insert("model_meta".into(), listed[0]["meta"].clone());
        Ok(Self {
            service: Service::LlamaServer,
            parallel,
            model,
            engine,
            context_tokens,
            model_path: text(&props["model_path"])?,
            template_sha256: digest(text(&props["chat_template"])?.as_bytes()),
            defaults,
            template_capabilities: props["chat_template_caps"].clone(),
            shared_settings: Value::Null,
            server: Value::Object(server),
            vision,
        })
    }
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ModelLock {
    pub schema_version: u32,
    pub identity: Identity,
    pub host: HostIdentity,
    pub settings: Settings,
}
impl ModelLock {
    pub fn validate(&self) -> Result<()> {
        self.settings.validate()?;
        let llama = self.identity.service == Service::LlamaServer;
        let reviewed_runtime = match self.identity.service {
            Service::Strata => {
                self.schema_version == 1
                    && self.identity.parallel == 1
                    && self
                        .host
                        .responses_source_sha256
                        .as_ref()
                        .zip(self.host.server_release_manifest_sha256.as_ref())
                        .is_some_and(|(responses, release)| {
                            STRATA_RELEASES.contains(&(
                                self.identity.engine.as_str(),
                                responses.as_str(),
                                release.as_str(),
                            ))
                        })
            }
            Service::Basalt => {
                self.schema_version == 2
                    && (1..=4).contains(&self.identity.parallel)
                    && self.identity.shared_settings.is_null()
                    && self.host.backend == "cuda"
                    && self
                        .host
                        .responses_source_sha256
                        .as_ref()
                        .is_some_and(|responses| {
                            BASALT_RELEASES.contains(&(
                                self.identity.engine.as_str(),
                                self.host.engine_sha256.as_str(),
                                responses.as_str(),
                            ))
                        })
                    // Basalt's serving code is already in its artifact manifest.
                    && self.host.server_release_manifest_sha256.is_none()
            }
            // Each host builds its own engine, so its binary digest is the
            // lock's own. The release is pinned by its source commit, which
            // the server's build_info abbreviates.
            Service::LlamaServer => {
                self.schema_version == 3
                    && self.identity.parallel == 1
                    && self.identity.shared_settings.is_null()
                    && self.identity.server.is_object()
                    && matches!(self.host.backend.as_str(), "cpu" | "cuda")
                    && self.host.responses_source_sha256.is_none()
                    && self.host.server_release_manifest_sha256.is_none()
                    && self.host.build_manifest_sha256.is_some()
                    && self.host.source_commit.as_deref().is_some_and(|commit| {
                        LLAMA_SERVER_RELEASES
                            .iter()
                            .any(|(_, c, backend)| *c == commit && *backend == self.host.backend)
                            && self
                                .identity
                                .engine
                                .strip_prefix('b')
                                .and_then(|e| e.split_once('-'))
                                .is_some_and(|(build, short)| {
                                    !build.is_empty()
                                        && build.bytes().all(|b| b.is_ascii_digit())
                                        && (7..=9).contains(&short.len())
                                        && commit.starts_with(short)
                                })
                    })
                    && self
                        .settings
                        .llama_thinking_for(&self.identity.template_capabilities)
            }
        };
        let strata_backend = matches!(self.host.backend.as_str(), "cuda" | "hip")
            && self.host.source_commit.is_none()
            && self.host.build_manifest_sha256.is_none()
            && self.identity.server.is_null()
            && self.settings.responses_thinking();
        if !reviewed_runtime
            || (!llama && !strata_backend)
            || self.host.quantization.is_empty()
            || self.host.quantization.len() > 128
            || self.identity.model.is_empty()
            || self.identity.model.len() > 256
            || self.identity.model_path.is_empty()
            || self.identity.context_tokens == 0
        {
            return Err(Failure::new(
                FailureKind::Identity,
                "unsupported model lock or unreviewed Responses implementation",
            ));
        }
        Ok(())
    }

    pub fn fingerprint(&self) -> Result<Sha256Digest> {
        self.validate()?;
        Ok(digest(
            &serde_json::to_vec(self).map_err(|e| Failure::new(FailureKind::Identity, e))?,
        ))
    }

    /// The fingerprint of the same lock without its server release manifest,
    /// which sessions saved before the verifier checked the release are bound to.
    /// This lock requires everything that one did, so those sessions may resume
    /// under their saved binding.
    pub fn earlier_fingerprint(&self) -> Result<Option<Sha256Digest>> {
        self.validate()?;
        if self.host.server_release_manifest_sha256.is_none() {
            return Ok(None);
        }
        let mut earlier = self.clone();
        earlier.host.server_release_manifest_sha256 = None;
        Ok(Some(digest(
            &serde_json::to_vec(&earlier).map_err(|e| Failure::new(FailureKind::Identity, e))?,
        )))
    }
}
