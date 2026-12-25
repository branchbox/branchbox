//! Compose validation and the tunnel credentials file that `feature start` writes (issue #97).
//!
//! `docker compose config` refuses a service whose `env_file` is missing. BranchBox writes
//! `.devcontainer/.cloudflared.env` itself, so the compose module has to validate after that, while
//! a file nobody writes has to keep failing.
//!
//! Everything here is offline: a stub Docker that refuses what Compose refuses, a stub `sbx` and a
//! loopback Cloudflare API. One ignored test checks the stub against the real Compose CLI.
#![cfg(unix)]

#[macro_use]
mod support;

use serde_json::{json, Value};
use std::fs;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::os::unix::fs::{symlink, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::thread;
use support::{assert_single_json, init_test_repo, TestRepo};
use tempfile::TempDir;

const FEATURE: &str = "tunnel-order";
const HOSTNAME: &str = "dev-tunnel-order.example.com";
/// One long word and its padding, as in a real token.
const TOKEN: &str = "composeOrderSentinel0123456789==";
const WITH_TOKEN: &[(&str, &str)] = &[("CLOUDFLARE_TUNNEL_TOKEN", TOKEN)];

/// `postgres` brings in the database module, `SERVICE_URL` is set only while modules run, and the
/// short `env_file` form makes the file required.
const COMPOSE: &str = "\
services:
  dev:
    image: alpine:3.19
    environment:
      ORIGIN: ${SERVICE_URL:?not set}
  postgres:
    image: postgres:17
  cloudflared:
    image: cloudflare/cloudflared:latest
    env_file:
      - .cloudflared.env
";

/// Refuses what `docker compose config` refuses in these fixtures, in the same order and words, and
/// also on `down`, where some versions read env files too. Every other Docker command is recorded and
/// succeeds.
const STUB_DOCKER: &str = r#"#!/bin/sh
set -eu
printf '%s\n' "$*" >> "$(dirname "$0")/docker.log"
[ "${1:-}" = compose ] || exit 0
file='' previous=''
for argument in "$@"; do
  if [ "$previous" = -f ]; then file=$argument; fi
  previous=$argument
done
case "$previous" in config | --remove-orphans) ;; *) exit 0 ;; esac
: "${SERVICE_URL:?not set}"
if grep -q not_a_compose_key "$file"; then
  echo "validating $file: services.cloudflared.not_a_compose_key false schema" >&2
  exit 1
fi
directory=$(dirname "$file")
sed -n 's/^      - \(\.[a-z-]*\.env\)$/\1/p' "$file" | while read -r entry; do
  if [ ! -f "$directory/$entry" ]; then
    echo "env file $directory/$entry not found: stat $directory/$entry: no such file or directory" >&2
    exit 1
  fi
  unterminated=$(sed -n 's/^[A-Z_]*=\("[^"]*\)$/\1/p' "$directory/$entry")
  if [ -n "$unterminated" ]; then
    echo "failed to read $directory/$entry: line 3: unterminated quoted value $unterminated" >&2
    exit 1
  fi
done
"#;

const STUB_SBX: &str = r#"#!/bin/sh
set -eu
sandbox=$(dirname "$0")/sandbox
case "$1" in
  ls) if [ -f "$sandbox" ]; then cat "$sandbox"; fi ;;
  create)
    while [ "$1" != --name ]; do shift; done
    printf '%s\n' "$2" > "$sandbox"
    ;;
  ports) case "$*" in *--json*) echo '[]' ;; esac ;;
  exec) case "$*" in *"devcontainer up"*) echo '{"outcome":"success","containerId":"stub"}' ;; esac ;;
esac
"#;

struct Fixture {
    repo: TestRepo,
    bin: TempDir,
}

impl Fixture {
    fn new(compose: &str) -> Self {
        let fixture = Self::with_real_docker(compose);
        fixture.install("docker", STUB_DOCKER);
        fixture
    }

