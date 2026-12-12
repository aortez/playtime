#[path = "common/registered.rs"]
mod registered;
use playtime_protocol::api::{
    CONTINUOUS_COMPACTION_V1, HarnessId, HarnessView, MEMENTO_TURNS_V1, RecipeReasoning,
};
use playtime_runner::docker::*;
use serde_json::json;

fn smoke_recipe() -> Recipe {
    let scenario: playtime_engine::simulation::Scenario =
        serde_json::from_slice(LIVE_SCENARIO).unwrap();
    Recipe {
        id: "selected-smoke".into(),
        name: "Selected smoke".into(),
        prompt: scenario.prompt,
        protocol: scenario.protocol,
        inventory: scenario.inventory,
        parameters: scenario.parameters,
        workspace_entries: 512,
        model: Sampling {
            thinking: "high".into(),
            temperature: 0.8,
            top_p: 0.95,
            top_k: 40,
            repeat_penalty: 1.0,
        },
        seeds: Default::default(),
    }
}
fn definition() -> FrozenRecipe {
    let mut definition = FrozenRecipe::current(smoke_recipe()).unwrap();
    definition
        .select_registered_model(registered::qwen())
        .unwrap();
    let mut settings = definition.model_settings().unwrap();
    settings.reasoning = RecipeReasoning::Off;
    definition.apply_model_settings(&settings).unwrap();
    definition
}
fn profile(definition: FrozenRecipe) -> Profile {
    Profile::freeze_definition(
        definition,
        playtime_docker::transport::Selection {
            executable: "/synthetic/docker".into(),
            socket: "/synthetic/socket".into(),
            executable_sha256: "a".repeat(64),
        },
        playtime_docker::DaemonIdentity {
            id: "synthetic".into(),
            name: "synthetic".into(),
            cli_version: "28".into(),
            server_version: "28".into(),
            api_version: "1.51".into(),
            kernel: "synthetic".into(),
        },
        LiveHost {
            target: None,
            endpoint: "http://127.0.0.1:11435".into(),
            addresses: vec!["127.0.0.1".parse().unwrap()],
            live_lock: "/synthetic/live-model.lock".into(),
        },
    )
    .unwrap()
}
#[test]
fn selected_execution_projects_the_exact_lock_without_rewriting_base_provenance() {
    assert_eq!(
        QWEN_MODEL_LOCK,
        include_bytes!("../../../models/qwen3-1.7b.lock.json")
    );
    let definition = definition();
    definition.executable().unwrap();
    let frozen = profile(definition.clone());
    frozen.validate().unwrap();
    let model = frozen.model.as_ref().unwrap().ollama().unwrap();
    model.execution_model().unwrap(); // independently verifies the canonical hash
    assert_eq!(model.lock["name"], "qwen3:1.7b");
    assert_eq!(model.settings["thinking"], false);
    assert_eq!(
        model.registration,
        definition
            .model_registration
            .as_ref()
            .map(|m| m.summary.clone())
    );
    assert_eq!(frozen.definition.unwrap(), definition);
    assert_eq!(
        definition.model_lock,
        serde_json::from_slice::<serde_json::Value>(MODEL_LOCK).unwrap()
    );
    assert_eq!(model.execution_model().unwrap().reasoning.len(), 3);
}

