//! The committed model locks. A saved conversation is bound to its lock's
//! fingerprint, so these digests are the ones real sessions carry.
use playtime_core::Sha256Digest;
use playtime_strata::ModelLock;

fn lock(text: &str) -> ModelLock {
    serde_json::from_str(text).unwrap()
}
fn sha(hex: &str) -> Sha256Digest {
    Sha256Digest::new(hex).unwrap()
}

#[test]
fn strata_locks_pin_their_server_release_and_keep_earlier_sessions_resumable() {
    for (current, earlier, fingerprint) in [
        (
            include_str!("../../../models/framework-strata-gyro-m-fast-v2.lock.json"),
            include_str!("../../../models/framework-strata-gyro-m-fast-v1.lock.json"),
            "85e557d94482e2c27d52ec60671a9147e9569dd213bcb976f01ffca86b898acf",
        ),
        (
            include_str!("../../../models/bird-strata-gyro-m-fast-v2.lock.json"),
            include_str!("../../../models/bird-strata-gyro-m-fast-v1.lock.json"),
            "d512fa2f83f1b18380bbfca8e3ce9c3facf248f686d26d44f5444a8a1fc3bd99",
        ),
    ] {
        let current = lock(current);
        let earlier = lock(earlier);
        // The earlier lock no longer passes on its own: it doesn't pin the release.
        assert!(earlier.validate().is_err());
        // It differs only by the release manifest, and its fingerprint is the
        // digest its saved sessions carry.
        let mut stripped = current.clone();
        stripped.host.server_release_manifest_sha256 = None;
        assert_eq!(stripped, earlier);
        assert_eq!(
            current.earlier_fingerprint().unwrap(),
            Some(sha(fingerprint))
        );
        assert_ne!(current.fingerprint().unwrap(), sha(fingerprint));
        // The other reviewed release's manifest is refused for this engine version.
        let mut swapped = current.clone();
        swapped.identity.engine = if current.identity.engine == "0.1.58" {
            "0.1.57".into()
        } else {
            "0.1.58".into()
        };
        assert!(swapped.validate().is_err());
        let mut changed = current.clone();
        changed.host.server_release_manifest_sha256 = Some(sha(&"1".repeat(64)));
        assert!(changed.validate().is_err());
    }
    // Framework Strata 0.1.73/0.1.78 v3 lock pins its responses source and release manifest.
    let v3 = lock(include_str!(
        "../../../models/framework-strata-gyro-m-fast-v3.lock.json"
    ));
    assert_eq!(
        v3.fingerprint().unwrap(),
        sha("7d63270f0ff50ed741632572716ba946bb9ca92574beee0f415c0b3749561277")
    );
    let mut wrong_engine = v3.clone();
    wrong_engine.identity.engine = "0.1.58".into();
    assert!(wrong_engine.validate().is_err());
    let mut wrong_responses = v3.clone();
    wrong_responses.host.responses_source_sha256 = Some(sha(
        "aba98b4aba933fe55cf699985add2e1014a66dacb55ed768ca9aa404c3fcb29b",
    ));
    assert!(wrong_responses.validate().is_err());

    // Mario Strata 0.1.73/0.1.79 v1 lock pins its CUDA host, responses source, and release manifest.
    let mario = lock(include_str!(
        "../../../models/mario-strata-gyro-m-fast-v1.lock.json"
    ));
    let mario_fp = mario.fingerprint().unwrap();
    assert_eq!(
        mario_fp,
        sha("0918a1b472e3f9892577be1bd9e99bf836207dd00629af96f8dc77ece6dec9fe")
    );
    let mut mario_wrong_engine = mario.clone();
    mario_wrong_engine.identity.engine = "0.1.58".into();
    assert!(mario_wrong_engine.validate().is_err());
    let mut mario_wrong_manifest = mario.clone();
    mario_wrong_manifest.host.server_release_manifest_sha256 = Some(sha(&"1".repeat(64)));
    assert!(mario_wrong_manifest.validate().is_err());

    // Mario Strata 0.1.79 (strata-q4-lite) / terminal 0.1.79 v1 lock for Qwen4-35B-A3B Ultra.
    let mario_ultra = lock(include_str!(
        "../../../models/mario-strata-qwen4-ultra-v1.lock.json"
    ));
    assert_eq!(
        mario_ultra.fingerprint().unwrap(),
        sha("e2e2322a440c28a2edf9dd88f5c41eef3268573a2b9466363e6d32d6aade9d36")
    );
    let mut ultra_wrong_engine = mario_ultra.clone();
    ultra_wrong_engine.identity.engine = "0.1.58".into();
    assert!(ultra_wrong_engine.validate().is_err());
    let mut ultra_wrong_manifest = mario_ultra.clone();
    ultra_wrong_manifest.host.server_release_manifest_sha256 = Some(sha(&"1".repeat(64)));
    assert!(ultra_wrong_manifest.validate().is_err());

    // Mario Strata 0.1.73/0.1.79 v1 lock for Unsloth UD-IQ4_XS-v31 (4-shard GGUF).
    let mario_unsloth = lock(include_str!(
        "../../../models/mario-strata-unsloth-iq4-v1.lock.json"
    ));
    assert!(mario_unsloth.validate().is_ok());
    assert_eq!(
        mario_unsloth.fingerprint().unwrap(),
        sha("9eb7ca93123e09f83346242fc0710ecfc2b8b5f214984b914a88a3ed2ef029ce")
    );
    let mut unsloth_wrong_engine = mario_unsloth.clone();
    unsloth_wrong_engine.identity.engine = "0.1.58".into();
    assert!(unsloth_wrong_engine.validate().is_err());
    let mut unsloth_wrong_manifest = mario_unsloth.clone();
    unsloth_wrong_manifest.host.server_release_manifest_sha256 = Some(sha(&"1".repeat(64)));
    assert!(unsloth_wrong_manifest.validate().is_err());
}

