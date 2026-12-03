//! Exercise the built executable with a local vault, without contacting OpenAI.
use std::{
    fs::{self, OpenOptions},
    io::Write,
    net::TcpListener,
    os::unix::fs::{DirBuilderExt, OpenOptionsExt},
    path::{Path, PathBuf},
    process::{Command, Output, Stdio},
};

use ion_ai::ModelRef;
use ion_core::Session;
use serde_json::json;

const PROFILE: &str = "oaiapp_cli_fixture_alpha";
const OTHER: &str = "oaiapp_cli_fixture_beta";
const HOST: &str = "urn:uuid:d9429cf7-34d8-4722-8e2a-db1fb53bbc8f";
// SHA-256 prefixes of Ion's domain tag, binary HOST and the issued profile ID.
const PROVIDER: &str = "chatgpt-plan-bdf49a664ba2c53cf14ca8b316492a15";
const PROFILE_FILE: &str =
    "profile-7500c2a813a5b1c5a286bfd258d9cd3ff0b45635bfc809d0355ac180502eb6bf";
const OTHER_FILE: &str = "profile-989d513695e071b9aba1aafb2a6e37df9e2ee020d5b2d17829321082e0373339";
const HINT: &str = "never-print-the-fixture-id-hint";

struct Sandbox(PathBuf);

impl Sandbox {
    fn new() -> Self {
        let root = std::env::temp_dir().join(format!("ion-cli-chatgpt-{}", uuid::Uuid::now_v7()));
        fs::create_dir(&root).unwrap();
        Self(root.canonicalize().unwrap())
    }

    fn vault(&self) -> PathBuf {
        self.0.join("chatgpt")
    }

    fn call(&self, args: &[&str]) -> Output {
        let output = Command::new(env!("CARGO_BIN_EXE_ion"))
            .current_dir(&self.0)
            .env("ION_HOME", &self.0)
            .env("OPENAI_API_KEY", "api-key-must-not-be-used")
            .stdin(Stdio::null())
            .args(args)
            .output()
            .unwrap();
        for stream in [&output.stdout, &output.stderr] {
            let text = String::from_utf8_lossy(stream);
            assert!(!text.contains(HINT) && !text.contains("api-key-must-not-be-used"));
        }
        output
    }

    fn configure_fallback(&self) -> TcpListener {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let endpoint = format!("http://{}/v1/responses", listener.local_addr().unwrap());
        success(self.call(&[
            "use",
            "fixture-fallback",
            "offline-default",
            "--endpoint",
            &endpoint,
            "--wire",
            "openai-responses",
            "--api-key-env",
            "OPENAI_API_KEY",
        ]));
        listener
    }

    fn install_fixture(&self) {
        let vault = self.vault();
        fs::DirBuilder::new().mode(0o700).create(&vault).unwrap();
        save(&vault.join("installation"), json!(HOST));
        for (id, file) in [(PROFILE, PROFILE_FILE), (OTHER, OTHER_FILE)] {
            save(
                &vault.join(file),
                json!({
                    "client_id": id, "host_id": HOST,
                    "identity": {"sub":"fixture-account", "email":"duplicate@example.invalid"},
                    "state": {"status":"plan_disabled", "credentials": {
                        "id_token":HINT, "refresh_token":null, "exchange_uncertain":false
                    }}
                }),
            );
        }
    }
}