    fn with_real_docker(compose: &str) -> Self {
        let repo = init_test_repo();
        let devcontainer = repo.path().join(".devcontainer");
        fs::create_dir(&devcontainer).unwrap();
        fs::write(
            devcontainer.join("devcontainer.json"),
            r#"{"name":"order","dockerComposeFile":"compose.yaml","service":"dev"}"#,
        )
        .unwrap();
        fs::write(devcontainer.join("compose.yaml"), compose).unwrap();
        repo.git(&["add", ".devcontainer"]);
        repo.git(&["commit", "-q", "-m", "Add devcontainer"]);
        let fixture = Self {
            repo,
            bin: TempDir::new().unwrap(),
        };
        fixture.install("sbx", STUB_SBX);
        fixture
    }

    fn install(&self, name: &str, script: &str) {
        let binary = self.bin.path().join(name);
        fs::write(&binary, script).unwrap();
        fs::set_permissions(&binary, fs::Permissions::from_mode(0o755)).unwrap();
    }

    /// Point the workflow's Cloudflare provider at `api`.
    fn use_api(&self, api: &Api) {
        let secure = self.repo.path().join(".branchbox/secure");
        fs::create_dir_all(&secure).unwrap();
        fs::write(secure.join("api.env"), "CLOUDFLARE_API_TOKEN=test-token\n").unwrap();
        self.configure(json!({"providers": {"cloudflared": {
            "account_id": "test-account",
            "api_token_path": ".branchbox/secure/api.env",
            "dns_zone": "example.com",
        }}}));
        fs::write(self.bin.path().join("api-base"), &api.base).unwrap();
    }

    fn configure(&self, tunnel: Value) {
        let directory = self.repo.path().join(".branchbox");
        fs::create_dir_all(&directory).unwrap();
        fs::write(
            directory.join("config.json"),
            json!({ "tunnel": tunnel }).to_string(),
        )
        .unwrap();
    }

    /// `branchbox feature start` without any Cloudflare setting of the person running the tests. An
    /// API base and a Docker host nobody listens on keep every case away from the real ones.
    fn start(&self, arguments: &[&str], environment: &[(&str, &str)]) -> Started {
        let api_base = fs::read_to_string(self.bin.path().join("api-base"))
            .unwrap_or_else(|_| "http://127.0.0.1:1".to_string());
        let path = std::env::join_paths(std::iter::once(self.bin.path().to_path_buf()).chain(
            std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default()),
        ))
        .unwrap();
        let mut command = branchbox_cmd!(
            self.repo.path(),
            "PATH" => path,
            "BRANCHBOX_SBX_PATH" => self.bin.path().join("sbx"),
            "BRANCHBOX_CLOUDFLARE_API_BASE" => api_base,
            "DOCKER_HOST" => "unix:///dev/null/docker.sock",
            "NO_PROXY" => "127.0.0.1",
        );
        for name in [
            "CLOUDFLARE_ACCOUNT_ID",
            "CLOUDFLARE_API_KEY",
            "CLOUDFLARE_API_TOKEN",
            "CLOUDFLARE_TUNNEL_TOKEN",
            "COMPOSE_PROJECT_NAME",
            "FEATURES_DIR",
        ] {
            command.env_remove(name);
        }
        let output = command
            .envs(environment.iter().copied())
            .args(["feature", "start", FEATURE, "--json"])
            .args(arguments)
            .output()
            .unwrap();
        Started {
            success: output.status.success(),
            json: assert_single_json(&output),
            text: format!(
                "{}{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            ),
        }
    }

    fn worktree(&self) -> PathBuf {
        self.repo.root().join(FEATURE)
    }

    fn tunnel_env(&self) -> PathBuf {
        self.worktree().join(".devcontainer/.cloudflared.env")
    }