#[test]
fn basalt_locks_keep_their_fingerprints_and_take_no_release_manifest() {
    for (text, fingerprint) in [
        (
            include_str!("../../../models/bird-basalt-iq4-v1.lock.json"),
            "c13b5a3f2f460acc2cf45f830ce2e8f7e488a06795687131e8b2f1841abdd4c2",
        ),
        (
            include_str!("../../../models/bird-basalt-nvfp4-v1.lock.json"),
            "374a9c0439c5d925db789bf906e99f59bff68c4b6c61d96cc44bd6a49ba59f69",
        ),
        (
            include_str!("../../../models/bird-basalt-iq4-v2.lock.json"),
            "5cc7687fe0152183f7ad7ecc1020970708065b4dfc9efcf48b34d273817dc5dd",
        ),
        (
            include_str!("../../../models/bird-basalt-nvfp4-v2.lock.json"),
            "44bde7030be2ea72df9ca7ada512fb4a94ed2ad7818a0b4b0be2cf7445a6542f",
        ),
        (
            include_str!("../../../models/bird-basalt-q5-256k-v1.lock.json"),
            "78b92a1eae4c8884a837cf654e366e9fe8261ace5b7e5d6332d2d0537c4f30cd",
        ),
        (
            include_str!("../../../models/bird-basalt-q5-256k-v2.lock.json"),
            "fd28c7691817be372b916b96c2cde2c542a2e8ea793f1a0f69f1cf7b29e68fc8",
        ),
        (
            include_str!("../../../models/bird-basalt-deepseek-1214-v1.lock.json"),
            "163fd3fde12ed56d461f1f0a5eba4303ff88487a8f6d537b375e7f7ab274e33b",
        ),
        (
            include_str!("../../../models/bird-basalt-mistral5-nano-v1.lock.json"),
            "81d39870fdf2ddbb739421c14dc46bd8504e19cf382f628fe7b2cc7d42b18b1c",
        ),
        (
            include_str!("../../../models/bird-basalt-mistral5-nano-v2.lock.json"),
            "1be920f5c05798dcf119b7add0ebf6d113fa7bf6b254d4c267cbae0d841e4e0e",
        ),
        (
            include_str!("../../../models/bird-basalt-mistral5-nano-v3.lock.json"),
            "16686e92b341ecf4c0d61c81fe6d183d3bfac03a523eb982c7437f28be6b1863",
        ),
        (
            include_str!("../../../models/bird-basalt-mistral5-nano-v4.lock.json"),
            "e3069aec516dbafe99ba22f17b7a78c086637dda17c61b415453c59cc5ed857c",
        ),
        (
            include_str!("../../../models/bird-basalt-glimmer15-v1.lock.json"),
            "13ec545e27345bb68e0b883d71f63093eb506a4d9342d973c51f4c9208c99f42",
        ),
        (
            include_str!("../../../models/bird-basalt-glimmer15-v2.lock.json"),
            "b62b630b12bac2549e56d11a3dddcb534011d3414883a0f5bbff0d287d03fcc6",
        ),
        (
            include_str!("../../../models/bird-basalt-glimmer15-v3.lock.json"),
            "805f9daff0148266868e6a624b1ee314b78c7d92e54061df4f364ef0216df9ab",
        ),
    ] {
        let basalt = lock(text);
        assert_eq!(basalt.fingerprint().unwrap(), sha(fingerprint));
        assert_eq!(basalt.earlier_fingerprint().unwrap(), None);
        let mut changed = basalt.clone();
        changed.host.server_release_manifest_sha256 = Some(sha(&"1".repeat(64)));
        assert!(changed.validate().is_err());
        let mut wrong_engine = basalt.clone();
        wrong_engine.identity.engine = if basalt.identity.engine == "0.4.1" {
            "0.7.3".into()
        } else {
            "0.4.1".into()
        };
        assert!(wrong_engine.validate().is_err());
    }
}