impl Drop for Sandbox {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn save(path: &Path, value: serde_json::Value) {
    OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
        .unwrap()
        .write_all(&serde_json::to_vec(&value).unwrap())
        .unwrap();
}

fn success(output: Output) -> String {
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap()
}

fn refusal(output: Output, message: &str) {
    assert!(!output.status.success());
    assert!(output.stdout.is_empty());
    let diagnostic = String::from_utf8(output.stderr).unwrap();
    assert!(diagnostic.contains(message), "{diagnostic}");
}

#[test]
fn account_commands_are_explicit_and_disabled_access_never_dispatches() {
    let sandbox = Sandbox::new();
    let fallback = sandbox.configure_fallback();
    assert!(success(sandbox.call(&["chatgpt", "accounts"])).is_empty());
    let selection = format!("{PROFILE}/model");
    refusal(
        sandbox.call(&["run", "--chatgpt", &selection, "prompt"]),
        "no ChatGPT account is saved",
    );
    assert!(!sandbox.vault().exists());
    sandbox.install_fixture();
    let output = success(sandbox.call(&["chatgpt", "accounts"]));
    assert_eq!(
        output.lines().collect::<Vec<_>>(),
        [
            format!("{PROFILE}\tduplicate@example.invalid\tplan disabled"),
            format!("{OTHER}\tduplicate@example.invalid\tplan disabled"),
        ]
    );
    refusal(
        sandbox.call(&["chatgpt", "models", PROFILE]),
        &format!("ion chatgpt enable-plan {PROFILE}"),
    );
    refusal(
        sandbox.call(&["run", "--chatgpt", &selection, "prompt"]),
        "plan usage is disabled",
    );
    refusal(
        sandbox.call(&[
            "--chatgpt",
            &selection,
            "run",
            "--model",
            "openai/gpt-6.2-sol",
            "prompt",
        ]),
        "--chatgpt conflicts",
    );
    assert!(success(sandbox.call(&["sessions"])).is_empty());
    assert!(success(sandbox.call(&["chatgpt", "logout", PROFILE])).contains("Signed out"));
    let output = success(sandbox.call(&["chatgpt", "accounts"]));
    assert!(output.contains(&format!("{PROFILE}\tduplicate@example.invalid\tsigned out")));
    assert!(output.contains(&format!(
        "{OTHER}\tduplicate@example.invalid\tplan disabled"
    )));
    assert!(
        !fs::read_to_string(sandbox.vault().join(PROFILE_FILE))
            .unwrap()
            .contains(HINT)
    );
    assert_no_request(&fallback);
}

fn assert_no_request(listener: &TcpListener) {
    assert!(
        matches!(listener.accept(), Err(error) if error.kind() == std::io::ErrorKind::WouldBlock)
    );
}

#[tokio::test]
async fn saved_model_never_uses_another_profile_or_api_key_default() {
    let sandbox = Sandbox::new();
    let fallback = sandbox.configure_fallback();
    sandbox.install_fixture();
    let path = sandbox.0.join("saved.sqlite");
    let model = ModelRef {
        provider: PROVIDER.into(),
        model: "saved-model".into(),
    };
    let session = Session::create(&path, Some(&sandbox.0)).unwrap();
    session.select_model(model).unwrap();
    session.shutdown().await.unwrap();
    drop(session);
    let path = path.to_str().unwrap();

    let before = success(sandbox.call(&["inspect", "--session", path]));
    let binding = format!("{PROFILE}/saved-model");
    let opaque_binding = format!("{PROVIDER}/saved-model");
    let enable = format!("ion chatgpt enable-plan {PROFILE}");
    let login = format!("ion chatgpt login {PROFILE}");
    let profile_path = sandbox.vault().join(PROFILE_FILE);
    for (state, expected_binding, expected) in [
        ("plan_disabled", binding.as_str(), enable.as_str()),
        ("signed_out", binding.as_str(), login.as_str()),
        ("refresh_unknown", binding.as_str(), login.as_str()),
        ("invalid_rotation", binding.as_str(), login.as_str()),
        ("missing", opaque_binding.as_str(), "ion chatgpt accounts"),
        ("no-vault", opaque_binding.as_str(), "ion chatgpt accounts"),
    ] {
        match state {
            "plan_disabled" => {}
            "missing" => fs::remove_file(&profile_path).unwrap(),
            "no-vault" => fs::remove_dir_all(sandbox.vault()).unwrap(),
            _ => {
                fs::remove_file(&profile_path).unwrap();
                save(
                    &profile_path,
                    json!({
                        "client_id": PROFILE, "host_id": HOST,
                        "identity": {"sub":"fixture-account"},
                        "state": {"status":state}
                    }),
                );
            }
        }
        let output = sandbox.call(&["run", "--session", path, "continue"]);
        let diagnostic = String::from_utf8_lossy(&output.stderr);
        for text in [expected_binding, expected, "ion inspect", "offline"] {
            assert!(diagnostic.contains(text), "{state}: {diagnostic}");
        }
        assert!(!diagnostic.contains(OTHER));
        refusal(output, expected);
        assert_eq!(
            success(sandbox.call(&["inspect", "--session", path])),
            before
        );
        assert_no_request(&fallback);
    }
}

#[tokio::test]
async fn model_inventory_and_saved_key_refusal_use_local_auth_metadata() {
    let sandbox = Sandbox::new();
    let fallback = sandbox.configure_fallback();
    let endpoint = format!(
        "http://{}/v1/chat/completions",
        fallback.local_addr().unwrap()
    );
    success(sandbox.call(&[
        "use",
        "local",
        "keyless",
        "--endpoint",
        &endpoint,
        "--wire",
        "chat-completions",
    ]));
    success(sandbox.call(&[
        "use",
        "local-keyed",
        "keyed",
        "--endpoint",
        &endpoint,
        "--wire",
        "chat-completions",
        "--api-key-env",
        "ION_TEST_CUSTOM_KEY",
    ]));
    let credentials = ion_app::CredentialStore::new(sandbox.0.join("credentials"));
    let saved = "fixture-saved-key-must-not-be-printed";
    let env = "fixture-environment-key-must-not-be-printed";
    credentials.save_api_key("openai", saved).unwrap();
    credentials.save_api_key("anthropic", saved).unwrap();
    let command = |args: &[&str]| {
        let output = Command::new(env!("CARGO_BIN_EXE_ion"))
            .current_dir(&sandbox.0)
            .env_clear()
            .env("ION_HOME", &sandbox.0)
            .env("OPENAI_API_KEY", env)
            .env("ION_TEST_CUSTOM_KEY", env)
            .args(args)
            .output()
            .unwrap();
        for bytes in [&output.stdout, &output.stderr] {
            let text = String::from_utf8_lossy(bytes);
            assert!(!text.contains(saved) && !text.contains(env));
        }
        output
    };
    let inventory = success(command(&["models"]));
    for (model, source) in [
        ("openai/gpt-6.2-sol", "env: OPENAI_API_KEY"),
        ("anthropic/claude-fable-5-2", "saved key"),
        ("google/gemini-4-neon", "no key"),
        ("local/keyless", "custom · no key needed"),
        ("local-keyed/keyed", "custom · env: ION_TEST_CUSTOM_KEY"),
    ] {
        assert!(
            inventory
                .lines()
                .any(|line| { line.split('\t').next() == Some(model) && line.ends_with(source) }),
            "missing {model}: {source}"
        );
    }

    let path = sandbox.0.join("keyed.sqlite");
    let session = Session::create(&path, Some(&sandbox.0)).unwrap();
    session
        .select_model(ModelRef {
            provider: "local-keyed".into(),
            model: "keyed".into(),
        })
        .unwrap();
    session.shutdown().await.unwrap();
    drop(session);
    let path = path.to_str().unwrap();
    let before = success(command(&["inspect", "--session", path]));
    refusal(
        sandbox.call(&["run", "--session", path, "continue"]),
        "no local-keyed credential; set ION_TEST_CUSTOM_KEY or run `ion login local-keyed`",
    );
    assert_eq!(success(command(&["inspect", "--session", path])), before);
    assert_no_request(&fallback);
}
