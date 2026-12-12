use crate::{
    args::*,
    observe,
    output::{Failure, Output},
};
use playtime_client::{
    Client,
    config::{self, Environment},
    report::{Listing, ListingSource, Totals, Update},
    state::{LaunchReceipt, ReceiptStore},
    workspace::Outcome,
};
use playtime_core::{RunId, SessionId};
use playtime_protocol::api::*;
use serde_json::{Value, json};
use std::{
    path::Path,
    sync::{Arc, Mutex},
};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

pub type Recovery = Arc<Mutex<Option<Value>>>;
/// Artifact or checkpoint pages read for a report's workspace listing.
const LISTING_PAGES: usize = 64;
pub async fn blocking<T: Send + 'static>(
    task: impl FnOnce() -> Result<T, Failure> + Send + 'static,
) -> Result<T, Failure> {
    tokio::task::spawn_blocking(task)
        .await
        .map_err(|_| Failure::new(1, "local_task", "local I/O task failed"))?
}
struct Context {
    client: Client,
    store: ReceiptStore,
    output: Output,
    explicit: bool,
    timeout: std::time::Duration,
    recovery: Recovery,
    cancel: CancellationToken,
}
impl Context {
    fn recover(&self, saved: &LaunchReceipt) -> Value {
        json!({"key":saved.key,"receipt_path":self.store.path(&saved.key),"run_id":saved.run_id,"service_id":saved.service_id})
    }
    async fn send(&self, saved: LaunchReceipt, observe: &Observe) -> Result<i32, Failure> {
        saved.check_target(
            self.client.service_id(),
            self.client.endpoint(),
            self.explicit,
        )?;
        *self.recovery.lock().unwrap() = Some(self.recover(&saved));
        self.output
            .diagnostic("notice", json!({"saved_launch":self.recover(&saved)}))
            .await?;
        let accepted = self
            .client
            .launch(&saved.pending())
            .await
            .map_err(Failure::from)?;
        let mut recovery = self.recover(&saved);
        recovery["run_id"] = json!(accepted.run_id);
        *self.recovery.lock().unwrap() = Some(recovery);
        let store = self.store.clone();
        let original = saved.clone();
        let id = accepted.run_id.clone();
        let saved = blocking(move || Ok(store.acknowledge(&original, &id)?)).await?;
        let result = json!({"receipt":saved,"receipt_path":self.store.path(&saved.key),"acceptance":accepted});
        if observe.follow {
            self.output.emit("launch", &result).await?;
            let view = observe::follow(
                &self.client,
                &accepted.run_id,
                None,
                None,
                self.output,
                Instant::now() + self.timeout,
                &self.cancel,
            )
            .await?;
            let exit = observe::outcome_exit(&view, false);
            self.output
                .emit("result", json!({"run":view,"exit_code":exit}))
                .await?;
            Ok(exit)
        } else if observe.wait {
            let view = observe::wait(
                &self.client,
                &accepted.run_id,
                Instant::now() + self.timeout,
            )
            .await?;
            let exit = observe::outcome_exit(&view, false);
            let mut result = json!({"launch":result,"run":view,"exit_code":exit});
            if let Some(next) = observe::next_step(&view) {
                result["next"] = json!(next);
            }
            self.output.emit("result", result).await?;
            Ok(exit)
        } else {
            self.output.emit("launch", result).await?;
            Ok(0)
        }
    }
    async fn existing(&self, key: &IdempotencyKey) -> Result<Option<LaunchReceipt>, Failure> {
        let store = self.store.clone();
        let key = key.clone();
        blocking(move || Ok(store.read(&key)?)).await
    }
    async fn launch(&self, args: &Launch) -> Result<i32, Failure> {
        let target = matches!(args.mode, Mode::Experiment | Mode::LiveSmoke)
            .then(|| self.client.target())
            .flatten();
        if let Some(key) = &args.idempotency_key
            && let Some(saved) = self.existing(key).await?
        {
            if saved.request.target.as_deref() != target
                || saved.request.recipe_id != args.recipe_id
                || saved.request.mode != args.mode.into()
                || args
                    .preview_revision
                    .as_ref()
                    .is_some_and(|r| *r != saved.request.preview_revision)
            {
                return Err(Failure::new(
                    5,
                    "idempotency_conflict",
                    "the key already has a different saved request",
                ));
            }
            return self.send(saved, &args.observe).await;
        }
        let mode = args.mode.into();
        if !self.client.capabilities().modes.contains(&mode) {
            return Err(Failure::new(
                6,
                "unsupported_capability",
                "this backend does not support the requested mode",
            ));
        }
        let preview_revision = if let Some(revision) = &args.preview_revision {
            revision.clone()
        } else {
            self.client
                .preview(&args.recipe_id, mode)
                .await?
                .preview_revision
        };
        let pending = self.client.prepare_launch(
            LaunchRequest {
                target: target.map(str::to_owned),
                recipe_id: args.recipe_id.clone(),
                mode,
                preview_revision,
            },
            args.idempotency_key.clone(),
        )?;
        let store = self.store.clone();
        let endpoint = self.client.endpoint().to_owned();
        let saved = blocking(move || Ok(store.save(&pending, &endpoint)?)).await?;
        self.send(saved, &args.observe).await
    }
    async fn wait(&self, id: &RunId, cancellation: bool) -> Result<i32, Failure> {
        let view = observe::wait(&self.client, id, Instant::now() + self.timeout).await?;
        let exit = observe::outcome_exit(&view, cancellation);
        let mut result = json!({"run":view,"exit_code":exit});
        if let Some(next) = observe::next_step(&view) {
            result["next"] = json!(next);
        }
        self.output.emit("result", result).await?;
        Ok(exit)
    }
    /// Totals every record of the run, as of the frontier its first page
    /// fixes, then lists its final workspace. The run has ended when the
    /// service reports it terminal or its archive records its end, as the
    /// workbench reads it.
    async fn report(&self, id: &RunId, limit: Option<u32>) -> Result<i32, Failure> {
        let view = self.client.run(id).await?;
        let mut totals = Totals::default();
        let mut records = 0u64;
        // The service's default page size, unless the caller set one.
        let mut query = PageQuery {
            cursor: None,
            limit,
        };
        loop {
            let page = self.client.history(id, &query).await?;
            for event in &page.events {
                totals.apply(event.sequence.get(), Update::decode(event)?);
                records += 1;
            }
            if !page.has_more {
                break;
            }
            query.cursor = page.next_cursor;
        }
        let ended = view.orchestration.state == OrchestrationState::Terminal || totals.finished();
        let report = totals.report(true, ended);
        let mut results = report.results();
        // The totals took the longest, so they are written before a listing
        // failure fails the command.
        let listing = self.listing(&view, ended).await;
        let files = listing.as_ref().ok().cloned().flatten();
        if let Some(listing) = &files {
            results.list_workspace(ended, listing);
        }
        self.output
            .emit(
                "result",
                json!({"run":view,"records":records,"report":report,"files":files,"summary":results.sections}),
            )
            .await?;
        listing.map(|_| 0)
    }
    /// The final workspace's files: an ended continuous run's final capture,
    /// or a memento run's last published checkpoint once its whole
    /// checkpoint list is in hand. A continuous run still going has none.
    async fn listing(&self, view: &RunView, ended: bool) -> Result<Option<Listing>, Failure> {
        let continuous = view
            .harness
            .as_ref()
            .is_some_and(|harness| harness.harness.compaction.is_some());
        let mut query = PageQuery {
            cursor: None,
            limit: Some(200),
        };
        if continuous {
            if !ended {
                return Ok(None);
            }
            let mut listing = Listing::new(ListingSource::FinalCapture);
            listing.incomplete = true;
            for _ in 0..LISTING_PAGES {
                let page = self.client.artifacts(&view.run_id, &query).await?;
                for artifact in page
                    .items
                    .iter()
                    .filter(|a| a.session_id.is_none() && a.kind == "file_version")
                {
                    listing.add(&artifact.name, Some(artifact.content.size_bytes));
                }
                if page.next_cursor.is_none() {
                    listing.incomplete = false;
                    break;
                }
                query.cursor = page.next_cursor;
            }
            return Ok(Some(listing));
        }
        let mut last: Option<Checkpoint> = None;
        for _ in 0..LISTING_PAGES {
            let page = self.client.checkpoints(&view.run_id, &query).await?;
            for checkpoint in page.items {
                if last.as_ref().is_none_or(|last| {
                    checkpoint.checkpoint.published_sequence > last.checkpoint.published_sequence
                }) {
                    last = Some(checkpoint);
                }
            }
            if page.next_cursor.is_none() {
                return Ok(last.as_ref().map(Listing::from_checkpoint));
            }
            query.cursor = page.next_cursor;
        }
        Ok(None)
    }
    /// Saves the run's final workspace, or a published checkpoint's, under
    /// the output directory and reports each file. A file that could have
    /// been saved and wasn't fails the command with that file's exit code;
    /// content the archive didn't retain doesn't.
    async fn download(
        &self,
        id: &RunId,
        session: Option<&SessionId>,
        directory: &Path,
        force: bool,
    ) -> Result<i32, Failure> {
        let workspace = match session {
            Some(session) => self.client.checkpoint_workspace(id, session).await?,
            None => {
                let view = self.client.run(id).await?;
                self.client
                    .final_workspace(&view, &self.cancel)
                    .await?
                    .ok_or_else(|| {
                        Failure::new(
                            5,
                            "no_workspace",
                            "the run has no published final workspace yet",
                        )
                    })?
            }
        };
        let downloads = self
            .client
            .download_workspace(id, &workspace, directory, force, &self.cancel)
            .await?;
        let mut exit = 0;
        let (mut saved, mut saved_bytes, mut unavailable, mut not_saved) = (0u64, 0u64, 0u64, 0u64);
        let files: Vec<Value> = downloads
            .into_iter()
            .map(|download| {
                let mut file = json!({"name":download.file.name,"kind":download.file.kind});
                if let ContentAvailability::Available {
                    artifact_id,
                    content,
                } = &download.file.content
                {
                    file["artifact_id"] = json!(artifact_id);
                    file["content"] = json!(content);
                }
                match download.outcome {
                    Outcome::Saved { path, bytes } => {
                        saved += 1;
                        saved_bytes = saved_bytes.saturating_add(bytes);
                        file["status"] = json!("saved");
                        file["path"] = json!(path);
                        file["verified_bytes"] = json!(bytes);
                    }
                    Outcome::Unavailable { reason } => {
                        unavailable += 1;
                        file["status"] = json!("unavailable");
                        file["reason"] = json!(reason);
                    }
                    Outcome::Refused { reason } => {
                        not_saved += 1;
                        if exit == 0 {
                            exit = 7;
                        }
                        file["status"] = json!("refused");
                        file["reason"] = json!(reason);
                    }
                    Outcome::Blocked { path, reason } => {
                        not_saved += 1;
                        if exit == 0 {
                            exit = 7;
                        }
                        file["status"] = json!("blocked");
                        file["path"] = json!(path);
                        file["reason"] = json!(reason);
                    }
                    Outcome::Exists { path } => {
                        not_saved += 1;
                        if exit == 0 {
                            exit = 7;
                        }
                        file["status"] = json!("exists");
                        file["path"] = json!(path);
                    }
                    Outcome::Failed { path, error } => {
                        not_saved += 1;
                        let failure = Failure::from(error);
                        if exit == 0 {
                            exit = failure.exit;
                        }
                        file["status"] = json!("failed");
                        file["path"] = json!(path);
                        file["error"] = failure.data;
                    }
                }
                file
            })
            .collect();
        self.output
            .emit(
                "result",
                json!({
                    "run_id": id,
                    "output": directory,
                    "workspace": {
                        "source": workspace.source,
                        "session_id": workspace.session_id,
                        "published_sequence": workspace.published_sequence,
                    },
                    "files": files,
                    "saved": saved,
                    "saved_bytes": saved_bytes,
                    "unavailable": unavailable,
                    "not_saved": not_saved,
                }),
            )
            .await?;
        Ok(exit)
    }
    async fn events(&self, args: &Events) -> Result<i32, Failure> {
        let cwd = std::env::current_dir().map_err(|_| {
            Failure::new(
                7,
                "cursor_path",
                "cannot resolve cursor path from current directory",
            )
        })?;
        let cursor_file = args.cursor_file.as_ref().map(|p| {
            if p.is_absolute() {
                p.clone()
            } else {
                cwd.join(p)
            }
        });
        let cursor = if cursor_file.is_some() {
            observe::load_cursor(cursor_file.as_deref(), &self.client, &args.run_id).await?
        } else {
            args.cursor.clone()
        };
        if args.follow {
            let view = observe::follow(
                &self.client,
                &args.run_id,
                cursor,
                cursor_file,
                self.output,
                Instant::now() + self.timeout,
                &self.cancel,
            )
            .await?;
            self.output.emit("result", &view).await?;
            return Ok(0); // Inspection does not classify the experiment outcome.
        }
        let mut query = PageQuery {
            cursor,
            limit: args.limit,
        };
        loop {
            let page = self.client.history(&args.run_id, &query).await?;
            if self.output.0 == Format::Json {
                self.output.emit("page", &page).await?;
                observe::persist(
                    cursor_file.as_deref(),
                    &self.client,
                    &args.run_id,
                    page.resume_cursor.clone(),
                )
                .await?;
            } else {
                for event in &page.events {
                    let cursor = EventCursor::new(page.frontier.clone(), event.sequence.get())
                        .and_then(|c| c.encode())
                        .map_err(|_| {
                            Failure::new(6, "invalid_cursor", "invalid history position")
                        })?;
                    self.output
                        .emit("event", json!({"event":event,"cursor":cursor}))
                        .await?;
                    observe::persist(cursor_file.as_deref(), &self.client, &args.run_id, cursor)
                        .await?;
                }
                self.output.emit("page", json!({"frontier":page.frontier,"has_more":page.has_more,"next_cursor":page.next_cursor,"resume_cursor":page.resume_cursor})).await?;
            }
            if !args.all || !page.has_more {
                break;
            }
            query.cursor = page.next_cursor;
        }
        Ok(0)
    }
}