#[test]
fn large_model_profiles_preserve_identity_and_refuse_inherited_unsupported_reasoning() {
    for (bytes, repository_lock, allowed, rejected, ceiling) in [
        (
            ORNITH_35B_Q8_MODEL_LOCK,
            include_bytes!("../../../models/ornith-1.5-35b-q8-codex-128k.lock.json").as_slice(),
            RecipeReasoning::On,
            RecipeReasoning::High,
            262144,
        ),
        (
            QWEN_36_35B_Q8_MODEL_LOCK,
            include_bytes!("../../../models/qwen3.6-35b-q8-codex-128k.lock.json").as_slice(),
            RecipeReasoning::Off,
            RecipeReasoning::High,
            262144,
        ),
        (
            ORNITH_35B_GPU_MODEL_LOCK,
            include_bytes!("../../../models/ornith-1.5-35b-gpu.lock.json").as_slice(),
            RecipeReasoning::On,
            RecipeReasoning::High,
            262144,
        ),
        (
            QWEN_CODER_NEXT_MODEL_LOCK,
            include_bytes!("../../../models/qwen3-coder-next.lock.json").as_slice(),
            RecipeReasoning::Off,
            RecipeReasoning::High,
            262144,
        ),
        (
            QWEN_38_27B_BF16_MODEL_LOCK,
            include_bytes!("../../../models/qwen3.8-27b-bf16.lock.json").as_slice(),
            RecipeReasoning::On,
            RecipeReasoning::High,
            262144,
        ),
        (
            QWEN_36_35B_A3B_BF16_MODEL_LOCK,
            include_bytes!("../../../models/qwen3.6-35b-a3b-bf16.lock.json").as_slice(),
            RecipeReasoning::Off,
            RecipeReasoning::High,
            262144,
        ),
        (
            GPT_OSS_120B_MODEL_LOCK,
            include_bytes!("../../../models/gpt-oss-120b.lock.json").as_slice(),
            RecipeReasoning::High,
            RecipeReasoning::On,
            131072,
        ),
        (
            GPT_OSS_120B_USAGE_MODEL_LOCK,
            include_bytes!("../../../models/gpt-oss-120b-usage-v1.lock.json").as_slice(),
            RecipeReasoning::High,
            RecipeReasoning::On,
            131072,
        ),
    ] {
        assert_eq!(bytes, repository_lock);
        let model = registered::from_lock(bytes);
        let capabilities = model
            .summary
            .identity
            .reviewed_capabilities
            .as_ref()
            .unwrap();
        assert_eq!(capabilities.context_ceiling, Some(ceiling));
        let mut recipe = definition().recipe;
        recipe.model.thinking = "high".into();
        let mut selected = FrozenRecipe::current(recipe).unwrap();
        selected.select_registered_model(model.clone()).unwrap();
        let mut settings = selected.model_settings().unwrap();
        settings.reasoning = rejected;
        let before = serde_json::to_vec(&selected).unwrap();
        assert!(selected.apply_model_settings(&settings).is_err());
        assert_eq!(serde_json::to_vec(&selected).unwrap(), before);
        for reasoning in [RecipeReasoning::ModelDefault, allowed] {
            settings.reasoning = reasoning;
            selected.apply_model_settings(&settings).unwrap();
            selected.executable().unwrap();
            let frozen = profile(selected.clone());
            frozen.validate().unwrap();
            let execution = frozen
                .model
                .unwrap()
                .ollama()
                .unwrap()
                .execution_model()
                .unwrap();
            assert_eq!(execution.name, model.summary.identity.name);
            assert_eq!(execution.digest, model.summary.identity.digest);
            assert_eq!(execution.definition, model.definition);
        }
        for field in ["name", "digest", "backend_version", "definition_sha256"] {
            let id = &model.summary.identity;
            let mut identity = [
                id.name.as_str(),
                id.digest.as_str(),
                id.backend_version.as_str(),
                id.definition_sha256.as_str(),
            ];
            let index = ["name", "digest", "backend_version", "definition_sha256"]
                .iter()
                .position(|f| *f == field)
                .unwrap();
            identity[index] = "changed";
            assert!(
                reviewed_identity_capabilities(identity[0], identity[1], identity[2], identity[3])
                    .is_none()
            );
        }
        // A consistently edited retained claim still cannot authorize new bytes.
        let registered = selected.model_registration.as_mut().unwrap();
        registered.definition["template"] = json!("changed");
        assert!(selected.executable().is_err());
    }
}
#[test]
fn coherent_stored_claims_cannot_approve_a_model_or_change_the_execution_projection() {
    for case in 0..6 {
        let mut definition = definition();
        let selected = definition.model_registration.as_mut().unwrap();
        match case {
            0 => selected.summary.identity.name = "alias:latest".into(),
            1 => selected.summary.identity.digest = "b".repeat(64),
            2 => selected.definition["template"] = json!("changed"),
            3 => selected.summary.identity.backend_version = "0.32.4".into(),
            4 => {
                selected
                    .summary
                    .identity
                    .reviewed_capabilities
                    .as_mut()
                    .unwrap()
                    .default_reasoning = Some(RecipeReasoning::Off);
                definition.model_capabilities =
                    selected.summary.identity.reviewed_capabilities.clone();
            }
            _ => definition.recipe.model.thinking = "high".into(),
        }
        assert!(definition.executable().is_err(), "case {case}");
    }
    let frozen = profile(definition());
    for pointer in [
        "/harness",
        "/definition/harness",
        "/model/lock/name",
        "/model/settings/thinking",
        "/model/registration/registration_id",
    ] {
        let mut value = serde_json::to_value(&frozen).unwrap();
        *value.pointer_mut(pointer).unwrap() = json!("changed");
        assert!(
            serde_json::from_value::<Profile>(value)
                .unwrap()
                .validate()
                .is_err(),
            "{pointer}"
        );
    }
}

