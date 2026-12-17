// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! A real Petard stack for one scenario: the sandbox image, run with the branch's own
//! `petard-control`, `petard-host` and entrypoint, the scripted provider opted in, a random
//! host token and the test's signing key. Its surface is mapped to a free loopback port,
//! never 7410 or 7420, and the container is killed when the [`Stack`] is dropped, a failed
//! scenario included.
//!
//! Configuration (all required, so nothing runs against a stack by accident):
//! - `PETARD_E2E_STACK_IMAGE`: the sandbox image (`petard-control:<tag>`).
//! - `PETARD_E2E_STACK_BIN`: a folder holding Linux `petard-control` and `petard-host` built
//!   from this tree (`cargo build -p petard-control -p petard-host`, `target/debug`).
//! - `PETARD_E2E_DOCKER` (optional): the docker program, `docker` by default.

use serde_json::{json, Value};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

/// The ports of a real stack the developer may be running; never mapped here.
const REAL_STACK_PORTS: [u16; 2] = [7410, 7420];

pub struct Stack {
    name: String,
    docker: String,
    url: String,
    token: String,
    /// Holds the signing key's folder for the life of the stack.
    _key_dir: TempDir,
}

/// A folder removed when dropped.
pub struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        static SEQ: AtomicUsize = AtomicUsize::new(0);
        let dir = std::env::temp_dir().join(format!(
            "petard-e2e-stack-{tag}-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("temp dir");
        Self(dir)
    }

    pub fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn required(var: &str) -> String {
    std::env::var(var)
        .ok()
        .filter(|v| !v.trim().is_empty())
        .unwrap_or_else(|| {
            panic!(
            "{var} is not set. The e2e_stack scenarios start a sandbox container; see docs/ci.md \
             (Layer 2) for PETARD_E2E_STACK_IMAGE and PETARD_E2E_STACK_BIN"
        )
        })
}

/// A loopback port nothing listens on right now, away from the real stack's.
fn free_port() -> u16 {
    loop {
        let l = TcpListener::bind("127.0.0.1:0").expect("bind a free port");
        let port = l.local_addr().unwrap().port();
        if !REAL_STACK_PORTS.contains(&port) {
            return port;
        }
    }
}

/// A random hex token from the OS (no clock or pid in it).
fn random_token() -> String {
    let mut bytes = [0u8; 24];
    let mut f = std::fs::File::open("/dev/urandom").expect("/dev/urandom");
    std::io::Read::read_exact(&mut f, &mut bytes).expect("random bytes");
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// The tree whose entrypoint and seccomp profile the stack uses: `CARGO_MANIFEST_DIR` at
/// run time when set (a test binary copied out of the build container), else at build time.
fn repo_root() -> PathBuf {
    std::env::var_os("CARGO_MANIFEST_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(env!("CARGO_MANIFEST_DIR")))
        .join("../..")
}

impl Stack {
    /// Starts the stack and waits until its surface and petard-host answer. The app's
    /// signing key is created in a temporary folder first, and its public key handed to the
    /// container.
    pub fn start() -> Self {
        let image = required("PETARD_E2E_STACK_IMAGE");
        let bin = PathBuf::from(required("PETARD_E2E_STACK_BIN"));
        for exe in ["petard-control", "petard-host"] {
            assert!(
                bin.join(exe).is_file(),
                "{} has no {exe}; build it from this tree first",
                bin.display()
            );
        }
        let docker = std::env::var("PETARD_E2E_DOCKER").unwrap_or_else(|_| "docker".into());
        let key_dir = TempDir::new("key");
        let pubkey = petard_ui::e2e_support::stack_signing_key(key_dir.path())
            .expect("the test signing key");
        let port = free_port();
        let token = random_token();
        let name = format!("petard-e2e-stack-{}-{port}", std::process::id());
        let root = repo_root();
        let entrypoint = root.join("scripts/entrypoint.sh");
        let seccomp = root.join("seccomp/ptrace.json");
        let bin = bin.canonicalize().expect("PETARD_E2E_STACK_BIN");
        let mut cmd = Command::new(&docker);
        cmd.args(["run", "--init", "-d", "--name", &name])
            .args(["-p", &format!("127.0.0.1:{port}:7410")])
            .args(["--memory=2g", "--memory-swap=2g", "--cap-drop", "ALL"])
            .args(["--cap-add", "SYS_PTRACE", "--cap-add", "KILL"])
            .args(["--security-opt", &format!("seccomp={}", seccomp.display())])
            .args(["--security-opt", "no-new-privileges:true"])
            .args(["-v", &format!("{}:/opt/petard-bin:ro", bin.display())])
            // Run with bash, as the image's own entrypoint line does, but this tree's
            // script: a checkout need not keep its executable bit.
            .args([
                "-v",
                &format!("{}:/opt/petard-entrypoint.sh:ro", entrypoint.display()),
            ])
            .args(["--entrypoint", "/bin/bash"])
            .args(["-e", "PETARD_BIN_DIR=/opt/petard-bin"])
            .args(["-e", "PETARD_SCRIPTED_PROVIDER=1"])
            .args(["-e", &format!("PETARD_HUMAN_PUBKEY={pubkey}")])
            // The token's value stays out of the command line: docker reads it from here.
            .args(["-e", "PETARD_HOST_TOKEN"])
            .env("PETARD_HOST_TOKEN", &token)
            .arg(&image)
            .args([
                "-c",
                "mkdir -p /workspace/.cargo /workspace/.petard/tmp \
                 && exec /bin/bash /opt/petard-entrypoint.sh",
            ])
            .stdin(Stdio::null());
        let out = cmd.output().expect("run docker");
        let stack = Self {
            name,
            docker,
            url: format!("http://127.0.0.1:{port}"),
            token,
            _key_dir: key_dir,
        };
        assert!(
            out.status.success(),
            "docker run failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        stack.wait_ready(Duration::from_secs(60));
        stack
    }

    pub fn url(&self) -> String {
        self.url.clone()
    }

    fn wait_ready(&self, limit: Duration) {
        let start = Instant::now();
        let mut last = String::new();
        while start.elapsed() < limit {
            match self.get("/api/host/status") {
                Ok(v) if v.get("status").is_some() => match self.script_get("/test/script") {
                    Ok(_) => return,
                    Err(e) => last = e,
                },
                Ok(v) => last = v.to_string(),
                Err(e) => last = e,
            }
            std::thread::sleep(Duration::from_millis(300));
        }
        panic!(
            "the stack did not come up in {limit:?}: {last}\n{}",
            self.logs()
        );
    }

    /// The container's output, for failure messages.
    pub fn logs(&self) -> String {
        Command::new(&self.docker)
            .args(["logs", "--tail", "80", &self.name])
            .output()
            .map(|o| {
                format!(
                    "{}{}",
                    String::from_utf8_lossy(&o.stdout),
                    String::from_utf8_lossy(&o.stderr)
                )
            })
            .unwrap_or_default()
    }

    fn call(&self, req: ureq::Request, body: Option<&Value>) -> Result<Value, String> {
        let res = match body {
            Some(b) => req.send_json(b.clone()),
            None => req.call(),
        };
        match res {
            Ok(r) => r.into_json::<Value>().map_err(|e| e.to_string()),
            Err(ureq::Error::Status(code, r)) => Err(format!(
                "HTTP {code}: {}",
                r.into_string().unwrap_or_default()
            )),
            Err(e) => Err(e.to_string()),
        }
    }

    fn agent() -> ureq::Agent {
        ureq::AgentBuilder::new()
            .timeout(Duration::from_secs(20))
            .build()
    }

    /// `GET path` on the surface, unauthenticated, as any client.
    pub fn get(&self, path: &str) -> Result<Value, String> {
        self.call(Self::agent().get(&format!("{}{path}", self.url)), None)
    }

    /// A scripted-provider route through control's proxy, with the host token.
    pub fn script_get(&self, path: &str) -> Result<Value, String> {
        let req = Self::agent()
            .get(&format!("{}/api/host{path}", self.url))
            .set("X-Petard-Host-Token", &self.token);
        self.call(req, None)
    }

    pub fn script_post(&self, path: &str, body: Value) -> Result<Value, String> {
        let req = Self::agent()
            .post(&format!("{}/api/host{path}", self.url))
            .set("X-Petard-Host-Token", &self.token);
        self.call(req, Some(&body))
    }

    /// Loads `steps` into the shared queue, strict, with a fresh record of the inputs.
    pub fn load_script(&self, steps: Value) {
        let n = steps.as_array().map(Vec::len).unwrap_or(0);
        let loaded = self
            .script_post(
                "/test/script",
                json!({ "steps": steps, "reset": true, "strict": true, "clear_inputs": true }),
            )
            .unwrap_or_else(|e| panic!("load the script: {e}"));
        assert_eq!(loaded["pending_steps"], n, "{loaded}");
    }

    /// Polls `check` against the stack until it returns `Some`, or panics after `limit`.
    pub fn wait<T>(&self, limit: Duration, what: &str, check: impl Fn(&Self) -> Option<T>) -> T {
        let start = Instant::now();
        loop {
            if let Some(v) = check(self) {
                return v;
            }
            assert!(
                start.elapsed() < limit,
                "timed out after {limit:?} waiting for {what}\n{}",
                self.logs()
            );
            std::thread::sleep(Duration::from_millis(300));
        }
    }
}

impl Drop for Stack {
    /// The app's pollers leave the surface first, then the container goes, whatever the
    /// scenario's outcome.
    fn drop(&mut self) {
        petard_ui::e2e_support::release_surface(&self.url);
        // `rm -f` kills it and removes it; not `--rm`, so a container that exits on its own
        // keeps its logs for the failure message until then.
        let _ = Command::new(&self.docker)
            .args(["rm", "-f", &self.name])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
}