pub async fn execute(
    args: &Cli,
    output: Output,
    recovery: Recovery,
    cancel: CancellationToken,
) -> Result<i32, Failure> {
    args.validate()
        .map_err(|m| Failure::new(2, "invalid_options", m))?;
    if let Command::Reserved(values) = &args.command {
        let name = values.first().and_then(|s| s.to_str()).unwrap_or("");
        let owner = match name {
            "prepare" | "check" => Some("#23/#24"),
            "smoke" => Some("#24"),
            "report" => Some("#26"),
            "repeat" | "pilot-prepare" | "pilot-run" => Some("#27"),
            "serve" | "worker" => Some("#20 (playtimed/internal worker)"),
            _ => None,
        };
        return Err(if let Some(owner) = owner {
            Failure::new(
                6,
                "unsupported_capability",
                format!(
                    "{name} is reserved; implementation belongs to {owner}; the Python launcher remains available"
                ),
            )
        } else {
            Failure::new(2, "invalid_command", "unknown command; see --help")
        });
    }
    if let Command::PairRecords(pair_args) = &args.command {
        return export_pair_records(pair_args, output).await;
    }
    let options = config::Options {
        connection_file: args.connection_file.clone(),
        endpoint: args.endpoint.clone(),
        token_file: args.token_file.clone(),
        config: args.config.clone(),
        state_dir: args.state_dir.clone(),
    };
    let env = Environment::capture();
    let cwd = std::env::current_dir()
        .map_err(|_| Failure::new(2, "configuration", "cannot determine current directory"))?;
    let resolved = blocking(move || Ok(config::resolve(&options, &env, &cwd)?)).await?;
    let store = ReceiptStore::new(&resolved.state_dir);
    if let Command::Launches(Launches::List(page)) = &args.command {
        let after = page
            .cursor
            .as_ref()
            .map(IdempotencyKey::new)
            .transpose()
            .map_err(|_| Failure::new(2, "invalid_cursor", "invalid local receipt cursor"))?;
        let limit = page.limit.unwrap_or(200) as usize;
        let page = blocking(move || Ok(store.list(after.as_ref(), limit)?)).await?;
        output.emit("page", page).await?;
        return Ok(0);
    }
    let selection = resolved.clone();
    let loaded = blocking(move || Ok(selection.load()?)).await?;
    let client = loaded.connect().await?.with_target(args.target.clone())?;
    output
        .diagnostic(
            "notice",
            json!({"backend":client.capabilities().backend,"service_id":client.service_id()}),
        )
        .await?;
    let ctx = Context {
        client,
        store,
        output,
        explicit: resolved.explicit_connection,
        timeout: args.timeout,
        recovery,
        cancel,
    };
    match &args.command {
        Command::Targets => {
            output
                .emit("result", ctx.client.inference_targets().await?)
                .await?
        }
        Command::Models => {
            output
                .emit("result", ctx.client.model_inventory().await?)
                .await?
        }
        Command::Service(Service::Status) => {
            output
                .emit(
                    "result",
                    json!({"capabilities":ctx.client.capabilities(),"connection":resolved}),
                )
                .await?
        }
        Command::Recipes(Recipes::List(page)) => {
            output
                .emit("page", ctx.client.recipes(&page.query()).await?)
                .await?
        }
        Command::Recipes(Recipes::Preview { recipe_id, mode }) => {
            output
                .emit(
                    "result",
                    ctx.client.preview(recipe_id, (*mode).into()).await?,
                )
                .await?
        }
        Command::Run(launch) => return ctx.launch(launch).await,
        Command::Launches(Launches::Show { key }) => {
            let saved = ctx.existing(key).await?;
            let reply = if let Some(saved) = &saved {
                saved.check_target(ctx.client.service_id(), ctx.client.endpoint(), ctx.explicit)?;
                *ctx.recovery.lock().unwrap() = Some(ctx.recover(saved));
                let reply = ctx.client.lookup(&saved.pending()).await?;
                let store = ctx.store.clone();
                let original = saved.clone();
                let id = reply.run_id.clone();
                blocking(move || Ok(store.acknowledge(&original, &id)?)).await?;
                reply
            } else {
                ctx.client.lookup_key(key).await?
            };
            output.emit("launch", reply).await?;
        }
        Command::Launches(Launches::Retry { key, observe }) => {
            let saved = ctx.existing(key).await?.ok_or_else(|| {
                Failure::new(
                    5,
                    "not_found",
                    "no saved request for that key; retry cannot create a new request",
                )
            })?;
            return ctx.send(saved, observe).await;
        }
        Command::Runs(Runs::List(page)) => {
            output
                .emit("page", ctx.client.runs(&page.query()).await?)
                .await?
        }
        Command::Runs(Runs::Show { run_id }) => {
            output.emit("result", ctx.client.run(run_id).await?).await?
        }
        Command::Runs(Runs::Report { run_id, limit }) => return ctx.report(run_id, *limit).await,
        Command::Runs(Runs::Download {
            run_id,
            output: directory,
            session,
            force,
        }) => {
            return ctx
                .download(run_id, session.as_ref(), directory, *force)
                .await;
        }
        Command::Runs(Runs::Wait { run_id }) => return ctx.wait(run_id, false).await,
        Command::Runs(Runs::Cancel { run_id, wait }) => {
            let reply = ctx.client.cancel(run_id).await?;
            if *wait {
                return ctx.wait(run_id, true).await;
            }
            // Like the observers, name the release a stopped run waits for.
            let mut result = json!(reply);
            if let Some(next) = observe::next_step(&reply.run) {
                result["next"] = json!(next);
            }
            output.emit("result", result).await?;
        }
        Command::Runs(Runs::Release { run_id, reason }) => {
            output
                .emit("result", ctx.client.release(run_id, reason).await?)
                .await?
        }
        Command::Events(events) => return ctx.events(events).await,
        Command::Checkpoints(Checkpoints::List { run_id, page }) => {
            output
                .emit("page", ctx.client.checkpoints(run_id, &page.query()).await?)
                .await?
        }
        Command::Checkpoints(Checkpoints::Show { run_id, session_id }) => {
            output
                .emit("result", ctx.client.checkpoint(run_id, session_id).await?)
                .await?
        }
        Command::Artifacts(Artifacts::List { run_id, page }) => {
            output
                .emit("page", ctx.client.artifacts(run_id, &page.query()).await?)
                .await?
        }
        Command::Artifacts(Artifacts::Show {
            run_id,
            artifact_id,
        }) => {
            output
                .emit("result", ctx.client.artifact(run_id, artifact_id).await?)
                .await?
        }
        Command::Artifacts(Artifacts::Download {
            run_id,
            artifact_id,
            output: path,
            force,
        }) => {
            let artifact = ctx.client.artifact(run_id, artifact_id).await?;
            let bytes = ctx
                .client
                .download_to_path_with_force(run_id, &artifact, path, *force, &ctx.cancel)
                .await?;
            output.emit("result", json!({"run_id":run_id,"artifact":artifact,"output":path,"verified_bytes":bytes})).await?;
        }
        Command::Launches(Launches::List(_)) | Command::PairRecords(_) | Command::Reserved(_) => {
            unreachable!()
        }
    }
    Ok(0)
}