    fn assert_generated_tunnel_env(&self) {
        let path = self.tunnel_env();
        let expected = format!("TUNNEL_TOKEN={TOKEN}\nDEV_HOSTNAME={HOSTNAME}\n");
        assert_eq!(read(&path), expected);
        let mode = fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }

    fn sandbox_exists(&self) -> bool {
        self.bin.path().join("sandbox").exists()
    }

    fn registry(&self) -> String {
        read(&self.repo.path().join(".branchbox/registry.json"))
    }

    fn assert_token_not_shown(&self, started: &Started) {
        let word = TOKEN.trim_end_matches('=');
        assert!(!started.text.contains(word), "{}", started.text);
        assert!(!self.registry().contains(word), "{}", self.registry());
    }

    fn docker_calls(&self, needle: &str) -> usize {
        fs::read_to_string(self.bin.path().join("docker.log"))
            .unwrap_or_default()
            .lines()
            .filter(|line| line.contains(needle))
            .count()
    }
}

struct Started {
    success: bool,
    json: Value,
    text: String,
}

impl Started {
    /// `(module, status)` in summary order.
    fn outcomes(&self) -> Vec<(&str, &str)> {
        self.json["module_outcomes"]
            .as_array()
            .unwrap_or_else(|| panic!("no module outcomes: {}", self.text))
            .iter()
            .map(|outcome| {
                (
                    outcome["module"].as_str().unwrap(),
                    outcome["status"].as_str().unwrap(),
                )
            })
            .collect()
    }

    fn assert_every_module_succeeded(&self) {
        assert!(self.success, "{}", self.text);
        assert_eq!(
            self.outcomes(),
            [
                ("devcontainer", "success"),
                ("compose", "success"),
                ("database", "success"),
                ("specs", "success"),
                ("tunnel", "success"),
            ],
            "{}",
            self.text
        );
        let warnings = self.json["warnings"].to_string();
        assert!(!warnings.contains("Module "), "{warnings}");
    }

    /// The start itself goes on, with Compose failed and naming `reason`.
    fn assert_compose_refused(&self, case: &str, reason: &str) {
        assert!(self.success, "{case}: {}", self.text);
        let compose = self.outcomes()[1];
        assert_eq!(compose, ("compose", "failed"), "{case}: {}", self.text);
        let notes = self.json["module_outcomes"][1]["notes"].to_string();
        assert!(notes.contains(reason), "{case}: {notes}");
    }
}

/// A loopback Cloudflare API that records each request and either refuses it or provisions one
/// tunnel. As with the real one, the token is only shown when the tunnel is created.
struct Api {
    base: String,
    requests: Arc<Mutex<Vec<String>>>,
}

