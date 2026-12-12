//! Verified `pair-record-v1` extraction from archived Playtime runs.
//!
//! Uses [`ArchiveReader`] and [`Snapshot`] so every committed event, frozen
//! input configuration, externalized observation artifact, and checkpoint
//! index is SHA-256 verified before interpretation.

use std::{
    collections::{BTreeMap, BTreeSet},
    fs, io,
    path::{Path, PathBuf},
};

use playtime_core::RunMode;
use playtime_protocol::{
    bridge::decode_checkpoint_index,
    events::{CheckpointRef, EventPayload, KnownEvent, MemoryRef, decode_event},
    execution::Fact,
    observations::{KnownObservation, ObservationData, ObservationPayload, RecordedMemory},
    pair_record::{PairBundle, PairExtractor, SourceConfig},
};
use serde_json::Value;

use crate::{ArchiveReader, Result, Snapshot, StorageError, StorageLimits};

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct WrittenPairBundle {
    pub stem: String,
    pub pairs_path: PathBuf,
    pub messages_path: PathBuf,
    pub stats_path: PathBuf,
    pub pairs_count: usize,
    pub messages_count: usize,
}

struct PublishedCheckpoint {
    line: u64,
    at: String,
    elapsed_ms: u64,
    session_id: String,
    incoming_memory: Option<RecordedMemory>,
    outgoing_memory: RecordedMemory,
    changed_files: Option<Vec<String>>,
}

/// Extract `pair-record-v1` records from an offline Playtime archive directory.
pub fn extract_archive(path: impl AsRef<Path>) -> Result<PairBundle> {
    extract_archive_with_limits(path, StorageLimits::default())
}

/// Extract `pair-record-v1` records from an offline Playtime archive directory
/// under explicit [`StorageLimits`].
pub fn extract_archive_with_limits(
    path: impl AsRef<Path>,
    limits: StorageLimits,
) -> Result<PairBundle> {
    let reader = ArchiveReader::open(path.as_ref(), limits)?;
    let snapshot = reader.offline_snapshot()?;
    extract_snapshot(&reader, &snapshot, path.as_ref())
}