#[test]
fn ornith_gpu_placement_is_part_of_the_reviewed_definition() {
    let model = registered::from_lock(ORNITH_35B_GPU_MODEL_LOCK);
    assert_eq!(
        model.definition["parameters"],
        "num_gpu                        99"
    );
    for reasoning in [RecipeReasoning::On, RecipeReasoning::Off] {
        let mut selected = definition();
        selected.select_registered_model(model.clone()).unwrap();
        let mut settings = selected.model_settings().unwrap();
        settings.reasoning = reasoning;
        settings.context_tokens = 98304;
        selected.apply_model_settings(&settings).unwrap();
        selected.executable().unwrap();
        let frozen = profile(selected.clone());
        assert_eq!(
            frozen.model.unwrap().ollama().unwrap().lock["definition"]["parameters"],
            model.definition["parameters"]
        );
        selected.model_registration.as_mut().unwrap().definition["parameters"] =
            json!("num_gpu                        0");
        assert!(selected.executable().is_err());
    }
}

#[test]
fn selection_preserves_definition_bytes_and_unknown_harness_is_readable_only() {
    let mut recipe = definition().recipe;
    recipe.model.thinking = "high".into();
    let legacy = FrozenRecipe::current(recipe).unwrap();
    for mut definition in [legacy, definition()] {
        let bytes = serde_json::to_vec(&definition).unwrap();
        let digest = definition.digest().unwrap();
        definition
            .select_harness(&HarnessId::new(MEMENTO_TURNS_V1).unwrap())
            .unwrap();
        assert_eq!(serde_json::to_vec(&definition).unwrap(), bytes);
        assert_eq!(definition.digest().unwrap(), digest);
        assert!(
            definition
                .select_harness(&HarnessId::new("future_v2").unwrap())
                .is_err()
        );
        assert_eq!(serde_json::to_vec(&definition).unwrap(), bytes);
        definition.harness = "future_v2".into();
        definition.validate().unwrap();
        assert!(!definition.harness_view().unwrap().harness.supported);
        assert!(
            definition
                .harness_view()
                .unwrap()
                .harness
                .settings
                .is_none()
        );
        assert!(definition.executable().is_err());
        definition
            .check_model_settings(&definition.model_settings().unwrap())
            .unwrap();
    }
}

