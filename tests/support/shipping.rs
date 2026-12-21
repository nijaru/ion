use ion_session::{Entry, Seq, SqliteHistory, ToolStatus, TurnOutcome};
use serde_json::{Value, json};
use std::{fs, path::Path};

pub const PROMPT: &str = "Run bash check.sh, fix shipping and verify. Keep express_fee unchanged.";
pub const REPLY: &str = "Fixed the free shipping boundary. bash check.sh passed.";

const SOURCE: &str = r#"standard_fee=5
free_threshold=50

shipping_fee() {
    if (( $1 > free_threshold )); then
        fee=0
    else
        fee=$standard_fee
    fi
}

express_fee=12
"#;

pub fn setup(root: &Path) {
    let workspace = root.join("workspace");
    fs::create_dir(&workspace).unwrap();
    fs::write(workspace.join("shipping.sh"), SOURCE).unwrap();
    fs::write(
        workspace.join("check.sh"),
        r#"set -eu
source shipping.sh
shipping_fee 50
failed=$fee
echo "$failed" >> runs
if (( failed )); then
    echo "FAIL shipping.sh:5 expected free shipping at 50, got $failed"
fi
for subtotal in {1..1800}; do
    shipping_fee "$subtotal"
    (( subtotal == 50 || fee == (subtotal < 50 ? 5 : 0) ))
    if (( subtotal == 900 )); then
        echo "boundary: threshold=$free_threshold fee_at_threshold=$failed"
    fi
    printf 'pricing: checked subtotal %04d USD\n' "$subtotal"
done
if (( failed )); then exit 1; fi
echo "PASS free shipping at 50"
"#,
    )
    .unwrap();
}

pub fn steps() -> [(&'static str, &'static str, Value, ToolStatus); 5] {
    let check = json!({"command":"bash -o pipefail -c 'bash check.sh | tee check.log'"});
    [
        ("before", "bash", check.clone(), ToolStatus::Error),
        (
            "evidence",
            "read",
            json!({"path":"check.log","offset":901,"limit":1}),
            ToolStatus::Ok,
        ),
        (
            "inspect",
            "read",
            json!({"path":"shipping.sh","offset":4,"limit":7}),
            ToolStatus::Ok,
        ),
        (
            "fix",
            "edit",
            json!({"path":"shipping.sh","edits":[{
                "old_text":"$1 > free_threshold","new_text":"$1 >= free_threshold"
            }]}),
            ToolStatus::Ok,
        ),
        ("after", "bash", check, ToolStatus::Ok),
    ]
}

pub fn verify(root: &Path, check_view: impl Fn(usize, &str, &str)) {
    let file = root.join("workspace/shipping.sh");
    let steps = steps();
    assert_eq!(
        fs::read_to_string(file).unwrap(),
        SOURCE.replace("$1 >", "$1 >=")
    );

    // The check ran exactly twice, including across compaction and reopen.
    assert_eq!(
        fs::read_to_string(root.join("workspace/runs")).unwrap(),
        "5\n0\n"
    );
    let history = SqliteHistory::open(root.join("shipping.db")).unwrap();
    let records = history.page(Seq(0), 64).unwrap();
    assert!(matches!(
        records
            .iter()
            .find(|r| matches!(r.entry, Entry::TurnEnded { .. }))
            .unwrap()
            .entry,
        Entry::TurnEnded {
            outcome: TurnOutcome::Completed,
            ..
        }
    ));
    let results: Vec<_> = records
        .iter()
        .filter_map(|r| match &r.entry {
            Entry::ToolResult {
                call_id,
                tool,
                status,
                model_view,
                artifact,
                ..
            } => Some((call_id, tool, status, model_view, artifact)),
            _ => None,
        })
        .collect();
    assert_eq!(results.len(), steps.len());
    for (i, (id, name, _, expected)) in steps.iter().enumerate() {
        let (call_id, tool, status, view, _) = results[i];
        assert_eq!(call_id, id);
        assert_eq!(tool, name);
        assert_eq!(status, expected);
        check_view(i, id, view);
    }

    let line = "boundary: threshold=50 fee_at_threshold=5";
    assert!(!results[0].3.contains(line));
    assert!(results[1].3.contains(line) && results[1].3.contains("next_line=902"));
    assert!(!results[1].3.contains("pricing: checked"));
    let page = results[2].3;
    assert!(page.contains("shipping_fee()") && page.contains("$1 > free_threshold"));
    assert!(page.contains("fee=$standard_fee") && page.contains("next_line=11"));
    assert!(!page.contains("free_threshold=50") && !page.contains("express_fee"));
    assert!(results[3].3.contains("$1 >= free_threshold"));

    // The model gets a bounded preview, but reopening must recover every line.
    for (i, verdict) in [
        (0, "FAIL shipping.sh:5 expected free shipping at 50, got 5"),
        (4, "PASS free shipping at 50"),
    ] {
        let (_, _, _, view, artifact) = results[i];
        assert!(view.contains(verdict), "missing {verdict}");
        let mut log = String::new();
        for subtotal in 1..=1800 {
            use std::fmt::Write;
            if subtotal == 900 {
                let fee = if i == 0 { 5 } else { 0 };
                writeln!(log, "boundary: threshold=50 fee_at_threshold={fee}").unwrap();
            }
            writeln!(log, "pricing: checked subtotal {subtotal:04} USD").unwrap();
        }
        let expected = if i == 0 {
            assert!(view.len() <= 4096);
            format!("{verdict}\n{log}")
        } else {
            assert!(view.len() <= 50 * 1024);
            format!("{log}{verdict}\n")
        };
        let artifact = artifact.as_ref().unwrap();
        assert!(artifact.complete);
        assert_eq!(artifact.bytes, expected.len() as u64);
        let raw = history
            .artifact_slice(&artifact.id, 0, expected.len())
            .unwrap();
        assert!(
            raw == expected.as_bytes(),
            "incomplete check log for step {i}"
        );
    }
}
