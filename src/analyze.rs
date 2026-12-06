//! Run the same CommonJS analysis engine used by the checkout command.
use std::ffi::OsString;
use std::path::PathBuf;
use std::process::Command;

use anyhow::{Context, Result, bail};
use clap::Args;

#[derive(Args)]
#[command(group(clap::ArgGroup::new("input").args(["request", "jsonl", "comment_request_file"])))]
pub struct AnalyzeArgs {
    /// Path to a plain or gzip-compressed graph capture.
    #[arg(long)]
    graph: PathBuf,
    /// One JSON request. When omitted, read the request from standard input.
    #[arg(long)]
    request: Option<OsString>,
    /// Read and answer one JSON request per line.
    #[arg(long)]
    jsonl: bool,
    /// Read one comment request from this file.
    #[arg(long)]
    comment_request_file: Option<PathBuf>,
    /// Explicit provider configuration for comment embeddings.
    #[arg(long)]
    comment_provider: Option<PathBuf>,
}

macro_rules! analysis_modules {
    ($($file:literal),+ $(,)?) => {
        &[$(($file, include_str!($file))),+]
    };
}

const MODULES: &[(&str, &str)] = analysis_modules![
    "analysis-api.js",
    "analysis-evidence.js",
    "execution-flow.js",
    "execution-model.js",
    "architecture-organization.js",
    "call-graph.js",
    "call-paths.js",
    "supply-chain.js",
    "entry-effects.js",
    "advisory-exposure.js",
    "revision-comparison.js",
    "analysis-snapshot.js",
    "test-candidates.js",
    "performance-measurements.js",
    "comment-search.js",
    "program-queries.js",
    "failure-obligations.js",
    "guard-obligations.js",
    "resource-risks.js",
    "value-flow.js",
];

pub fn run(args: AnalyzeArgs) -> Result<()> {
    let version = Command::new("node")
        .arg("--version")
        .output()
        .context("analyze requires Node.js 22 or later on PATH")?;
    let major = std::str::from_utf8(&version.stdout)
        .ok()
        .and_then(|output| output.trim().strip_prefix('v'))
        .and_then(|version| version.split('.').next())
        .and_then(|major| major.parse::<u16>().ok());
    if !version.status.success() || !major.is_some_and(|major| major >= 22) {
        bail!("analyze requires Node.js 22 or later on PATH");
    }

    let dir = tempfile::Builder::new()
        .prefix("build-graph-analysis-")
        .tempdir()?;
    let modules = dir.path().join("src");
    let scripts = dir.path().join("scripts");
    std::fs::create_dir(&modules)?;
    std::fs::create_dir(&scripts)?;
    for (name, source) in MODULES {
        std::fs::write(modules.join(name), source)?;
    }
    let script = scripts.join("query-analysis.cjs");
    std::fs::write(&script, include_str!("../scripts/query-analysis.cjs"))?;

    let mut node = Command::new("node");
    node.arg(script).arg("--graph").arg(args.graph);
    if let Some(request) = args.request {
        node.arg("--request").arg(request);
    }
    if args.jsonl {
        node.arg("--jsonl");
    }
    if let Some(file) = args.comment_request_file {
        node.arg("--comment-request-file").arg(file);
    }
    if let Some(provider) = args.comment_provider {
        node.arg("--comment-provider").arg(provider);
    }
    let status = node.status().context("running the local analysis engine")?;
    drop(dir);
    if !status.success() {
        std::process::exit(status.code().unwrap_or(1));
    }
    Ok(())
}