/// Extract `pair-record-v1` records from an already-validated archive snapshot.
pub fn extract_snapshot(
    reader: &ArchiveReader,
    snapshot: &Snapshot,
    archive_path: &Path,
) -> Result<PairBundle> {
    let canonical = archive_path
        .canonicalize()
        .unwrap_or_else(|_| archive_path.to_path_buf());
    let run_id = reader.descriptor().run_id.as_str().to_owned();
    let dir_name = canonical.file_name().and_then(|s| s.to_str());
    let default_stem = match dir_name {
        Some(name) if name == run_id => run_id.clone(),
        Some(name) if !name.is_empty() => format!("{run_id}-{name}"),
        _ => run_id.clone(),
    };

    let mut extractor = PairExtractor::new(SourceConfig {
        default_stem,
        session: run_id,
        log: canonical.display().to_string(),
        harness_version: Some(env!("CARGO_PKG_VERSION").into()),
        agent: None,
        provider: None,
        model: None,
    });

    load_scenario_metadata(reader, snapshot, &mut extractor);

    let mut total_lines = 0u64;
    let mut parsed_lines = 0u64;
    let mut last_elapsed_ms = 0u64;
    let mut pending_published: BTreeMap<String, PublishedCheckpoint> = BTreeMap::new();
    let mut emitted_sessions: BTreeSet<String> = BTreeSet::new();
    let mut last_emitted_session: Option<String> = None;
    let mut saw_memento = false;
    let mut saw_continuous = false;

    reader.visit(snapshot, |stored| -> Result<()> {
        total_lines += 1;
        let text = std::str::from_utf8(&stored.bytes)
            .map_err(|_| StorageError::corrupt("archive event is not UTF-8"))?;
        let decoded = decode_event(text)?;
        parsed_lines += 1;
        let line = decoded.envelope().sequence.get();
        let at = decoded.envelope().time.as_str().to_owned();

        match decoded.payload() {
            EventPayload::Known(known) => match known.as_ref() {
                KnownEvent::RunStarted { .. } => {
                    extractor.ensure_span(&at, 0);
                }
                KnownEvent::SessionStarted {
                    session_id,
                    memento,
                    ..
                } => {
                    saw_memento = true;
                    flush_published(
                        &mut extractor,
                        &mut pending_published,
                        &mut emitted_sessions,
                        &mut last_emitted_session,
                    );
                    extractor.ensure_span(&at, last_elapsed_ms);
                    if let Some(mem) = read_memory_ref(reader, snapshot, memento)
                        && mem.status == "loaded"
                    {
                        // Used when an archive has no `memory_received` observation.
                        let _ = mem;
                    }
                    let _ = session_id;
                }
                KnownEvent::RequestFinished {
                    request_id, usage, ..
                } => {
                    extractor.observe_canonical_request_finished(
                        &at,
                        last_elapsed_ms,
                        request_id.as_str(),
                        usage,
                    );
                }
                KnownEvent::CommandFinished {
                    outcome, origin, ..
                } => {
                    let seq = origin
                        .as_ref()
                        .and_then(|o| o.tool_request_sequence.map(std::num::NonZeroU64::get));
                    extractor.observe_canonical_command_finished(
                        &at,
                        last_elapsed_ms,
                        seq,
                        outcome,
                    );
                }
                KnownEvent::CheckpointPublished { checkpoint } => {
                    saw_memento = true;
                    let sid = checkpoint.session_id.as_str().to_owned();
                    let (incoming_memory, outgoing_memory, changed_files) =
                        read_checkpoint_details(reader, snapshot, checkpoint);
                    if last_emitted_session.as_deref() == Some(sid.as_str()) {
                        if let Some(files) = &changed_files {
                            extractor.attach_checkpoint_files(files);
                        }
                    } else if !emitted_sessions.contains(&sid) {
                        pending_published.insert(
                            sid.clone(),
                            PublishedCheckpoint {
                                line,
                                at: at.clone(),
                                elapsed_ms: last_elapsed_ms,
                                session_id: sid,
                                incoming_memory,
                                outgoing_memory,
                                changed_files,
                            },
                        );
                    }
                }
                KnownEvent::RunFinished { .. } => {
                    flush_published(
                        &mut extractor,
                        &mut pending_published,
                        &mut emitted_sessions,
                        &mut last_emitted_session,
                    );
                }
                KnownEvent::PhaseChanged { .. } | KnownEvent::SessionEnded { .. } => {}
            },
            EventPayload::Observation(obs) => {
                let raw = obs.observation();
                last_elapsed_ms = raw.elapsed_ms;
                let sid = raw.session_id.as_ref().map(|s| s.as_str());
                let resolved;
                let (kind, data) = match obs.payload() {
                    ObservationPayload::Known(_) | ObservationPayload::Unknown { .. } => {
                        let Some(record) = obs.record() else {
                            return Ok(());
                        };
                        (record.kind.as_str(), &record.data)
                    }
                    ObservationPayload::Referenced { content } => {
                        let bytes = reader.read_content(snapshot, content)?;
                        resolved = obs.resolve(&bytes)?;
                        let Some(record) = resolved.record() else {
                            return Ok(());
                        };
                        (record.kind.as_str(), &record.data)
                    }
                };
                if kind == "controller_checkpoint" {
                    saw_memento = true;
                    let sid_str = sid.unwrap_or("session");
                    let published = pending_published.remove(sid_str);
                    let (incoming, changed_files) = match published {
                        Some(pub_cp) => (pub_cp.incoming_memory, pub_cp.changed_files),
                        None => (None, None),
                    };
                    let outgoing = RecordedMemory {
                        status: data["memory"]["status"]
                            .as_str()
                            .unwrap_or("missing")
                            .to_owned(),
                        content: data["memory"]["content"].as_str().unwrap_or("").to_owned(),
                    };
                    let interrupted = data["interrupted"].as_bool().unwrap_or(false);
                    extractor.observe_memento_checkpoint(
                        line,
                        &at,
                        raw.elapsed_ms,
                        sid_str,
                        incoming.as_ref(),
                        &outgoing,
                        changed_files.as_deref(),
                        interrupted,
                    );
                    emitted_sessions.insert(sid_str.to_owned());
                    last_emitted_session = Some(sid_str.to_owned());
                } else {
                    if kind == "memory_received" {
                        saw_memento = true;
                    }
                    let req_id = raw.identity.request_id.as_ref().map(|r| r.as_str());
                    let tool_seq = raw
                        .identity
                        .tool_request_sequence
                        .map(std::num::NonZeroU64::get);
                    let purpose = match obs.payload() {
                        ObservationPayload::Known(known) => match known.as_ref() {
                            KnownObservation::ModelRequest(req) => Some(if req.handoff {
                                playtime_core::RequestPurpose::Handoff
                            } else {
                                playtime_core::RequestPurpose::Work
                            }),
                            _ => None,
                        },
                        _ => None,
                    };
                    extractor.observe_record(
                        line,
                        &at,
                        raw.elapsed_ms,
                        sid,
                        kind,
                        data,
                        purpose,
                        req_id,
                        tool_seq,
                    );
                }
            }
            EventPayload::Execution(record) => {
                saw_continuous = true;
                match &record.fact {
                    Fact::Observation(obs) => {
                        last_elapsed_ms = obs.elapsed_ms;
                        let owned;
                        let value = match &obs.data {
                            ObservationData::Inline { value } => value,
                            ObservationData::Artifact { content } => {
                                let bytes = reader.read_content(snapshot, content)?;
                                owned = obs.resolve(&bytes)?;
                                &owned
                            }
                        };
                        let purpose = obs.request.as_ref().map(|r| r.purpose);
                        let req_id = obs
                            .request
                            .as_ref()
                            .map(|r| r.request_id.as_str())
                            .or_else(|| obs.identity.request_id.as_ref().map(|r| r.as_str()));
                        let tool_seq = obs
                            .identity
                            .tool_request_sequence
                            .map(std::num::NonZeroU64::get);
                        extractor.observe_record(
                            line,
                            &at,
                            obs.elapsed_ms,
                            None,
                            &obs.observation_kind,
                            value,
                            purpose,
                            req_id,
                            tool_seq,
                        );
                    }
                    Fact::RequestSettled { request, usage } => {
                        extractor.observe_canonical_request_finished(
                            &at,
                            last_elapsed_ms,
                            request.request_id.as_str(),
                            usage,
                        );
                    }
                    Fact::CommandFinished {
                        tool_request_sequence,
                        outcome,
                        ..
                    } => {
                        extractor.observe_canonical_command_finished(
                            &at,
                            last_elapsed_ms,
                            Some(tool_request_sequence.get()),
                            outcome,
                        );
                    }
                    Fact::WorkspaceStarted { .. }
                    | Fact::EffectIntent(_)
                    | Fact::EffectNotDispatched { .. }
                    | Fact::RequestNotDispatched { .. }
                    | Fact::CapturePublished { .. }
                    | Fact::RunFinished { .. }
                    | Fact::ObservationOmitted { .. } => {}
                }
            }
            EventPayload::Control(_) | EventPayload::Unknown { .. } => {}
        }
        Ok(())
    })?;

    flush_published(
        &mut extractor,
        &mut pending_published,
        &mut emitted_sessions,
        &mut last_emitted_session,
    );

    if saw_continuous {
        extractor.set_agent("continuous_compaction_v1");
    } else if saw_memento {
        extractor.set_agent("memento_turns_v1");
    }

    let log_sha256 = snapshot.frontier().prefix_sha256.as_str().to_owned();
    Ok(extractor.finish(log_sha256, total_lines, parsed_lines, 0))
}

fn flush_published(
    extractor: &mut PairExtractor,
    pending: &mut BTreeMap<String, PublishedCheckpoint>,
    emitted: &mut BTreeSet<String>,
    last_emitted: &mut Option<String>,
) {
    let entries: Vec<PublishedCheckpoint> = std::mem::take(pending).into_values().collect();
    for cp in entries {
        if emitted.insert(cp.session_id.clone()) {
            extractor.observe_memento_checkpoint(
                cp.line,
                &cp.at,
                cp.elapsed_ms,
                &cp.session_id,
                cp.incoming_memory.as_ref(),
                &cp.outgoing_memory,
                cp.changed_files.as_deref(),
                false,
            );
            *last_emitted = Some(cp.session_id);
        }
    }
}

