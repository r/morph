//! Harness input and machine-readable acknowledgments for recorded sessions.
use anyhow::{bail, Context, Result};
use morph_core::{record::session_receipt as receipt, ConversationMessage, Hash, Store};
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

pub(crate) struct Options {
    pub model_name: Option<String>,
    pub agent_id: Option<String>,
    pub source: morph_core::capture::SourceIds,
    pub json: bool,
}

#[derive(Deserialize)]
#[serde(untagged, deny_unknown_fields)]
enum Input {
    Messages(Vec<ConversationMessage>),
    Session {
        messages: Vec<ConversationMessage>,
        #[serde(default)]
        parameters: BTreeMap<String, Value>,
    },
}

pub(crate) fn record(
    verbose: bool,
    prompt: Option<String>,
    response: Option<String>,
    messages: Option<String>,
    options: Options,
) -> Result<()> {
    let (root, store) = crate::get_store(verbose)?;
    let model = options.model_name.as_deref();
    let agent = options.agent_id.as_deref();
    let (messages, parameters) = if let Some(data) = messages {
        let input: Input = if data == "-" {
            serde_json::from_reader(std::io::stdin().lock())
        } else {
            serde_json::from_str(&data)
        }
        .context("invalid --messages JSON. Each message accepts role, content, timestamp and metadata. Put tool fields in metadata.")?;
        match input {
            Input::Messages(messages) => (messages, BTreeMap::new()),
            Input::Session {
                messages,
                parameters,
            } => (messages, parameters),
        }
    } else {
        (
            morph_core::record::prompt_response(
                &prompt.unwrap_or_default(),
                &response.unwrap_or_default(),
            ),
            BTreeMap::new(),
        )
    };
    let record = morph_core::capture::submit(
        &store,
        &root.join(".morph"),
        &messages,
        model,
        agent,
        parameters,
        options.source,
    )?;
    if options.json {
        println!("{}", record.receipt(&store)?);
    } else {
        println!("{}", record.run);
    }
    Ok(())
}

fn queue(store: &dyn Store, root: &Path, hash: Hash, json: bool) -> Result<()> {
    let ack = json.then(|| receipt(store, hash, true)).transpose()?;
    morph_core::capture::append_pending_session(&root.join(".morph"), &hash)?;
    if let Some(ack) = ack {
        println!("{ack}");
    } else {
        println!("{hash}");
    }
    Ok(())
}

pub(crate) fn import(
    verbose: bool,
    run_file: PathBuf,
    trace: Option<PathBuf>,
    artifacts: Vec<PathBuf>,
    json: bool,
    jsonl: bool,
    suite_native: bool,
) -> Result<()> {
    let (root, store) = crate::get_store(verbose)?;
    if jsonl
        || suite_native
        || run_file == Path::new("-")
        || (run_file.extension().is_some_and(|e| e == "jsonl") && !run_file.is_dir())
    {
        if trace.is_some() || !artifacts.is_empty() {
            bail!("--trace and --artifact are only valid with a single run file");
        }
        let store = morph_core::FsStore::from_store_version(&root.join(".morph"))?;
        let input: Box<dyn std::io::BufRead> = if run_file == Path::new("-") {
            Box::new(std::io::stdin().lock())
        } else {
            let file = std::fs::File::open(&run_file)
                .with_context(|| format!("opening {}", run_file.display()))?;
            Box::new(std::io::BufReader::new(file))
        };
        let (hashes, mut report) = if suite_native {
            (
                morph_core::interchange::import_suite(&store, input)?,
                json!({"format":"suite-trace"}),
            )
        } else {
            let result = morph_core::interchange::import(&store, input)?;
            (
                result.runs,
                json!({"format":"morph-sessions","content":result.content}),
            )
        };
        if json {
            let runs: Vec<_> = hashes
                .iter()
                .map(|h| receipt(&store, *h, false))
                .collect::<Result<_, _>>()?;
            report["runs"] = runs.into();
            println!("{report}");
        } else {
            if report["content"] == "metadata" {
                eprintln!("Imported sizes only. Content was withheld.");
            }
            for h in hashes {
                println!("{h}");
            }
        }
        return Ok(());
    }
    let run = root.join(run_file);
    if run.is_dir() {
        if trace.is_some() || !artifacts.is_empty() {
            bail!("--trace and --artifact are only valid with a single run file");
        }
        return import_folder(&store, &run, json);
    }
    let trace = trace.map(|p| root.join(p));
    let paths: Vec<_> = artifacts.iter().map(|p| root.join(p)).collect();
    let refs: Vec<_> = paths.iter().map(|p| p.as_path()).collect();
    let hash = morph_core::record_run(&store, &run, trace.as_deref(), &refs)?;
    queue(&store, &root, hash, json)
}

