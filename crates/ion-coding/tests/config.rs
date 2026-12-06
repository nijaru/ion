#![allow(clippy::unwrap_used)]

use ion_coding::config::{Config, ConfigError, IonHome, UiSettings};

#[test]
fn ui_settings_default_each_field_and_round_trip_through_config_json() {
    for (json, group_tools, inline_diffs) in [
        ("{}", true, true),
        (r#"{"ui":{}}"#, true, true),
        (r#"{"ui":{"group_tools":false}}"#, false, true),
        (r#"{"ui":{"inline_diffs":false}}"#, true, false),
    ] {
        let cfg: Config = serde_json::from_str(json).unwrap();
        assert_eq!(
            cfg.ui,
            UiSettings {
                group_tools,
                inline_diffs
            }
        );
    }
    let dir = tempfile::tempdir().unwrap();
    let home = IonHome::new(dir.path().join("ion"));
    for group_tools in [true, false] {
        for inline_diffs in [true, false] {
            let ui = UiSettings {
                group_tools,
                inline_diffs,
            };
            home.update_config::<_, ConfigError>(|cfg| {
                cfg.ui = ui;
                Ok(())
            })
            .unwrap();
            assert_eq!(home.load().unwrap().ui, ui);
        }
    }
}
