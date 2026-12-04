#![allow(clippy::unwrap_used)]

#[path = "../src/edit/matching.rs"]
mod matching;

use ion_runtime::CancellationToken;
use serde_json::json;

fn next(seed: &mut u32) -> usize {
    *seed ^= *seed << 13;
    *seed ^= *seed >> 17;
    *seed ^= *seed << 5;
    *seed as usize
}

fn noise(seed: &mut u32) -> String {
    let tokens = [
        " ", "\t", "résumé", "猫", "🦀", "e\u{301}", "\u{a0}", "\n", "\r\n", "−", "’",
    ];
    (0..next(seed) % 20)
        .map(|_| tokens[next(seed) % tokens.len()])
        .collect()
}

#[test]
fn seeded_edits_preserve_every_untouched_byte() {
    let cancel = CancellationToken::new();
    let mut seed = 0x86a9_2d73;
    for i in 0..540 {
        let bom = if i % 2 == 0 { "\u{feff}" } else { "" };
        let eol = if i % 3 == 0 { "\r\n" } else { "\n" };
        let prefix = format!("{bom}{}\r\n", noise(&mut seed));
        let tail = format!("{eol}{}", noise(&mut seed));
        let ws = ["", " ", "\t", " \t "][next(&mut seed) % 4];
        let src = format!("{prefix}start-{i} ’α’{ws}{eol}middle-{i}{tail}");
        let old = if i % 2 == 0 {
            format!("start-{i} ’α’\nmiddle-{i}")
        } else {
            format!("start-{i} ’α’{ws}{eol}middle-{i}")
        };
        let new = format!("  changed {i} λ\n\t終");
        let edits = || serde_json::from_value(json!([{"old_text":old,"new_text":new}])).unwrap();
        let out = matching::replace(&src, edits(), &cancel)
            .unwrap_or_else(|err| panic!("case {i}: {err}"));
        assert_eq!(
            out.as_bytes(),
            format!("{prefix}{}{tail}", new.replace('\n', eol)).as_bytes(),
            "case {i}"
        );

        if i % 10 == 0 {
            let duplicate = format!("{src}\n{src}");
            let err = matching::replace(&duplicate, edits(), &cancel).unwrap_err();
            assert!(
                err.to_string()
                    .contains("occurrences; provide more context"),
                "case {i}"
            );
        }
    }
}