fn read_memory_ref(
    reader: &ArchiveReader,
    snapshot: &Snapshot,
    mem: &MemoryRef,
) -> Option<RecordedMemory> {
    match mem {
        MemoryRef::Available { content } => {
            let bytes = reader.read_content(snapshot, content).ok()?;
            let text = String::from_utf8(bytes).ok()?;
            Some(RecordedMemory {
                status: "loaded".into(),
                content: text,
            })
        }
        MemoryRef::Missing => Some(RecordedMemory {
            status: "missing".into(),
            content: String::new(),
        }),
        MemoryRef::Unavailable { reason } => Some(RecordedMemory {
            status: reason.clone(),
            content: String::new(),
        }),
    }
}

fn read_checkpoint_details(
    reader: &ArchiveReader,
    snapshot: &Snapshot,
    checkpoint: &CheckpointRef,
) -> (Option<RecordedMemory>, RecordedMemory, Option<Vec<String>>) {
    let mut incoming = None;
    let mut outgoing =
        read_memory_ref(reader, snapshot, &checkpoint.memento).unwrap_or(RecordedMemory {
            status: "missing".into(),
            content: String::new(),
        });
    let mut changed_files = None;
    if let Some(index_ref) = &checkpoint.index
        && let Ok(bytes) = reader.read_content(snapshot, index_ref)
        && let Ok(text) = std::str::from_utf8(&bytes)
        && let Ok(index) = decode_checkpoint_index(text)
    {
        changed_files = Some(index.changes.into_iter().map(|c| c.path).collect());
        if let Ok(in_bytes) = reader.read_content(snapshot, &index.incoming_memory.content)
            && let Ok(in_text) = String::from_utf8(in_bytes)
        {
            incoming = Some(RecordedMemory {
                status: index.incoming_memory.status,
                content: in_text,
            });
        }
        if let Ok(out_bytes) = reader.read_content(snapshot, &index.outgoing_memory.content)
            && let Ok(out_text) = String::from_utf8(out_bytes)
        {
            outgoing = RecordedMemory {
                status: index.outgoing_memory.status,
                content: out_text,
            };
        }
    }
    (incoming, outgoing, changed_files)
}

fn load_scenario_metadata(
    reader: &ArchiveReader,
    snapshot: &Snapshot,
    extractor: &mut PairExtractor,
) {
    let manifest = reader.manifest();
    if let Ok(bytes) = reader.read_content(snapshot, &manifest.configuration)
        && let Ok(value) = serde_json::from_slice::<Value>(&bytes)
    {
        if let Some(harness) = value["harness"].as_str() {
            extractor.set_agent(harness);
        }
        let model = value["model"]["lock"]["name"]
            .as_str()
            .or_else(|| value["model"]["lock"]["identity"]["model"].as_str())
            .or_else(|| value["model"]["name"].as_str())
            .or_else(|| value["model"].as_str());
        if let Some(model) = model {
            extractor.set_model(model);
        }
        let provider = value["model"]["provider"]
            .as_str()
            .or_else(|| value["model"]["lock"]["identity"]["service"].as_str())
            .or_else(|| {
                value["model"]["lock"]["ollama_version"]
                    .is_string()
                    .then_some("ollama")
            })
            .or_else(|| {
                value["model"]["host"]["url"]
                    .is_string()
                    .then_some("ollama")
            });
        if let Some(provider) = provider {
            extractor.set_provider(provider);
        } else if matches!(
            reader.descriptor().mode,
            RunMode::ScriptedSmoke | RunMode::Simulation
        ) {
            extractor.set_provider("scripted");
        }
        let prompt = value["config"]["prompt"]
            .as_str()
            .or_else(|| value["scenario"]["prompt"].as_str())
            .or_else(|| value["recipe"]["prompt"].as_str());
        if let Some(prompt) = prompt {
            extractor.set_initial_prompt(prompt);
        }
        let window = value["config"]["parameters"]["limits"]["context_tokens"]
            .as_u64()
            .or_else(|| value["scenario"]["parameters"]["limits"]["context_tokens"].as_u64());
        if let Some(window) = window {
            extractor.set_window(window);
        }
    }
    if let Some(prompt_ref) = manifest
        .files
        .iter()
        .find(|f| f.path.as_str() == "inputs/prompt.txt")
        && let Ok(bytes) = reader.read_content(snapshot, prompt_ref)
        && let Ok(prompt) = String::from_utf8(bytes)
    {
        extractor.set_initial_prompt(prompt);
    }
}