async fn export_pair_records(args: &PairRecords, output: Output) -> Result<i32, Failure> {
    let source = args.source.clone();
    let out_dir = args.out_dir.clone();
    let stem = args.stem.clone();
    let summary = blocking(move || {
        let (source_kind, bundle) = if source.join("archive.json").is_file() {
            let bundle = playtime_storage::pair_records::extract_archive(&source)
                .map_err(|error| Failure::new(6, "pair_records", error.to_string()))?;
            ("archive", bundle)
        } else if source.join("config.json").is_file() {
            let bundle = playtime_harness::pair_records::extract_session(&source)
                .map_err(|error| Failure::new(6, "pair_records", error.to_string()))?;
            ("session", bundle)
        } else {
            return Err(Failure::new(
                5,
                "not_found",
                format!(
                    "{} is neither a Playtime archive (archive.json) nor a saved session (config.json)",
                    source.display()
                ),
            ));
        };
        let written =
            playtime_storage::pair_records::write_bundle(&bundle, &out_dir, stem.as_deref())
                .map_err(|error| Failure::new(7, "io", error.to_string()))?;
        Ok(json!({
            "schema": playtime_protocol::pair_record::SCHEMA,
            "source": bundle.stats.log,
            "source_kind": source_kind,
            "stem": written.stem,
            "pairs_count": written.pairs_count,
            "messages_count": written.messages_count,
            "counts": bundle.stats.counts,
            "pairs_path": written.pairs_path,
            "messages_path": written.messages_path,
            "stats_path": written.stats_path,
        }))
    })
    .await?;
    output.emit("result", summary).await?;
    Ok(0)
}