impl Api {
    fn new(provisions: bool) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let requests = Arc::new(Mutex::new(Vec::new()));
        let log = Arc::clone(&requests);
        // Serves until the test process ends.
        thread::spawn(move || {
            for stream in listener.incoming() {
                let _ = Self::answer(stream.unwrap(), provisions, &log);
            }
        });
        Self { base, requests }
    }

    fn requests(&self) -> Vec<String> {
        self.requests.lock().unwrap().clone()
    }

    fn assert_nothing_deleted(&self) {
        let requests = self.requests();
        assert!(!requests.is_empty());
        assert!(
            !requests.iter().any(|request| request.starts_with("DELETE")),
            "{requests:?}"
        );
    }

    fn answer(stream: TcpStream, provisions: bool, log: &Mutex<Vec<String>>) -> io::Result<()> {
        let mut reader = BufReader::new(stream);
        let mut request = String::new();
        reader.read_line(&mut request)?;
        let mut length = 0;
        loop {
            let mut header = String::new();
            reader.read_line(&mut header)?;
            let header = header.trim().to_ascii_lowercase();
            if header.is_empty() {
                break;
            }
            if let Some(value) = header.strip_prefix("content-length:") {
                length = value.trim().parse().unwrap();
            }
        }
        reader.read_exact(&mut vec![0; length])?;

        let target = request.split(['?', ' ']).take(2).collect::<Vec<_>>();
        let tunnel_exists = {
            let mut log = log.lock().unwrap();
            log.push(target.join(" "));
            log.contains(&"POST /accounts/test-account/cfd_tunnel".to_string())
        };
        let body = if provisions {
            let result = match target[..] {
                ["GET", "/accounts/test-account/cfd_tunnel"] if tunnel_exists => {
                    json!([{"id": "tunnel-id", "name": "branchbox-tunnel-order"}])
                }
                ["POST", "/accounts/test-account/cfd_tunnel"] => {
                    json!({"id": "tunnel-id", "name": "branchbox-tunnel-order", "token": TOKEN})
                }
                ["GET", "/zones"] => json!([{"id": "zone-id"}]),
                ["POST", "/zones/zone-id/dns_records"] => {
                    json!({"id": "record-id", "content": "target"})
                }
                ["PUT", _] => json!({}),
                _ => json!([]),
            };
            json!({"success": true, "errors": [], "result": result})
        } else {
            let error = json!({"code": 10000, "message": "Authentication error"});
            json!({"success": false, "errors": [error], "result": null})
        }
        .to_string();
        write!(
            reader.get_mut(),
            "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\
             connection: close\r\n\r\n{body}",
            body.len()
        )
    }
}

fn read(path: &Path) -> String {
    fs::read_to_string(path).unwrap_or_else(|err| panic!("read {}: {err}", path.display()))
}

#[test]
fn compose_validates_after_the_tunnel_env_file_is_written() {
    for runtime in ["container", "sbx"] {
        let fixture = Fixture::new(COMPOSE);
        let started = fixture.start(&["--runtime", runtime], WITH_TOKEN);

        started.assert_every_module_succeeded();
        assert_eq!(fixture.docker_calls(" config"), 1);
        assert_eq!(fixture.docker_calls(" down "), 0);
        assert_eq!(fixture.sandbox_exists(), runtime == "sbx");
        fixture.assert_generated_tunnel_env();
        fixture.assert_token_not_shown(&started);
    }
}

#[test]
fn credentials_from_the_tunnel_provider_satisfy_compose() {
    let api = Api::new(true);
    let fixture = Fixture::new(COMPOSE);
    fixture.use_api(&api);
    let started = fixture.start(&[], &[]);

    started.assert_every_module_succeeded();
    fixture.assert_generated_tunnel_env();
    fixture.assert_token_not_shown(&started);

    // The provider adopts its tunnel, but nobody has the token any more to write the file with.
    fs::remove_dir_all(fixture.repo.path().join(".branchbox/secure/tunnels")).unwrap();
    fs::remove_file(fixture.tunnel_env()).unwrap();
    let started = fixture.start(&["--reuse"], &[]);
    started.assert_compose_refused("lost token", ".devcontainer/.cloudflared.env not found");
    api.assert_nothing_deleted();
}

#[test]
fn a_tunnel_env_file_nobody_writes_still_fails_compose() {
    let api = Api::new(false);
    let refused_by_provider = Fixture::new(COMPOSE);
    refused_by_provider.use_api(&api);
    let disabled_in_config = Fixture::new(COMPOSE);
    disabled_in_config.configure(json!({"enabled": false}));
    let without_hostname = Fixture::new(COMPOSE);
    fs::write(without_hostname.repo.path().join(".env"), "OTHER=1\n").unwrap();
    let cases = [
        ("no credentials", Fixture::new(COMPOSE), &[][..], &[][..]),
        (
            "tunnel skipped",
            Fixture::new(COMPOSE),
            &["--skip-module", "tunnel"],
            WITH_TOKEN,
        ),
        ("tunnel disabled", disabled_in_config, &[], WITH_TOKEN),
        ("no hostname", without_hostname, &[], WITH_TOKEN),
        ("provider refused", refused_by_provider, &[], &[]),
    ];
    for (case, fixture, arguments, environment) in cases {
        let started = fixture.start(arguments, environment);
        started.assert_compose_refused(case, ".devcontainer/.cloudflared.env not found");
        assert!(!fixture.tunnel_env().exists(), "{case}: placeholder left");
        // Notifications show the first warning: the failure, not what the tunnel step has to say.
        let first = started.json["warnings"][0].as_str().unwrap();
        assert!(first.starts_with("Module "), "{case}: {first}");
    }
    assert!(!api.requests().is_empty(), "the provider was never asked");
}