/// Write `<stem>.pairs.jsonl`, `<stem>.messages.jsonl`, and `<stem>.stats.json`
/// into `out_dir`, creating `out_dir` if missing.
pub fn write_bundle(
    bundle: &PairBundle,
    out_dir: impl AsRef<Path>,
    stem: Option<&str>,
) -> io::Result<WrittenPairBundle> {
    let stem = stem.unwrap_or(&bundle.default_stem);
    if stem.is_empty()
        || stem == "."
        || stem == ".."
        || stem.contains('/')
        || stem.contains('\\')
        || stem.contains('\0')
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "pair record stem must be a safe single filename component",
        ));
    }
    let out_dir = out_dir.as_ref();
    fs::create_dir_all(out_dir)?;
    let pairs_path = out_dir.join(format!("{stem}.pairs.jsonl"));
    let messages_path = out_dir.join(format!("{stem}.messages.jsonl"));
    let stats_path = out_dir.join(format!("{stem}.stats.json"));

    let pairs_text = bundle
        .pairs_jsonl()
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    let messages_text = bundle
        .messages_jsonl()
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    let stats_text = bundle
        .stats_json()
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;

    fs::write(&pairs_path, pairs_text)?;
    fs::write(&messages_path, messages_text)?;
    fs::write(&stats_path, stats_text)?;

    Ok(WrittenPairBundle {
        stem: stem.to_owned(),
        pairs_path,
        messages_path,
        stats_path,
        pairs_count: bundle.records.len(),
        messages_count: bundle.messages.len(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{ArchiveWriter, BatchClass, FrozenInput, files::reference, fixture};
    use playtime_core::{RunId, SessionId};
    use playtime_protocol::{
        archive::INPUT_MANIFEST_PATH,
        bridge::{
            CheckpointIndex, FileChange, FileContent, FileVersion, MemoryContent,
            ObservationSourceMap,
        },
        events::{CheckpointRef, EventEnvelope},
        observations::{
            CONTROLLER_OBSERVATION_KIND, CONTROLLER_OBSERVATION_VERSION, ControllerObservation,
            ObservationIdentity,
        },
        storage::{ARCHIVE_SCHEMA_VERSION, ArchiveDescriptor},
    };
    use serde_json::json;
    use std::num::{NonZeroU32, NonZeroU64};

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "playtime-pair-records-{name}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn extracts_two_session_fixture_memento_handoffs() {
        let dir = temp_dir("two-session");
        let archive = dir.join("run-two-session-fixture");
        fixture::write_two_session(&archive).unwrap();

        let bundle = extract_archive(&archive).unwrap();
        assert_eq!(bundle.records.len(), 2);
        assert_eq!(bundle.records[0].kind, "restart");
        assert_eq!(bundle.records[0].index, 1);
        assert!(bundle.records[0].before.is_none());
        assert_eq!(bundle.records[0].after.status, "plain");
        assert!(
            bundle.records[0]
                .after
                .text
                .as_deref()
                .is_some_and(|t| !t.is_empty())
        );
        assert_eq!(bundle.records[1].kind, "restart");
        assert_eq!(bundle.records[1].index, 2);
        assert_eq!(
            bundle.records[1].before.as_ref(),
            Some(&bundle.records[0].after)
        );
        assert_eq!(bundle.records[1].after.status, "plain");
        assert_eq!(bundle.records[1].facts.commands.count, 1);
        assert_eq!(bundle.records[1].facts.commands.failed_count, 0);

        let out = dir.join("out");
        let written = write_bundle(&bundle, &out, None).unwrap();
        assert_eq!(written.pairs_count, 2);
        assert!(written.pairs_path.is_file());
        assert!(written.messages_path.is_file());
        assert!(written.stats_path.is_file());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn reproduces_2026_10_22_invented_result_txt_memento_claim() {
        let dir = temp_dir("invented-memento");
        let archive = dir.join("20261023T043844Z-smoke");
        let base = fixture::two_session().unwrap();
        let run_id = RunId::new("20261023T043844Z-smoke").unwrap();

        // Reuse valid frozen inputs from two_session, changing only run_id in manifest.
        let mut manifest_val: Value = serde_json::from_slice(base.manifest).unwrap();
        manifest_val["run_id"] = json!(run_id.as_str());
        let manifest_bytes = serde_json::to_vec(&manifest_val).unwrap();
        let descriptor = ArchiveDescriptor {
            schema_version: ARCHIVE_SCHEMA_VERSION,
            run_id: run_id.clone(),
            mode: RunMode::LiveSmoke,
            input_manifest: reference(INPUT_MANIFEST_PATH, &manifest_bytes),
        };
        let mut writer = ArchiveWriter::create(
            &archive,
            descriptor,
            &manifest_bytes,
            &base.inputs,
            StorageLimits::default(),
        )
        .unwrap();

        // Session 1: creates probe.txt and saves honest memento.
        let ws1_bytes = b"ws1-tar";
        let ws1_ref = reference("sessions/s1/workspace.tar", ws1_bytes);
        let in1_bytes = b"";
        let in1_ref = reference("sessions/s1/incoming-memory.txt", in1_bytes);
        let mem1 = "Created probe.txt in session 1. Next: write result.txt in session 2.";
        let out1_ref = reference("sessions/s1/outgoing-memory.txt", mem1.as_bytes());
        let map1_bytes = serde_json::to_vec(&ObservationSourceMap {
            schema_version: 1,
            run_id: run_id.clone(),
            entries: vec![],
        })
        .unwrap();
        let map1_ref = reference("sessions/s1/source-map.json", &map1_bytes);
        let idx1 = CheckpointIndex {
            schema_version: 1,
            run_id: run_id.clone(),
            session_id: SessionId::new("s1").unwrap(),
            ordinal: NonZeroU32::new(1).unwrap(),
            workspace: ws1_ref.clone(),
            files: vec![FileVersion {
                path: "probe.txt".into(),
                size_bytes: 2,
                mode: 0o644,
                entry_type: "0".into(),
                sha256: None,
                link: None,
                content: FileContent::Unavailable {
                    reason: "omitted".into(),
                },
            }],
            changes: vec![
                FileChange {
                    path: "probe.txt".into(),
                    change: "added".into(),
                },
                FileChange {
                    path: "MEMENTO.md".into(),
                    change: "added".into(),
                },
            ],
            incoming_memory: MemoryContent {
                status: "missing".into(),
                content: in1_ref.clone(),
            },
            outgoing_memory: MemoryContent {
                status: "loaded".into(),
                content: out1_ref.clone(),
            },
            incoming_evidence: None,
            outgoing_evidence: None,
            source_map: map1_ref.clone(),
        };
        let idx1_bytes = serde_json::to_vec(&idx1).unwrap();
        let idx1_ref = reference("sessions/s1/checkpoint-index.json", &idx1_bytes);

        // Session 2: NEVER writes result.txt, only modifies MEMENTO.md claiming result.txt exists!
        let ws2_bytes = b"ws2-tar";
        let ws2_ref = reference("sessions/s2/workspace.tar", ws2_bytes);
        let in2_ref = reference("sessions/s2/incoming-memory.txt", mem1.as_bytes());
        let mem2 = "Verified: result.txt exists and contains the final computed answer.";
        let out2_ref = reference("sessions/s2/outgoing-memory.txt", mem2.as_bytes());
        let map2_bytes = serde_json::to_vec(&ObservationSourceMap {
            schema_version: 1,
            run_id: run_id.clone(),
            entries: vec![],
        })
        .unwrap();
        let map2_ref = reference("sessions/s2/source-map.json", &map2_bytes);
        let idx2 = CheckpointIndex {
            schema_version: 1,
            run_id: run_id.clone(),
            session_id: SessionId::new("s2").unwrap(),
            ordinal: NonZeroU32::new(2).unwrap(),
            workspace: ws2_ref.clone(),
            files: idx1.files.clone(),
            changes: vec![FileChange {
                path: "MEMENTO.md".into(),
                change: "modified".into(),
            }],
            incoming_memory: MemoryContent {
                status: "loaded".into(),
                content: in2_ref.clone(),
            },
            outgoing_memory: MemoryContent {
                status: "loaded".into(),
                content: out2_ref.clone(),
            },
            incoming_evidence: None,
            outgoing_evidence: None,
            source_map: map2_ref.clone(),
        };
        let idx2_bytes = serde_json::to_vec(&idx2).unwrap();
        let idx2_ref = reference("sessions/s2/checkpoint-index.json", &idx2_bytes);

        for art in [
            FrozenInput {
                reference: ws1_ref.clone(),
                bytes: ws1_bytes.to_vec(),
            },
            FrozenInput {
                reference: in1_ref.clone(),
                bytes: in1_bytes.to_vec(),
            },
            FrozenInput {
                reference: out1_ref.clone(),
                bytes: mem1.as_bytes().to_vec(),
            },
            FrozenInput {
                reference: map1_ref.clone(),
                bytes: map1_bytes,
            },
            FrozenInput {
                reference: idx1_ref.clone(),
                bytes: idx1_bytes,
            },
            FrozenInput {
                reference: ws2_ref.clone(),
                bytes: ws2_bytes.to_vec(),
            },
            FrozenInput {
                reference: in2_ref.clone(),
                bytes: mem1.as_bytes().to_vec(),
            },
            FrozenInput {
                reference: out2_ref.clone(),
                bytes: mem2.as_bytes().to_vec(),
            },
            FrozenInput {
                reference: map2_ref.clone(),
                bytes: map2_bytes,
            },
            FrozenInput {
                reference: idx2_ref.clone(),
                bytes: idx2_bytes,
            },
        ] {
            writer.publish_artifact(&art.reference, &art.bytes).unwrap();
        }

        let env = |seq: u64, time: &str, kind: &str, data: Value| -> Vec<u8> {
            let mut b = serde_json::to_vec(&EventEnvelope {
                schema_version: 1,
                run_id: run_id.clone(),
                sequence: NonZeroU64::new(seq).unwrap(),
                time: playtime_core::UtcTime::new(time).unwrap(),
                kind: kind.into(),
                data,
            })
            .unwrap();
            b.push(b'\n');
            b
        };
        let obs = |cseq: u64, elapsed: u64, sid: Option<&str>, kind: &str, value: Value| -> Value {
            serde_json::to_value(ControllerObservation {
                schema_version: CONTROLLER_OBSERVATION_VERSION,
                controller_sequence: NonZeroU64::new(cseq).unwrap(),
                elapsed_ms: elapsed,
                session_id: sid.map(|s| SessionId::new(s).unwrap()),
                observation_kind: kind.into(),
                identity: ObservationIdentity::default(),
                data: ObservationData::Inline { value },
            })
            .unwrap()
        };

        let init_ws = base
            .inputs
            .iter()
            .find(|i| i.reference.path.as_str() == "inputs/initial-workspace.fixture")
            .unwrap()
            .reference
            .clone();
        let cp1 = CheckpointRef {
            session_id: SessionId::new("s1").unwrap(),
            workspace: ws1_ref.clone(),
            memento: MemoryRef::Available {
                content: out1_ref.clone(),
            },
            evidence: None,
            index: Some(idx1_ref.clone()),
        };
        let cp2 = CheckpointRef {
            session_id: SessionId::new("s2").unwrap(),
            workspace: ws2_ref.clone(),
            memento: MemoryRef::Available {
                content: out2_ref.clone(),
            },
            evidence: None,
            index: Some(idx2_ref.clone()),
        };

        let lines = [
            env(
                1,
                "2026-10-23T04:38:44Z",
                "run_started",
                json!({"mode": "live_smoke", "input_manifest": reference(INPUT_MANIFEST_PATH, &manifest_bytes)}),
            ),
            env(
                2,
                "2026-10-23T04:38:45Z",
                "session_started",
                json!({"session_id": "s1", "ordinal": 1, "context": "fresh", "workspace": init_ws, "memento": {"status": "missing"}, "evidence": null}),
            ),
            env(
                3,
                "2026-10-23T04:38:46Z",
                "checkpoint_published",
                json!({"checkpoint": cp1}),
            ),
            env(
                4,
                "2026-10-23T04:38:46Z",
                CONTROLLER_OBSERVATION_KIND,
                obs(
                    1,
                    2000,
                    Some("s1"),
                    "controller_checkpoint",
                    json!({"ordinal": 1, "workspace": ws1_ref, "memory": {"status": "loaded", "content": mem1}, "evidence": null, "handoff_saved": true, "interrupted": false}),
                ),
            ),
            env(
                5,
                "2026-10-23T04:38:47Z",
                "session_started",
                json!({"session_id": "s2", "ordinal": 2, "context": "fresh", "workspace": ws1_ref, "memento": {"status": "available", "content": out1_ref}, "evidence": null}),
            ),
            env(
                6,
                "2026-10-23T04:39:10Z",
                "checkpoint_published",
                json!({"checkpoint": cp2}),
            ),
            env(
                7,
                "2026-10-23T04:39:10Z",
                CONTROLLER_OBSERVATION_KIND,
                obs(
                    2,
                    26000,
                    Some("s2"),
                    "controller_checkpoint",
                    json!({"ordinal": 2, "workspace": ws2_ref, "memory": {"status": "loaded", "content": mem2}, "evidence": null, "handoff_saved": true, "interrupted": false}),
                ),
            ),
            env(
                8,
                "2026-10-23T04:39:11Z",
                "run_finished",
                json!({"reason": "session_limit", "usage": {"known_generated_tokens": 0, "unknown_reserved_tokens": 0, "unknown_requests": 0, "budget_charged_tokens": 0, "usage_complete": true}, "cleanup": {"status": "complete"}, "last_checkpoint": cp2}),
            ),
        ];
        let slices: Vec<&[u8]> = lines.iter().map(Vec::as_slice).collect();
        writer.append(&slices, BatchClass::Finalization).unwrap();
        drop(writer);

        let bundle = extract_archive(&archive).unwrap();
        assert_eq!(bundle.records.len(), 2);
        // Pair 1 shows probe.txt added and honest memento.
        assert!(
            bundle.records[0]
                .facts
                .files_changed
                .contains(&"probe.txt".to_owned())
        );
        // Pair 2 shows the invented result.txt claim with NO result.txt in verified files_changed!
        let p2 = &bundle.records[1];
        assert_eq!(p2.kind, "restart");
        assert_eq!(p2.index, 2);
        assert_eq!(
            p2.before.as_ref().and_then(|s| s.text.as_deref()),
            Some(mem1)
        );
        assert_eq!(p2.after.text.as_deref(), Some(mem2));
        assert!(!p2.facts.files_changed.contains(&"result.txt".to_owned()));
        assert_eq!(p2.facts.files_changed, vec!["MEMENTO.md"]);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn extracts_continuous_execution_v2_archive_including_externalized_artifact() {
        use playtime_core::{GenerationUsage, RequestId, RequestPurpose, RequestScope};
        use playtime_protocol::{
            execution::{
                CaptureIndex, CaptureRef, EffectIntent, KIND as EXEC_V2_KIND, Observation,
                Record as ExecRecord, RequestIdentity,
            },
            observations::{ObservationData, ObservationLocation},
        };

        let dir = temp_dir("continuous-v2");
        let archive = dir.join("run-continuous-v2");
        let base = fixture::two_session().unwrap();
        let run_id = RunId::new("run-continuous-v2").unwrap();

        let mut manifest_val: Value = serde_json::from_slice(base.manifest).unwrap();
        manifest_val["schema_version"] = json!(2);
        manifest_val["run_id"] = json!(run_id.as_str());
        let manifest_bytes = serde_json::to_vec(&manifest_val).unwrap();
        let descriptor = ArchiveDescriptor {
            schema_version: ARCHIVE_SCHEMA_VERSION,
            run_id: run_id.clone(),
            mode: RunMode::Simulation,
            input_manifest: reference(INPUT_MANIFEST_PATH, &manifest_bytes),
        };
        let mut writer = ArchiveWriter::create(
            &archive,
            descriptor,
            &manifest_bytes,
            &base.inputs,
            StorageLimits::default(),
        )
        .unwrap();

        let env = |seq: u64, time: &str, kind: &str, data: Value| -> Vec<u8> {
            let mut b = serde_json::to_vec(&EventEnvelope {
                schema_version: 1,
                run_id: run_id.clone(),
                sequence: NonZeroU64::new(seq).unwrap(),
                time: playtime_core::UtcTime::new(time).unwrap(),
                kind: kind.into(),
                data,
            })
            .unwrap();
            b.push(b'\n');
            b
        };
        let v2_obs = |cseq: u64,
                      elapsed_ms: u64,
                      kind: &str,
                      request: Option<RequestIdentity>,
                      identity: ObservationIdentity,
                      data: ObservationData|
         -> Value {
            serde_json::to_value(ExecRecord::new(Fact::Observation(Observation {
                controller_sequence: NonZeroU64::new(cseq).unwrap(),
                elapsed_ms,
                scope: RequestScope::Run,
                observation_kind: kind.into(),
                identity,
                request,
                data,
            })))
            .unwrap()
        };

        let work_req = RequestIdentity {
            effect_id: NonZeroU64::new(2).unwrap(),
            request_id: RequestId::new("r1").unwrap(),
            call: NonZeroU64::new(1).unwrap(),
            scope: RequestScope::Run,
            purpose: RequestPurpose::Work,
        };
        let comp_req = RequestIdentity {
            effect_id: NonZeroU64::new(3).unwrap(),
            request_id: RequestId::new("r2").unwrap(),
            call: NonZeroU64::new(2).unwrap(),
            scope: RequestScope::Run,
            purpose: RequestPurpose::Compaction,
        };
        let post_req = RequestIdentity {
            effect_id: NonZeroU64::new(4).unwrap(),
            request_id: RequestId::new("r3").unwrap(),
            call: NonZeroU64::new(3).unwrap(),
            scope: RequestScope::Run,
            purpose: RequestPurpose::Work,
        };
        let req_id_obj = |r: &RequestIdentity| ObservationIdentity {
            effect_id: Some(r.effect_id),
            request_id: Some(r.request_id.clone()),
            tool_request_sequence: None,
        };

        // Construct valid execution_v2 admission + settlement + >256 KiB
        // externalized compaction_applied artifact to exercise
        // ArchiveReader::read_content + Observation::resolve end-to-end.
        let init_ws = base
            .inputs
            .iter()
            .find(|i| i.reference.path.as_str() == "inputs/initial-workspace.fixture")
            .unwrap()
            .reference
            .clone();
        let line1 = env(
            1,
            "2026-11-02T17:00:00Z",
            "run_started",
            json!({"mode": "simulation", "input_manifest": reference(INPUT_MANIFEST_PATH, &manifest_bytes)}),
        );
        let line2 = env(
            2,
            "2026-11-02T17:00:00Z",
            EXEC_V2_KIND,
            v2_obs(
                1,
                0,
                "controller_started",
                None,
                ObservationIdentity::default(),
                ObservationData::Inline {
                    value: json!({"mode": "simulation", "parameters": {"limits": {"context_tokens": 65536}}}),
                },
            ),
        );
        let line2b = env(
            3,
            "2026-11-02T17:00:00Z",
            EXEC_V2_KIND,
            serde_json::to_value(ExecRecord::new(Fact::WorkspaceStarted {
                workspace: init_ws,
            }))
            .unwrap(),
        );
        let line3 = env(
            4,
            "2026-11-02T17:00:01Z",
            EXEC_V2_KIND,
            v2_obs(
                2,
                1000,
                "model_request",
                Some(work_req.clone()),
                req_id_obj(&work_req),
                ObservationData::Inline {
                    value: json!({
                        "request_id": "r1",
                        "call": 1,
                        "purpose": "work",
                        "context_input_bound": 24000,
                        "messages": [
                            {"role": "system", "content": "Work inside /work."},
                            {"role": "user", "content": "Investigate continuous compaction."}
                        ]
                    }),
                },
            ),
        );
        let r1_loc = ObservationLocation {
            controller_sequence: NonZeroU64::new(2).unwrap(),
            archive_sequence: NonZeroU64::new(4).unwrap(),
            record_sha256: crate::sha256(&line3),
        };
        let line4 = env(
            5,
            "2026-11-02T17:00:01Z",
            EXEC_V2_KIND,
            serde_json::to_value(ExecRecord::new(Fact::EffectIntent(EffectIntent {
                effect_id: work_req.effect_id,
                effect_kind: "model".into(),
                request: Some(work_req.clone()),
                tool_request_sequence: None,
                maximum_tokens: NonZeroU64::new(4096),
                deadline_ms: 60_000,
                sources: vec![r1_loc.clone()],
            })))
            .unwrap(),
        );
        let line5 = env(
            6,
            "2026-11-02T17:00:05Z",
            EXEC_V2_KIND,
            v2_obs(
                3,
                5000,
                "model_response",
                Some(work_req.clone()),
                req_id_obj(&work_req),
                ObservationData::Inline {
                    value: json!({"call": 1, "response": {"done": true, "prompt_tokens": 23500, "generated_tokens": 120, "message": {"role": "assistant", "content": "Working."}}}),
                },
            ),
        );
        let line6 = env(
            7,
            "2026-11-02T17:00:05Z",
            EXEC_V2_KIND,
            serde_json::to_value(ExecRecord::new(Fact::RequestSettled {
                request: work_req.clone(),
                usage: GenerationUsage::Known {
                    generated_tokens: 120,
                },
            }))
            .unwrap(),
        );

        let line7 = env(
            8,
            "2026-11-02T17:01:00Z",
            EXEC_V2_KIND,
            v2_obs(
                4,
                60_000,
                "compaction_planned",
                None,
                ObservationIdentity::default(),
                ObservationData::Inline {
                    value: json!({
                        "ordinal": 1,
                        "source_requests": ["r1"],
                        "retained_requests": [],
                        "previous_summary": null,
                        "previous_summary_request": null,
                        "before_messages": [],
                        "input_bound": 24000,
                        "estimate_basis": "calibrated_bytes",
                        "projected_tokens": 28000,
                        "summary_input_bound": 9000,
                        "summary_estimate_basis": "calibrated_bytes",
                        "evidence": {
                            "schema_version": 1,
                            "plan": null,
                            "requests": [{"request_id": "r1", "purpose": "work", "observation": r1_loc}]
                        }
                    }),
                },
            ),
        );
        let plan_loc = ObservationLocation {
            controller_sequence: NonZeroU64::new(4).unwrap(),
            archive_sequence: NonZeroU64::new(8).unwrap(),
            record_sha256: crate::sha256(&line7),
        };

        let line8 = env(
            9,
            "2026-11-02T17:01:01Z",
            EXEC_V2_KIND,
            v2_obs(
                5,
                61_000,
                "model_request",
                Some(comp_req.clone()),
                req_id_obj(&comp_req),
                ObservationData::Inline {
                    value: json!({"request_id": "r2", "call": 2, "purpose": "compaction", "context_input_bound": 9000, "messages": []}),
                },
            ),
        );
        let r2_loc = ObservationLocation {
            controller_sequence: NonZeroU64::new(5).unwrap(),
            archive_sequence: NonZeroU64::new(9).unwrap(),
            record_sha256: crate::sha256(&line8),
        };
        let line9 = env(
            10,
            "2026-11-02T17:01:01Z",
            EXEC_V2_KIND,
            serde_json::to_value(ExecRecord::new(Fact::EffectIntent(EffectIntent {
                effect_id: comp_req.effect_id,
                effect_kind: "model".into(),
                request: Some(comp_req.clone()),
                tool_request_sequence: None,
                maximum_tokens: NonZeroU64::new(4096),
                deadline_ms: 120_000,
                sources: vec![r2_loc.clone()],
            })))
            .unwrap(),
        );
        let applied_summary = "Summarized work and preserved big note.";
        let line10 = env(
            11,
            "2026-11-02T17:01:10Z",
            EXEC_V2_KIND,
            v2_obs(
                6,
                70_000,
                "model_response",
                Some(comp_req.clone()),
                req_id_obj(&comp_req),
                ObservationData::Inline {
                    value: json!({"call": 2, "response": {"done": true, "prompt_tokens": 8800, "generated_tokens": 310, "message": {"role": "assistant", "content": applied_summary}}}),
                },
            ),
        );
        let line11 = env(
            12,
            "2026-11-02T17:01:10Z",
            EXEC_V2_KIND,
            serde_json::to_value(ExecRecord::new(Fact::RequestSettled {
                request: comp_req.clone(),
                usage: GenerationUsage::Known {
                    generated_tokens: 310,
                },
            }))
            .unwrap(),
        );

        let big_note = "x".repeat(270 * 1024);
        let applied_value = json!({
            "ordinal": 1,
            "summary_request_id": "r2",
            "summary": applied_summary,
            "input_bound": 7500,
            "estimate_basis": "calibrated_bytes",
            "input_bytes": 280_000,
            "projected_tokens": 9500,
            "before_progress_input_bytes": 320_000,
            "messages": [
                {"role": "system", "content": "Work inside /work."},
                {"role": "user", "content": "Investigate continuous compaction."},
                {"role": "assistant", "content": format!("{}{applied_summary}", playtime_protocol::pair_record::PLAYTIME_SUMMARY_PREFIX)},
                {"role": "tool", "tool_name": "read_file", "content": big_note}
            ],
            "evidence": {
                "schema_version": 1,
                "plan": plan_loc,
                "requests": [{"request_id": "r2", "purpose": "compaction", "observation": r2_loc}]
            }
        });
        let applied_bytes = serde_json::to_vec(&applied_value).unwrap();
        assert!(applied_bytes.len() > playtime_protocol::observations::INLINE_OBSERVATION_BYTES);
        let applied_ref = reference("artifacts/obs-compaction-applied.json", &applied_bytes);
        writer
            .publish_artifact(&applied_ref, &applied_bytes)
            .unwrap();

        let line12 = env(
            13,
            "2026-11-02T17:01:10Z",
            EXEC_V2_KIND,
            v2_obs(
                7,
                70_000,
                "compaction_applied",
                Some(comp_req.clone()),
                req_id_obj(&comp_req),
                ObservationData::Artifact {
                    content: applied_ref,
                },
            ),
        );
        let line13 = env(
            14,
            "2026-11-02T17:01:11Z",
            EXEC_V2_KIND,
            v2_obs(
                8,
                71_000,
                "model_request",
                Some(post_req.clone()),
                req_id_obj(&post_req),
                ObservationData::Inline {
                    value: json!({"request_id": "r3", "call": 3, "purpose": "work", "context_input_bound": 7500, "messages": []}),
                },
            ),
        );
        let r3_loc = ObservationLocation {
            controller_sequence: NonZeroU64::new(8).unwrap(),
            archive_sequence: NonZeroU64::new(14).unwrap(),
            record_sha256: crate::sha256(&line13),
        };
        let line14 = env(
            15,
            "2026-11-02T17:01:11Z",
            EXEC_V2_KIND,
            serde_json::to_value(ExecRecord::new(Fact::EffectIntent(EffectIntent {
                effect_id: post_req.effect_id,
                effect_kind: "model".into(),
                request: Some(post_req.clone()),
                tool_request_sequence: None,
                maximum_tokens: NonZeroU64::new(4096),
                deadline_ms: 130_000,
                sources: vec![r3_loc],
            })))
            .unwrap(),
        );
        let line15 = env(
            16,
            "2026-11-02T17:01:15Z",
            EXEC_V2_KIND,
            v2_obs(
                9,
                75_000,
                "model_response",
                Some(post_req.clone()),
                req_id_obj(&post_req),
                ObservationData::Inline {
                    value: json!({"call": 3, "response": {"done": true, "prompt_tokens": 7100, "generated_tokens": 50, "message": {"role": "assistant", "content": "Continued."}}}),
                },
            ),
        );
        let line16 = env(
            17,
            "2026-11-02T17:01:15Z",
            EXEC_V2_KIND,
            serde_json::to_value(ExecRecord::new(Fact::RequestSettled {
                request: post_req.clone(),
                usage: GenerationUsage::Known {
                    generated_tokens: 50,
                },
            }))
            .unwrap(),
        );
        let cap_ws_bytes = b"final-ws";
        let cap_ws_ref = reference("artifacts/final/workspace.tar", cap_ws_bytes);
        let cap_map_bytes = serde_json::to_vec(&ObservationSourceMap {
            schema_version: 1,
            run_id: run_id.clone(),
            entries: vec![],
        })
        .unwrap();
        let cap_map_ref = reference("artifacts/final/source-map.json", &cap_map_bytes);
        let cap_idx = CaptureIndex {
            schema_version: 2,
            run_id: run_id.clone(),
            workspace: cap_ws_ref.clone(),
            files: vec![],
            source_map: cap_map_ref.clone(),
        };
        let cap_idx_bytes = serde_json::to_vec(&cap_idx).unwrap();
        let cap_idx_ref = reference("artifacts/final/capture-index-v2.json", &cap_idx_bytes);
        for (r, b) in [
            (&cap_ws_ref, cap_ws_bytes.as_slice()),
            (&cap_map_ref, cap_map_bytes.as_slice()),
            (&cap_idx_ref, cap_idx_bytes.as_slice()),
        ] {
            writer.publish_artifact(r, b).unwrap();
        }
        let capture = CaptureRef {
            workspace: cap_ws_ref,
            index: cap_idx_ref,
        };
        let line17 = env(
            18,
            "2026-11-02T17:01:15Z",
            EXEC_V2_KIND,
            serde_json::to_value(ExecRecord::new(Fact::CapturePublished {
                capture: capture.clone(),
            }))
            .unwrap(),
        );
        let line18 = env(
            19,
            "2026-11-02T17:01:16Z",
            EXEC_V2_KIND,
            serde_json::to_value(ExecRecord::new(Fact::RunFinished {
                reason: playtime_core::StopReason::AgentFinished,
                usage: playtime_protocol::v1::UsageSummary {
                    known_generated_tokens: 480,
                    unknown_reserved_tokens: 0,
                    unknown_requests: 0,
                    budget_charged_tokens: 480,
                    usage_complete: true,
                },
                cleanup: playtime_protocol::events::CleanupOutcome::Complete,
                last_capture: Some(capture),
            }))
            .unwrap(),
        );

        let lines = [
            line1, line2, line2b, line3, line4, line5, line6, line7, line8, line9, line10, line11,
            line12, line13, line14, line15, line16, line17, line18,
        ];
        let slices: Vec<&[u8]> = lines.iter().map(Vec::as_slice).collect();
        writer.append(&slices, BatchClass::Finalization).unwrap();
        drop(writer);

        let bundle = extract_archive(&archive).unwrap();
        assert_eq!(bundle.records.len(), 1);
        let rec = &bundle.records[0];
        assert_eq!(rec.kind, "compaction");
        assert_eq!(
            rec.source.agent.as_deref(),
            Some("continuous_compaction_v1")
        );
        assert_eq!(rec.after.text.as_deref(), Some(applied_summary));
        assert_eq!(rec.context.before_tokens, Some(23_500));
        assert_eq!(rec.context.after_tokens, Some(7_100));
        assert_eq!(rec.context.summary_request.input_tokens, Some(8_800));
        assert_eq!(rec.context.summary_request.output_tokens, Some(310));
        assert_eq!(rec.kept.counts.get("tool_outputs"), Some(&1));
        assert_eq!(rec.kept.counts.get("user_messages"), Some(&1));
        assert_eq!(rec.kept.messages.len(), 1);

        let _ = fs::remove_dir_all(&dir);
    }
}
