//! Spawn and supervise a real `sessionmunch serve` subprocess for the
//! benchmark. The whole point of the harness is to measure the shipped
//! stack, so nothing here reaches into crates directly: the server is
//! the same binary a user runs, configured for deterministic zero-LLM
//! operation (no consolidation LLM; embedder and reranker only when asked).

use std::net::TcpListener;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};

/// Fixed bearer for the eval server (ephemeral data dir, loopback bind).
pub const EVAL_AUTH_TOKEN: &str = "sessionmunch-eval-token";

/// Server stderr, inside the data dir so `--keep-data-dir` preserves it.
const SERVER_LOG: &str = "eval-server.log";

pub struct EvalServer {
    child: Child,
    pub base_url: String,
    /// Kept for the lifetime of the server unless --keep-data-dir moved it.
    _data_dir: Option<tempfile::TempDir>,
    pub data_dir_path: PathBuf,
}

/// Which embedding configuration the eval server runs with.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum EvalEmbeddings {
    /// Deterministic zero-LLM mode: no embedder at all.
    None,
    /// In-process local embeddings (the shipped local model). The files
    /// must already sit in the given models root; the harness seeds the
    /// server's data dir from there so the server never fetches.
    Local,
}

/// Which reranker the eval server runs with.
#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum)]
pub enum EvalReranker {
    /// Fused order as shipped by default.
    None,
    /// `SESSIONMUNCH_RERANKER=jev`: the in-process term-coverage scorer.
    Jev,
    /// `SESSIONMUNCH_RERANKER=jev-hosted`: the real model. Needs
    /// `OPENROUTER_API_KEY` and sends the public dataset's text out.
    JevHosted,
}

impl EvalServer {
    /// Launch `server_bin` on a free loopback port with a fresh data dir.
    pub async fn launch(
        server_bin: &PathBuf,
        keep_data_dir: bool,
        embeddings: EvalEmbeddings,
        reranker: EvalReranker,
        models_root: Option<&std::path::Path>,
    ) -> Result<Self> {
        let tmp = tempfile::Builder::new()
            .prefix("sessionmunch-eval-")
            .tempdir()
            .context("creating eval data dir")?;
        let data_dir_path = tmp.path().to_path_buf();

        // Reserve a free port; the tiny close-to-bind window is fine for a
        // local benchmark run.
        let port = {
            let l = TcpListener::bind("127.0.0.1:0")?;
            l.local_addr()?.port()
        };
        let bind = format!("127.0.0.1:{port}");

        if embeddings == EvalEmbeddings::Local {
            let src = models_root
                .ok_or_else(|| anyhow::anyhow!("local embeddings need a models root"))?
                .join(sessionmunch_llm::LOCAL_MODEL);
            let dest = data_dir_path
                .join("models")
                .join(sessionmunch_llm::LOCAL_MODEL);
            std::fs::create_dir_all(&dest)?;
            for entry in std::fs::read_dir(&src).context("reading model dir")? {
                let entry = entry?;
                std::fs::copy(entry.path(), dest.join(entry.file_name()))?;
            }
        }
        let mut cmd = Command::new(server_bin);
        cmd.args([
            "serve",
            "--transport",
            "http",
            "--bind",
            &bind,
            "--data-dir",
        ])
        .arg(&data_dir_path)
        .env("SESSIONMUNCH_AUTH_TOKEN", EVAL_AUTH_TOKEN)
        .env("SESSIONMUNCH_CAPTURE_ASSISTANT", "true")
        // No chat LLM in any mode; the embedding and reranker settings
        // select what is under test.
        .env_remove("SESSIONMUNCH_LLM_PROVIDER")
        .env_remove("SESSIONMUNCH_RERANKER")
        .env_remove("OPENAI_API_KEY")
        .env_remove("ANTHROPIC_API_KEY")
        .env_remove("LLM_API_KEY");
        match reranker {
            EvalReranker::None => {}
            EvalReranker::Jev => {
                cmd.env("SESSIONMUNCH_RERANKER", "jev");
            }
            EvalReranker::JevHosted => {
                cmd.env("SESSIONMUNCH_RERANKER", "jev-hosted");
            }
        }
        match embeddings {
            EvalEmbeddings::None => {
                // Explicit: with 2.0's default-on local embeddings, an
                // UNSET provider would start a background model download
                // per spawned server. The baseline must be hermetic.
                cmd.env("SESSIONMUNCH_EMBEDDING_PROVIDER", "none");
            }
            EvalEmbeddings::Local => {
                cmd.env("SESSIONMUNCH_EMBEDDING_PROVIDER", "local");
            }
        }
        // A file, not a pipe: nobody reads the pipe during a run, so a chatty
        // server would fill it and hang the benchmark.
        let log = std::fs::File::create(data_dir_path.join(SERVER_LOG))
            .context("creating eval server log")?;
        let child = cmd
            .stdout(Stdio::null())
            .stderr(log)
            .spawn()
            .with_context(|| format!("spawning {} serve", server_bin.display()))?;

        let base_url = format!("http://{bind}");
        let (guard, data_dir_path) = if keep_data_dir {
            // Persist the tempdir so it survives the run for inspection.
            (None, tmp.keep())
        } else {
            (Some(tmp), data_dir_path)
        };
        let mut server = Self {
            child,
            base_url,
            _data_dir: guard,
            data_dir_path,
        };
        server.wait_ready().await?;
        Ok(server)
    }

    /// Poll until the HTTP surface answers (any status counts as up).
    async fn wait_ready(&mut self) -> Result<()> {
        let client = reqwest::Client::new();
        let deadline = Instant::now() + Duration::from_secs(120);
        loop {
            if let Some(status) = self.child.try_wait()? {
                let err = std::fs::read_to_string(self.data_dir_path.join(SERVER_LOG))
                    .unwrap_or_default();
                bail!("eval server exited during startup ({status}): {err}");
            }
            if client
                .get(format!("{}/", self.base_url))
                .timeout(Duration::from_secs(1))
                .send()
                .await
                .is_ok()
            {
                return Ok(());
            }
            if Instant::now() > deadline {
                bail!(
                    "eval server did not answer on {} within 120s",
                    self.base_url
                );
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    }
}

impl Drop for EvalServer {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}