#[derive(Deserialize)]
struct Export {
    format: String,
    made_by: String,
    content: bool,
    runs: Vec<Turn>,
}

#[derive(Deserialize)]
struct Turn {
    run: String,
    trace: String,
    events: usize,
}

/// The manifest is data. Never execute its "fill" strings, follow links,
/// or read outside the flat directory the caller supplied.
fn member(dir: &Path, name: &str) -> Result<PathBuf> {
    let path = dir.join(name);
    if Path::new(name).file_name() != Some(name.as_ref()) || !path.symlink_metadata()?.is_file() {
        bail!("expected a regular file in the export directory: {name:?}");
    }
    Ok(path)
}

fn import_folder(store: &dyn Store, dir: &Path, json: bool) -> Result<()> {
    let index: Export = serde_json::from_slice(&std::fs::read(member(dir, "index.json")?)?)
        .context("invalid Suite export index")?;
    if index.format != "morph" || index.made_by != "suite-trace" {
        bail!("expected a Suite trace export in morph format");
    }
    let mut runs = Vec::new();
    for turn in index.runs {
        let run = member(dir, &turn.run)?;
        let trace = member(dir, &turn.trace)?;
        let hash = morph_core::record::record_run_checked(
            store,
            &run,
            Some(&trace),
            &[],
            Some(turn.events),
        )
        .with_context(|| format!("importing {}", turn.run))?;
        runs.push(hash);
    }
    if json {
        let receipts: Vec<_> = runs
            .into_iter()
            .map(|h| receipt(store, h, false))
            .collect::<Result<_, _>>()?;
        println!("{}", json!({"content": index.content, "runs": receipts}));
    } else {
        if !index.content {
            eprintln!("Export contains sizes only. Prompt and tool text was withheld.");
        }
        for hash in runs {
            println!("{hash}");
        }
    }
    Ok(())
}

pub(crate) fn status(verbose: bool, run: Option<String>, json: bool) -> Result<()> {
    let (root, store) = crate::get_store(verbose)?;
    let run = run
        .as_deref()
        .map(|s| crate::resolve_obj_hash(store.as_ref(), s))
        .transpose()?;
    let state = morph_core::capture::session_status(store.as_ref(), &root.join(".morph"), run)?;
    if json {
        crate::print_json(&state)?;
        return Ok(());
    }
    fn describe(row: &Value) {
        let run = row["run"].as_str().unwrap_or("?");
        let capture = row["capture"]["status"].as_str().unwrap_or("unknown");
        print!("{run}  {capture}");
        if let Some(sha) = row["reserved_for"].as_str() {
            print!("  reserved for {sha}");
        } else if row["queued"] == true {
            print!("  pending");
        }
        if row["unavailable"] == true {
            print!("  unavailable");
        }
        println!();
    }
    if let Some(list) = state["pending"].as_array() {
        if list.is_empty() {
            println!("No pending sessions.");
        }
        for row in list {
            describe(row);
        }
    } else {
        describe(&state);
        for c in state["commits"].as_array().into_iter().flatten() {
            print!("  commit {}", c["hash"].as_str().unwrap_or("?"));
            if let Some(sha) = c["git_sha"].as_str() {
                print!("  git {sha}");
            }
            println!();
        }
        if let Some(sha) = state["reserved_for"]
            .as_str()
            .filter(|s| !s.starts_with("morph:"))
        {
            println!(
                "Run morph reference-sync on the branch containing {sha} to retry the mirror."
            );
        }
    }
    Ok(())
}

pub(crate) fn selection(
    store: &dyn Store,
    sessions: &[String],
    none: bool,
) -> Result<Option<Vec<Hash>>> {
    if none {
        return Ok(Some(Vec::new()));
    }
    if !sessions.is_empty() {
        return Ok(Some(
            sessions
                .iter()
                .map(|id| crate::resolve_obj_hash(store, id))
                .collect::<Result<_>>()?,
        ));
    }
    match std::env::var("MORPH_SESSIONS") {
        Ok(value) if value == "none" => Ok(Some(Vec::new())),
        Ok(value) => Ok(Some(
            value
                .split(',')
                .map(|s| crate::resolve_obj_hash(store, s))
                .collect::<Result<_>>()?,
        )),
        Err(std::env::VarError::NotPresent) => Ok(None),
        Err(e) => Err(e.into()),
    }
}