#[test]
fn llama_locks_keep_their_fingerprints_and_validate() {
    let glimmer = lock(include_str!(
        "../../../models/mario-llama-glimmer15-q4xl-v1.lock.json"
    ));
    assert!(glimmer.validate().is_ok());
    assert_eq!(
        glimmer.fingerprint().unwrap(),
        sha("6fd41a52f8b8a5527030bce374c84d798e19be09e5f63e51e747eec5f29c65df")
    );
    assert_eq!(glimmer.earlier_fingerprint().unwrap(), None);
    let mut wrong_backend = glimmer.clone();
    wrong_backend.host.backend = "cpu".into();
    assert!(wrong_backend.validate().is_err());
    let mut wrong_commit = glimmer.clone();
    wrong_commit.host.source_commit = Some("b1b770d90d94cad9e9ea5b993bdbc383a522fb28".into());
    assert!(wrong_commit.validate().is_err());
    let mut wrong_engine = glimmer.clone();
    wrong_engine.identity.engine = "b13465-000000000".into();
    assert!(wrong_engine.validate().is_err());

    let glimmer_vl = lock(include_str!(
        "../../../models/mario-llama-glimmer15-q4xl-vl-v1.lock.json"
    ));
    assert!(glimmer_vl.validate().is_ok());
    assert!(glimmer_vl.identity.vision);
    assert_eq!(glimmer_vl.earlier_fingerprint().unwrap(), None);
    assert_ne!(
        glimmer_vl.fingerprint().unwrap(),
        glimmer.fingerprint().unwrap()
    );

    let glimmer_vl_3090 = lock(include_str!(
        "../../../models/mario-llama-glimmer15-q4xl-vl-3090-v1.lock.json"
    ));
    assert!(glimmer_vl_3090.validate().is_ok());
    assert!(glimmer_vl_3090.identity.vision);
    assert_eq!(glimmer_vl_3090.earlier_fingerprint().unwrap(), None);
    assert_ne!(
        glimmer_vl_3090.fingerprint().unwrap(),
        glimmer_vl.fingerprint().unwrap()
    );

    // The b13850 locks change only the build. Settings and server identity carry over.
    for (text, earlier, fingerprint) in [
        (
            include_str!("../../../models/mario-llama-glimmer15-q4xl-v2.lock.json"),
            &glimmer,
            "550bf6590def980f5ee5ed4d887e01c7e18857a1fce25e221186854c064014a7",
        ),
        (
            include_str!("../../../models/mario-llama-glimmer15-q4xl-vl-v2.lock.json"),
            &glimmer_vl,
            "a7ee250d3fbd0440b6c3e620d9b58839efb266db07e94dc9e4d33bafcc94fd9f",
        ),
        (
            include_str!("../../../models/mario-llama-glimmer15-q4xl-vl-3090-v2.lock.json"),
            &glimmer_vl_3090,
            "98b9fb968c8b3e1eac028d55baf8b409ae3249eae94337c8c56b1f69d2d8ecd7",
        ),
    ] {
        let current = lock(text);
        assert_eq!(current.fingerprint().unwrap(), sha(fingerprint));
        assert_eq!(current.settings, earlier.settings);
        let mut same_build = current.identity.clone();
        same_build.engine = earlier.identity.engine.clone();
        assert_eq!(same_build, earlier.identity);
    }
}
