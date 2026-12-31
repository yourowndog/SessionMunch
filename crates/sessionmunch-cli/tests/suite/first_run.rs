//! What a new user does first: install the bare binary, connect an agent, work
//! in one session, and pick it up in the next.

#![cfg(unix)]

/// Runs a real server.
mod slow {
    use std::fs::{self, File};
    use std::io::Write as _;
    use std::path::{Path, PathBuf};
    use std::process::{Child, Command, Stdio};
    use std::thread;
    use std::time::{Duration, Instant};

    use serde_json::{Value, json};
    use tempfile::TempDir;

    struct Install {
        root: TempDir,
        server: Option<(Child, String)>,
    }

    impl Drop for Install {
        fn drop(&mut self) {
            if let Some((server, _)) = &mut self.server {
                let _ = server.kill();
                let _ = server.wait();
            }
        }
    }

    impl Install {
        /// Exactly what `install.sh` leaves behind: one file on disk.
        fn new() -> Self {
            let root = TempDir::new().unwrap();
            fs::create_dir_all(root.path().join("bin")).unwrap();
            fs::create_dir_all(root.path().join("home")).unwrap();
            fs::create_dir_all(root.path().join("project")).unwrap();
            fs::copy(
                env!("CARGO_BIN_EXE_sessionmunch"),
                root.path().join("bin/sessionmunch"),
            )
            .unwrap();
            Self { root, server: None }
        }

        fn path(&self, name: &str) -> PathBuf {
            self.root.path().join(name)
        }

        fn command(&self, program: impl AsRef<std::ffi::OsStr>) -> Command {
            let mut command = Command::new(program);
            command
                .current_dir(self.path("project"))
                .env_clear()
                .env("PATH", "/usr/bin:/bin")
                .env("HOME", self.path("home"))
                .env("SESSIONMUNCH_DATA_DIR", self.path("data"))
                .env("SESSIONMUNCH_EMBEDDING_PROVIDER", "none");
            command
        }

        fn run(&self, args: &[&str]) -> String {
            let mut command = self.command(self.path("bin/sessionmunch"));
            if let Some((_, url)) = &self.server {
                command.env("SESSIONMUNCH_SERVER_URL", url);
            }
            let output = command.args(args).output().unwrap();
            assert!(
                output.status.success(),
                "`sessionmunch {}` failed: {}",
                args.join(" "),
                String::from_utf8_lossy(&output.stderr)
            );
            String::from_utf8(output.stdout).unwrap()
        }

        fn serve(&mut self) {
            let log = self.path("serve.log");
            let server = self
                .command(self.path("bin/sessionmunch"))
                .args(["serve", "--transport", "http", "--bind", "127.0.0.1:0"])
                .env("NO_COLOR", "1")
                .stdout(File::create(&log).unwrap())
                .stderr(File::options().append(true).open(&log).unwrap())
                .spawn()
                .unwrap();
            self.server = Some((server, String::new()));
            let address = wait_for("the server to listen", || {
                let text = strip_ansi(&fs::read_to_string(&log).unwrap());
                let ready = text.lines().find(|line| line.contains("server ready"))?;
                let (_, rest) = ready.split_once("local_addr=")?;
                Some(rest.split_whitespace().next()?.to_owned())
            });
            self.server.as_mut().unwrap().1 = format!("http://{address}");
        }

        /// Fire a hook the way Claude Code does: the command `install-hooks`
        /// wrote to its settings, with the event on stdin.
        fn hook(&self, session: &str, event: &str, mut payload: Value) -> String {
            let settings = fs::read_to_string(self.path("home/.claude/settings.json")).unwrap();
            let settings: Value = serde_json::from_str(&settings).unwrap();
            let hook = &settings["hooks"][event][0]["hooks"][0]["command"];
            payload["session_id"] = json!(session);
            payload["cwd"] = json!(self.path("project"));
            payload["hook_event_name"] = json!(event);
            let mut child = self
                .command("sh")
                .arg("-c")
                .arg(hook.as_str().unwrap_or_else(|| panic!("no {event} hook")))
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .spawn()
                .unwrap();
            let mut stdin = child.stdin.take().unwrap();
            stdin.write_all(payload.to_string().as_bytes()).unwrap();
            drop(stdin);
            let output = child.wait_with_output().unwrap();
            assert!(output.status.success(), "{event} hook failed");
            String::from_utf8(output.stdout).unwrap()
        }
    }

    fn wait_for<T>(what: &str, mut ready: impl FnMut() -> Option<T>) -> T {
        let deadline = Instant::now() + Duration::from_secs(30);
        while Instant::now() < deadline {
            if let Some(value) = ready() {
                return value;
            }
            thread::sleep(Duration::from_millis(50));
        }
        panic!("timed out waiting for {what}");
    }

    fn strip_ansi(text: &str) -> String {
        let mut out = String::new();
        let mut chars = text.chars();
        while let Some(c) = chars.next() {
            if c == '\u{1b}' {
                chars.by_ref().find(char::is_ascii_alphabetic);
            } else {
                out.push(c);
            }
        }
        out
    }

    fn files_containing(dir: &Path, needle: &str) -> Vec<PathBuf> {
        let mut found = Vec::new();
        for entry in fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                found.extend(files_containing(&path, needle));
            } else if fs::read(&path)
                .unwrap()
                .windows(needle.len())
                .any(|window| window == needle.as_bytes())
            {
                found.push(path);
            }
        }
        found
    }

    #[test]
    fn a_new_user_can_record_search_and_resume() {
        let mut install = Install::new();
        install.run(&["init"]);
        install.serve();
        let url = install.server.as_ref().unwrap().1.clone();
        install.run(&["install-mcp", "--client", "claude-code", "--apply"]);
        for agent in ["claude-code", "codex", "cursor", "gemini-cli"] {
            install.run(&[
                "install-hooks",
                "--agent",
                agent,
                "--server-url",
                &url,
                "--apply",
            ]);
        }

        let first = "11111111-1111-4111-8111-111111111111";
        install.hook(first, "SessionStart", json!({"source": "startup"}));
        install.hook(
            first,
            "UserPromptSubmit",
            json!({"prompt": "Fix the zebracache timeout"}),
        );
        install.hook(
            first,
            "PostToolUse",
            json!({
                "tool_name": "Bash",
                "tool_input": {"command": "cat settings.json"},
                "tool_response": {"stdout": "{\"password\": \"Fake-pw-quokka\"}"}
            }),
        );
        install.hook(first, "SessionEnd", json!({"reason": "exit"}));

        wait_for("the session to become searchable", || {
            install
                .run(&["search", "zebracache"])
                .contains(first)
                .then_some(())
        });
        assert!(
            !files_containing(&install.path("data"), "cat settings.json").is_empty(),
            "the command must be recorded"
        );
        assert_eq!(
            files_containing(&install.path("data"), "Fake-pw-quokka"),
            Vec::<PathBuf>::new(),
            "the password must not be on disk anywhere"
        );

        let second = "22222222-2222-4222-8222-222222222222";
        let context = install.hook(second, "SessionStart", json!({"source": "startup"}));
        assert!(
            context.contains("Fix the zebracache timeout"),
            "the next session must be told what was in progress, got: {context}"
        );
    }
}