pub(crate) fn export(
    verbose: bool,
    runs: Vec<String>,
    all: bool,
    metadata_only: bool,
    output: Option<&Path>,
) -> Result<()> {
    use morph_core::interchange::{self, Content};
    let (root, _) = crate::get_store(verbose)?;
    let dir = root.join(".morph");
    let store = morph_core::FsStore::from_store_version(&dir)?;
    let hashes = if all {
        let mut hashes = morph_core::record::list_sessions(&store, &dir)?;
        hashes.reverse();
        hashes
    } else {
        runs.iter()
            .map(|s| crate::resolve_obj_hash(&store, s))
            .collect::<Result<_>>()?
    };
    let policy = if metadata_only {
        Content::Metadata
    } else {
        Content::Full
    };
    if let Some(path) = output.filter(|p| *p != Path::new("-")) {
        interchange::export_file(&store, &hashes, policy, path)?;
    } else {
        interchange::export(&store, &hashes, policy, std::io::stdout().lock())?;
    }
    Ok(())
}

pub(crate) fn events(
    verbose: bool,
    run: &str,
    offset: usize,
    limit: Option<usize>,
    json: bool,
) -> Result<()> {
    use std::io::Write;
    let (root, _) = crate::get_store(verbose)?;
    let store = morph_core::FsStore::from_store_version(&root.join(".morph"))?;
    let hash = crate::resolve_obj_hash(&store, run)?;
    let mut out = std::io::BufWriter::new(std::io::stdout().lock());
    if json {
        write!(out, "{{\"run\":\"{hash}\",\"offset\":{offset},\"events\":[")?;
    }
    let next = morph_core::interchange::events(&store, hash, offset, limit, |index, event| {
        if json && index > offset {
            out.write_all(b",")?;
        }
        serde_json::to_writer(&mut out, &event).map_err(std::io::Error::other)?;
        if !json {
            out.write_all(b"\n")?;
        }
        Ok(())
    })?;
    if json {
        writeln!(out, "],\"next_offset\":{}}}", json!(next))?;
    }
    out.flush()?;
    Ok(())
}

pub(crate) fn sync(
    verbose: bool,
    backfill: bool,
    sessions: &[String],
    file: Option<&Path>,
    json: bool,
) -> Result<()> {
    use morph_core::reference::bindings::{self, Binding, Request};
    let (root, store) = crate::get_store(verbose)?;
    if !morph_core::is_git_working_tree(&root) {
        bail!("morph reference-sync: {} is not a git working tree (no .git/ found). Reference-mode sync needs a git repository alongside the morph one.",root.display());
    }
    let ids;
    let rows: Vec<Binding>;
    let request = if backfill {
        Request::Backfill
    } else if let Some(path) = file {
        rows = if path == Path::new("-") {
            serde_json::from_reader(std::io::stdin().lock())
        } else {
            serde_json::from_reader(std::io::BufReader::new(std::fs::File::open(path)?))
        }
        .context(
            "invalid --bindings JSON. Supply an array of git_sha and sessions rows with full IDs",
        )?;
        Request::Bindings(&rows)
    } else if sessions.is_empty() {
        Request::Latest(None)
    } else {
        ids = selection(store.as_ref(), sessions, false)?;
        Request::Latest(ids.as_deref())
    };
    let report = bindings::sync(
        store.as_ref(),
        &root,
        Some(env!("CARGO_PKG_VERSION")),
        request,
    )?;
    if json {
        return crate::print_json(&report);
    }
    let count = report["created"].as_u64().unwrap_or_default();
    if count == 0 {
        println!("Already up to date.");
    } else {
        let plural = if count == 1 { "commit" } else { "commits" };
        if backfill {
            println!("Synced {count} git {plural}.");
        } else {
            let short = report["git_origin_sha"]
                .as_str()
                .map(morph_core::short_hash_str)
                .unwrap_or("?");
            println!("Synced {count} git {plural} (HEAD {short}).");
        }
    }
    Ok(())
}
