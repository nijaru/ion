//! Exercise the built executable with a local vault, without contacting OpenAI.
use std::{
    fs::{self, OpenOptions},
    io::Write,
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

    fn configure_fallback(&self) {
        success(self.call(&[
            "use",
            "openai",
            "offline-default",
            "--endpoint",
            "http://127.0.0.1:1/v1/responses",
            "--wire",
            "openai-responses",
            "--api-key-env",
            "OPENAI_API_KEY",
        ]));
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
    sandbox.configure_fallback();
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
        "plan usage is disabled",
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
}

#[tokio::test]
async fn saved_model_never_uses_another_profile_or_api_key_default() {
    let sandbox = Sandbox::new();
    sandbox.configure_fallback();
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
    refusal(
        sandbox.call(&["run", "--session", path, "continue"]),
        "plan usage is disabled",
    );
    fs::remove_file(sandbox.vault().join(PROFILE_FILE)).unwrap();
    refusal(
        sandbox.call(&["run", "--session", path, "continue"]),
        "saved ChatGPT plan account is not available",
    );
    assert_eq!(
        success(sandbox.call(&["inspect", "--session", path])),
        before
    );
}