#[test]
fn compose_errors_the_tunnel_cannot_fix_are_still_reported() {
    let cases = [
        ("    not_a_compose_key: true\n", "not_a_compose_key"),
        // With the tunnel file in place, Compose names the file that is really missing.
        ("      - .app-secrets.env\n", ".app-secrets.env not found"),
    ];
    for (extra, reason) in cases {
        for runtime in ["container", "sbx"] {
            let fixture = Fixture::new(&format!("{COMPOSE}{extra}"));
            let started = fixture.start(&["--runtime", runtime], WITH_TOKEN);
            started.assert_compose_refused(reason, reason);
            assert!(read(&fixture.tunnel_env()).contains(TOKEN));
        }
    }

    // The feature still starts, so its database, spec and freshly provisioned tunnel stay.
    let api = Api::new(true);
    let fixture = Fixture::new(&format!("{COMPOSE}    not_a_compose_key: true\n"));
    fixture.use_api(&api);
    let started = fixture.start(&[], &[]);
    started.assert_compose_refused("provisioned", "not_a_compose_key");
    assert_eq!(
        started.outcomes()[2..],
        [
            ("database", "success"),
            ("specs", "success"),
            ("tunnel", "success"),
        ]
    );
    let warning = "Module 'compose' failed; setup is incomplete";
    assert_eq!(started.json["warnings"], json!([warning]));
    api.assert_nothing_deleted();
}

/// Compose quotes what it cannot parse. Now that the file is there on the first start too, that
/// must not put the token into the output, the log or the registry. The name of the file to fix
/// stays readable, although a part of it is in the value too.
#[test]
fn a_malformed_token_is_reported_without_showing_it() {
    let fixture = Fixture::new(COMPOSE);
    let half_quoted = format!("\"cloudflared/{TOKEN}");
    let environment = [
        ("CLOUDFLARE_TUNNEL_TOKEN", half_quoted.as_str()),
        ("RUST_LOG", "warn"),
    ];
    for arguments in [&[][..], &["--reuse"]] {
        let started = fixture.start(arguments, &environment);
        started.assert_compose_refused(
            "malformed token",
            ".devcontainer/.cloudflared.env: line 3: unterminated quoted value",
        );
        assert!(started.text.contains("down failed"), "{}", started.text);
        fixture.assert_token_not_shown(&started);
    }
}

/// Compose keeps its place in the plan: a failure ahead of it still stops it, one behind it does not
/// hide its result.
#[test]
fn other_module_failures_affect_compose_as_before() {
    let fixture = Fixture::new(&COMPOSE.replace("  postgres:\n    image: postgres:17\n", ""));
    fixture.start(&[], WITH_TOKEN);
    let unusable_specs = ("FEATURES_DIR", "/dev/null/features");
    let started = fixture.start(&["--reuse"], &[WITH_TOKEN[0], unusable_specs]);
    assert!(started.success, "{}", started.text);
    assert_eq!(
        started.outcomes(),
        [
            ("devcontainer", "success"),
            ("compose", "success"),
            ("specs", "failed"),
            ("tunnel", "success"),
        ]
    );

    let fixture = Fixture::new(COMPOSE);
    let devcontainer = fixture.repo.path().join(".devcontainer/devcontainer.json");
    fs::write(devcontainer, "{ invalid json").unwrap();
    fixture
        .repo
        .git(&["commit", "-q", "-a", "-m", "Break devcontainer"]);
    let started = fixture.start(&[], WITH_TOKEN);
    assert!(started.success, "{}", started.text);
    assert_eq!(
        started.outcomes(),
        [("devcontainer", "failed"), ("tunnel", "success")]
    );
    assert_eq!(fixture.docker_calls("compose"), 0);
}