#[test]
fn archive_identity_is_explicit_and_independent_of_current_support() {
    let mut profile = profile(definition());
    let mut value = serde_json::to_value(&profile).unwrap();
    let view = HarnessView::from_configuration(&value).unwrap().unwrap();
    assert_eq!(
        view,
        profile
            .definition
            .as_ref()
            .unwrap()
            .harness_view()
            .unwrap()
            .harness
    );
    value.as_object_mut().unwrap().remove("harness");
    // Older authored profiles retain identity in their saved definition.
    assert_eq!(HarnessView::from_configuration(&value).unwrap(), Some(view));
    value.as_object_mut().unwrap().remove("definition");
    assert!(HarnessView::from_configuration(&value).unwrap().is_none());
    profile.harness = None;
    assert!(profile.validate().is_err()); // historical readback is not admission
    let mut value = serde_json::to_value(profile).unwrap();
    value["harness"] = json!("future_v2");
    assert!(HarnessView::from_configuration(&value).is_err());
    value["definition"]["harness"] = json!("future_v2");
    let view = HarnessView::from_configuration(&value).unwrap().unwrap();
    assert_eq!(view.id, "future_v2");
    assert!(!view.supported);
    assert!(view.settings.is_none());
}
#[test]
fn saved_memento_recipes_run_on_strata_unless_they_selected_a_registered_model() {
    const FRAMEWORK: &str = "framework-strata-gyro-m-fast-v2";
    let base = profile(definition());
    let host = StrataHost {
        target: None,
        profile: "framework-gyro-m-fast".into(),
        endpoint: "http://127.0.0.1:41234/v1".into(),
        started: 1_763_900_000,
        verification: json!({"host": strata_lock(FRAMEWORK).unwrap().host}),
        live_lock: "/synthetic/live-model.lock".into(),
    };
    let freeze = |definition: FrozenRecipe| {
        Profile::freeze_strata_definition(
            definition,
            base.selection.clone(),
            base.daemon.clone(),
            FRAMEWORK,
            host.clone(),
        )
    };
    // A saved recipe that chose no registered model sends its own sampling.
    let saved = FrozenRecipe::current(smoke_recipe()).unwrap();
    let profile = freeze(saved.clone()).unwrap();
    profile.validate().unwrap();
    assert_eq!(profile.definition.as_ref(), Some(&saved));
    let settings = &profile.model.as_ref().unwrap().strata().unwrap().settings;
    assert_eq!(
        (settings.thinking, settings.top_k),
        (playtime_strata::Thinking::High, 40)
    );
    // One that selected a registered Ollama model names another model, so
    // neither memento nor continuous freezes it on Strata.
    assert!(freeze(definition()).is_err());
    let mut reg_continuous = definition();
    reg_continuous
        .select_harness(&HarnessId::new(CONTINUOUS_COMPACTION_V1).unwrap())
        .unwrap();
    assert!(
        playtime_runner::docker::ContinuousProfile::freeze_strata_definition(
            reg_continuous,
            base.selection.clone(),
            base.daemon.clone(),
            FRAMEWORK,
            host.clone(),
        )
        .is_err()
    );
    // Saved continuous recipes freeze through ContinuousProfile / NativeProfile,
    // not the memento Profile.
    let mut c_recipe = smoke_recipe();
    c_recipe.parameters.limits.tokens_per_call = std::num::NonZeroU64::new(4096).unwrap();
    let mut continuous = FrozenRecipe::current(c_recipe).unwrap();
    continuous
        .select_harness(&HarnessId::new(CONTINUOUS_COMPACTION_V1).unwrap())
        .unwrap();
    assert!(freeze(continuous.clone()).is_err());
    let c_profile = playtime_runner::docker::ContinuousProfile::freeze_strata_definition(
        continuous.clone(),
        base.selection.clone(),
        base.daemon.clone(),
        FRAMEWORK,
        host.clone(),
    )
    .unwrap();
    c_profile.validate().unwrap();
    assert_eq!(c_profile.definition.as_ref(), Some(&continuous));
    let c_settings = &c_profile.model.as_ref().unwrap().strata().unwrap().settings;
    assert_eq!(
        (
            c_settings.thinking,
            c_settings.summary_thinking,
            c_settings.top_k
        ),
        (
            playtime_strata::Thinking::High,
            playtime_strata::Thinking::None,
            40
        )
    );
    let native = playtime_runner::docker::NativeProfile::freeze_strata_definition(
        continuous,
        base.selection,
        base.daemon,
        FRAMEWORK,
        host,
    )
    .unwrap();
    native.validate().unwrap();
    assert!(matches!(
        native,
        playtime_runner::docker::NativeProfile::Continuous(_)
    ));
}