/// `--reuse` rewrites `.env` from the main worktree and the database module puts the feature's own
/// database back. Waiting for the tunnel step too would lose it whenever the start is refused.
#[test]
fn a_refused_reuse_keeps_the_feature_database() {
    let fixture = Fixture::new(COMPOSE);
    fixture.start(&[], WITH_TOKEN);
    fixture
        .start(&["--reuse"], WITH_TOKEN)
        .assert_every_module_succeeded();
    let started = fixture.start(&["--reuse", "--runtime", "sbx"], &[]);
    assert!(!started.success, "{}", started.text);
    let env = read(&fixture.worktree().join(".env"));
    assert!(env.contains("DATABASE_NAME="), "{env}");
}

#[test]
fn an_existing_tunnel_env_file_is_accepted_and_left_alone() {
    let fixture = Fixture::new(COMPOSE);
    let started = fixture.start(&[], &[]);
    started.assert_compose_refused("no credentials", ".cloudflared.env not found");

    fs::write(fixture.tunnel_env(), "TUNNEL_TOKEN=by-hand\n").unwrap();
    let started = fixture.start(&["--reuse"], &[]);
    assert!(started.success, "{}", started.text);
    assert_eq!(started.outcomes()[1], ("compose", "success"));
    assert_eq!(read(&fixture.tunnel_env()), "TUNNEL_TOKEN=by-hand\n");
}

#[test]
fn repeated_starts_converge() {
    let fixture = Fixture::new(COMPOSE);
    fixture
        .start(&[], WITH_TOKEN)
        .assert_every_module_succeeded();
    let first = read(&fixture.tunnel_env());
    for _ in 0..2 {
        fixture
            .start(&["--reuse"], WITH_TOKEN)
            .assert_every_module_succeeded();
        assert_eq!(read(&fixture.tunnel_env()), first);
    }

    // A lost file is written again before Compose looks for it. Failing there would run the compose
    // rollback, `down --volumes`, against a project that may be in use.
    fs::remove_file(fixture.tunnel_env()).unwrap();
    fixture
        .start(&["--reuse"], WITH_TOKEN)
        .assert_every_module_succeeded();
    assert_eq!(read(&fixture.tunnel_env()), first);
    assert_eq!(fixture.docker_calls(" down "), 0);

    let registry: Value = serde_json::from_str(&fixture.registry()).unwrap();
    assert_eq!(registry["features"].as_array().unwrap().len(), 1);
}

#[test]
fn local_refusals_come_before_any_tunnel_request() {
    let api = Api::new(true);
    let unsupported = "  vpn:\n    image: alpine:3.19\n    devices: [/dev/net/tun]\n";
    let fixture = Fixture::new(&format!("{COMPOSE}{unsupported}"));
    fixture.use_api(&api);
    let started = fixture.start(&["--runtime", "sbx"], &[]);
    assert!(!started.success, "{}", started.text);
    assert!(started.text.contains("/dev/net/tun"), "{}", started.text);
    assert!(!fixture.sandbox_exists());
    assert_eq!(api.requests(), Vec::<String>::new());

    let fixture = Fixture::new(COMPOSE);
    assert!(fixture.start(&[], &[]).success);
    fixture.use_api(&api);
    let customized = fixture.worktree().join(".devcontainer/compose.yaml");
    fs::write(&customized, format!("{COMPOSE}# feature-local\n")).unwrap();
    let started = fixture.start(&["--reuse"], &[]);
    assert!(!started.success, "{}", started.text);
    assert!(
        started.text.contains("Refusing to overwrite"),
        "{}",
        started.text
    );
    assert_eq!(api.requests(), Vec::<String>::new());
}

/// `scripts/manual-cli-e2e.sh` starts a feature this way. It adds the legacy tunnel module, which
/// writes the same file without its guards and can call Cloudflare itself.
const WITH_LEGACY_MODULE: &[(&str, &str)] = &[
    WITH_TOKEN[0],
    ("BRANCHBOX_POLICY_ENFORCED_MODULES", "tunnel"),
];

#[test]
fn the_workflow_tunnel_file_wins_over_the_legacy_module() {
    let fixture = Fixture::new(COMPOSE);
    for arguments in [&[][..], &["--reuse"]] {
        fixture
            .start(arguments, WITH_LEGACY_MODULE)
            .assert_every_module_succeeded();
        fixture.assert_generated_tunnel_env();
    }
}

/// The legacy module still runs only once Compose has passed.
#[test]
fn the_legacy_tunnel_module_still_waits_for_compose() {
    let tunnel_disabled = json!({"enabled": false});
    let fixture = Fixture::new(COMPOSE);
    fixture.configure(tunnel_disabled.clone());
    let started = fixture.start(&[], WITH_LEGACY_MODULE);
    started.assert_compose_refused("required", ".cloudflared.env not found");
    assert!(!fixture.tunnel_env().exists());

    let not_required = COMPOSE.replace("    env_file:\n      - .cloudflared.env\n", "");
    let fixture = Fixture::new(&not_required);
    fixture.configure(tunnel_disabled);
    let started = fixture.start(&[], WITH_LEGACY_MODULE);
    assert_eq!(started.outcomes()[1], ("compose", "success"));
    assert!(read(&fixture.tunnel_env()).contains(TOKEN));

    // A symlink in the repository is refused before anything writes through it.
    let fixture = Fixture::new(COMPOSE);
    let outside = fixture.bin.path().join("outside");
    let link = fixture.repo.path().join(".devcontainer/.cloudflared.env");
    symlink(&outside, link).unwrap();
    fixture.repo.git(&["add", ".devcontainer"]);
    fixture.repo.git(&["commit", "-q", "-m", "Add symlink"]);
    let started = fixture.start(&[], WITH_LEGACY_MODULE);
    assert!(!started.success, "{}", started.text);
    assert!(started.text.contains("symlink"), "{}", started.text);
    assert!(!outside.exists());
}

#[test]
#[ignore = "requires the Docker Compose CLI (no daemon needed)"]
fn the_real_compose_cli_agrees_with_the_stub() {
    let fixture = Fixture::with_real_docker(COMPOSE);
    fixture
        .start(&[], WITH_TOKEN)
        .assert_every_module_succeeded();
    for (compose, environment, reason) in [
        (COMPOSE.to_string(), &[][..], ".cloudflared.env not found"),
        (
            format!("{COMPOSE}      - .app-secrets.env\n"),
            WITH_TOKEN,
            ".app-secrets.env not found",
        ),
        (
            format!("{COMPOSE}    not_a_compose_key: true\n"),
            WITH_TOKEN,
            "not_a_compose_key",
        ),
    ] {
        let fixture = Fixture::with_real_docker(&compose);
        let started = fixture.start(&[], environment);
        started.assert_compose_refused(reason, reason);
    }
    // Each of these is quoted back in other words.
    for token in [
        format!("\"{TOKEN}"),
        format!("{TOKEN}${{"),
        format!("wrapped\n/{TOKEN}"),
    ] {
        let fixture = Fixture::with_real_docker(COMPOSE);
        let started = fixture.start(&[], &[("CLOUDFLARE_TUNNEL_TOKEN", &token)]);
        started.assert_compose_refused("malformed token", "[REDACTED]");
        fixture.assert_token_not_shown(&started);
    }
}
