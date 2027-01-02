use super::{
    sessions::{request, say},
    *,
};

#[tokio::test]
async fn new_reapplies_launch_model_and_thinking_without_saving_them() {
    let sock = listen().await;
    let cli = Cli::new();
    let home = save(&cli, vec![route("base", sock.local_addr().unwrap())]);
    let mut tty = Pty::open(&mut cli.cmd([
        "--no-session",
        "--model",
        "local/sibling",
        "--thinking",
        "high",
    ]));
    tty.ready().await;
    tty.send("\x10").await;
    tty.check_model("local/base").await;
    tty.send("/new\rcheck\r").await;
    let (mut conn, req) = request(&sock).await;
    assert_eq!(req["model"], "sibling");
    assert_eq!(req["reasoning_effort"], "high");
    say(&mut conn, "checked").await;
    tty.until_idle("checked").await;
    tty.send("\x04").await;
    tty.done().await;
    assert_eq!(active(&home).model, "base");
    assert!(home.load().unwrap().route("local", "sibling").is_none());
}

#[tokio::test]
async fn temporary_custom_launch_survives_reload_but_not_connection_replacement() {
    let cli = Cli::new();
    let home = save(&cli, vec![route("base", "127.0.0.1:1")]);
    let mut tty = Pty::open(&mut cli.cmd(["--no-session", "--model", "local/sibling"]));
    tty.ready().await;
    tty.until_visible("sibling").await;
    tty.send("/reload\r").await;
    tty.until_visible("Reloaded configuration").await;
    for id in ["local/base", "local/sibling"] {
        tty.send("\x10").await;
        tty.check_model(id).await;
    }
    assert!(home.load().unwrap().route("local", "sibling").is_none());
    save(&cli, vec![route("base", "127.0.0.1:2")]);
    tty.send("/reload\r").await;
    tty.until_visible("Current model is unavailable").await;
    tty.send("\x04").await;
    tty.done().await;
}

#[tokio::test]
async fn replacement_endpoint_cannot_take_over_a_displayed_model_or_reload() {
    let old = listen().await;
    let new = listen().await;
    let cli = Cli::new();
    let configure = |addr| save(&cli, vec![route("first", addr), route("second", addr)]);
    configure(old.local_addr().unwrap());
    let mut tty = Pty::open(&mut cli.cmd(["--fullscreen"]));
    tty.ready().await;
    tty.send("/model\r").await;
    tty.until_visible("second").await;
    // Finish the catalog GET separately from the inference POST below.
    let (mut probe, _) = old.accept().await.unwrap();
    let mut header = [0; 4];
    tokio::io::AsyncReadExt::read_exact(&mut probe, &mut header)
        .await
        .unwrap();
    assert_eq!(&header, b"GET ");
    drop(probe);
    tty.until_visible("Could not refresh local").await;
    tty.send("second").await;
    tty.until_visible("Model (1/1)").await;
    configure(new.local_addr().unwrap());
    tty.send("\r").await;
    tty.until_visible("connection changed on disk").await;
    tty.send("/reload\r").await;
    tty.until_visible("Model destination changed").await;
    tty.send("still here\r").await;
    let (mut conn, req) = tokio::select! {
        req = request(&old) => req,
        _ = new.accept() => panic!("replacement endpoint received a request"),
    };
    assert_eq!(req["model"], "first");
    say(&mut conn, "original recipient").await;
    tty.until_idle("original recipient").await;
    tty.send("/quit\r").await;
    tty.done().await;
}

#[tokio::test]
async fn reload_applies_new_prices_only_to_subsequent_usage() {
    let sock = listen().await;
    let cli = Cli::new();
    let home = save(&cli, vec![route("first", sock.local_addr().unwrap())]);
    let price = |input| {
        home.update_config::<_, ConfigError>(|cfg| {
            let mut route = cfg.active().unwrap();
            route.pricing = Some(ion_harness::config::Pricing {
                input,
                output: 0.,
                cache_read: 0.,
                cache_write: 0.,
            });
            cfg.update_route(route);
            Ok(())
        })
        .unwrap();
    };
    price(1.);
    let mut tty = Pty::open(&mut cli.cmd(["--no-session"]));
    tty.ready().await;
    for (n, cost) in ["$0.001", "$0.004", "$0.007"].into_iter().enumerate() {
        if n == 1 {
            price(3.);
            tty.send("/reload\r").await;
            tty.until("Reloaded configuration").await;
        } else if n == 2 {
            price(9.);
            fs::write(cli.home().join("mcp.json"), "{").unwrap();
            tty.send("/reload\r").await;
            tty.until_visible("mcp.json").await;
        }
        tty.send("check pricing\r").await;
        let (mut conn, _) = request(&sock).await;
        respond(
            &mut conn,
            &[
                json!({"choices":[{"index":0,"delta":{"content":"priced reply"}}]}),
                json!({"choices":[{"index":0,"finish_reason":"stop"}]}),
                super::super::usage(1000, 1, 0, 0),
            ],
        )
        .await;
        tty.until("priced reply").await;
        tty.send("/session\r").await;
        tty.until("Session tokens").await;
        tty.send("cost").await;
        tty.until(&format!("Cost {cost}")).await;
        tty.send("\x03").await;
    }
    tty.send("/quit\r").await;
    tty.done().await;
}

#[tokio::test]
async fn startup_settings_preserve_other_edits_and_rollback_failed_saves() {
    let cli = Cli::new();
    let home = save(&cli, vec![route("first", "127.0.0.1:1")]);
    let mut tty = Pty::open(&mut cli.cmd(["--no-session", "--inline"]));
    tty.ready().await;
    home.update_config::<_, ConfigError>(|cfg| {
        cfg.compaction.enabled = false;
        cfg.ui.show_tokens = true;
        Ok(())
    })
    .unwrap();
    tty.send("/settings\rfullscreen").await;
    tty.until_visible("› Fullscreen default").await;
    let path = home.path().join("config.json");
    let saved = fs::read(&path).unwrap();
    fs::write(&path, "{").unwrap();
    tty.send("\r").await;
    tty.until("Could not save settings").await;
    fs::write(path, saved).unwrap();
    tty.send("\r\x15hints\r\x03/quit\r").await;
    tty.done().await;
    let cfg = home.load().unwrap();
    assert!(cfg.ui.fullscreen && cfg.ui.show_tokens);
    assert!(cfg.compaction.hints && !cfg.compaction.enabled);
}

#[tokio::test]
async fn compaction_hint_flags_lock_the_effective_value() {
    for (flag, on) in [
        ("--compaction-hints", true),
        ("--no-compaction-hints", false),
        ("--no-compaction", false),
    ] {
        let cli = Cli::new();
        let home = save(&cli, vec![route("first", "127.0.0.1:1")]);
        home.update_config::<_, ConfigError>(|cfg| {
            cfg.compaction.hints = !on;
            Ok(())
        })
        .unwrap();
        let mut tty = Pty::open(&mut cli.cmd(["--no-session", flag]));
        tty.ready().await;
        tty.send("/settings\rhints").await;
        tty.until_visible("› Compaction hints").await;
        assert!(tty.parser.screen().contents().contains("locked"));
        tty.send("\r\x03/quit\r").await;
        tty.done().await;
        assert_eq!(home.load().unwrap().compaction.hints, !on);
    }
}

#[tokio::test]
async fn reload_picks_up_external_changes_after_saving_the_model_list() {
    let sock = listen().await;
    let cli = Cli::new();
    let addr = sock.local_addr().unwrap();
    let home = save(
        &cli,
        ["alpha", "beta", "gamma"]
            .map(|id| route(id, addr))
            .to_vec(),
    );
    let mut tty = Pty::open(&mut cli.cmd(["--no-session"]));
    tty.ready().await;
    tty.send("/selected-models\r").await;
    let mut conn = model_list_request(&sock, false).await;
    conn.write_all(b"HTTP/1.1 503 Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
        .await
        .unwrap();
    tty.until_visible("Could not refresh").await;
    tty.send("gamma\r\x13").await;
    tty.until_visible("saved to config.json").await;
    assert_eq!(
        home.load().unwrap().enabled_models,
        ["local/alpha", "local/beta"]
    );
    tty.send("\x03").await;
    tty.check_model("local/alpha").await;
    home.update_config::<_, ConfigError>(|cfg| {
        cfg.enabled_models = vec!["local/gamma".into()];
        Ok(())
    })
    .unwrap();
    tty.send("/reload\r").await;
    tty.until_visible("Reloaded configuration").await;
    tty.send("\x10").await;
    tty.check_model("local/gamma").await;
    tty.send("check\r").await;
    let (mut conn, req) = request(&sock).await;
    assert_eq!(req["model"], "gamma");
    say(&mut conn, "checked").await;
    tty.until("checked").await;
    tty.send("/quit\r").await;
    tty.done().await;
}

#[tokio::test]
async fn model_shortcuts_round_trip_on_a_tall_screen() {
    let cli = Cli::new();
    let routes = (0..33)
        .map(|i| Route {
            context_window: Some(400_000),
            ..route(&format!("choice-{i:02}"), "127.0.0.1:1")
        })
        .collect();
    let home = save(&cli, routes);
    home.update_config::<_, ConfigError>(|cfg| {
        cfg.enabled_models = (0..3).map(|i| format!("local/choice-{i:02}")).collect();
        Ok(())
    })
    .unwrap();
    let mut tty = Pty::sized(&mut cli.cmd(["--no-session"]), None, 100, 40);
    tty.ready().await;
    tty.send("/model\r").await;
    tty.until_visible("Model (1/33)").await;
    let screen = tty.parser.screen().contents();
    assert_eq!(
        screen
            .lines()
            .filter(|line| line.contains("choice-")
                && line.split_whitespace().any(|word| word == "local"))
            .count(),
        12,
        "{screen}"
    );
    let favorite = screen
        .lines()
        .find(|line| line.contains("choice-01"))
        .unwrap();
    assert!(
        favorite.trim_start().starts_with("• choice-01") && favorite.trim_end().ends_with("400k"),
        "{screen}"
    );
    let footer = screen
        .lines()
        .find(|line| line.contains("Enter select"))
        .unwrap();
    assert!(
        footer.contains("Ctrl+F unfavorite")
            && footer.contains("Alt+↑↓ reorder")
            && footer.contains("Esc close"),
        "{screen}"
    );
    for hidden in ["Ctrl+E", "Ctrl+L", "Tab provider", "♥"] {
        assert!(!screen.contains(hidden), "{screen}");
    }
    for key in ["\t", "\x10"] {
        tty.send(key).await;
        tty.until_frame("provider filter", |frame| {
            frame
                .lines()
                .any(|line| line.contains("Enter filter") && line.contains("Esc back"))
                && !frame.contains("Ctrl+P/Tab")
        })
        .await;
        tty.send(key).await;
        tty.until_visible("Ctrl+F unfavorite").await;
    }
    for (key, position) in [("\x1b[1;3B", 2), ("\x1b[1;3A", 1)] {
        tty.send(key).await;
        tty.until_visible(&format!("Model ({position}/33)")).await;
        assert_eq!(
            home.load().unwrap().enabled_models[position - 1],
            "local/choice-00"
        );
    }
    for (hint, count) in [("Ctrl+F favorite", 2), ("Ctrl+F unfavorite", 3)] {
        tty.send("\x06").await;
        tty.until_visible(hint).await;
        assert_eq!(home.load().unwrap().enabled_models.len(), count);
    }
    tty.send("\x1b[27u/quit\r").await;
    tty.done().await;
}

#[tokio::test]
async fn shift_tab_opens_thinking_and_a_second_press_cycles_and_wraps() {
    let cli = Cli::new();
    save(&cli, vec![route("base", "127.0.0.1:1")]);
    let mut tty = Pty::open(&mut cli.cmd(["--no-session", "--thinking", "high"]));
    tty.ready().await;
    tty.send("/help\rshift+tab").await;
    tty.until_frame("thinking shortcut in help", |frame| {
        frame.contains("shift+tab")
            && frame.contains("Shift+Tab · Thinking: press again to cycle, or confirm after moving")
    })
    .await;
    tty.send("\x03\x1b[Z").await;
    tty.until_frame("picker opens on high", |frame| {
        frame.contains("Shift+Tab cycle") && frame.contains("› high")
    })
    .await;
    tty.send("\x1b[Z").await;
    tty.until_frame("cycled and closed", |frame| {
        frame.contains("Thinking level: xhigh") && !frame.contains("Thinking (")
    })
    .await;
    tty.send("\x1b[Z").await;
    tty.until_frame("reopened at xhigh", |frame| {
        frame.contains("Enter select")
            && frame.contains("Shift+Tab cycle")
            && frame
                .lines()
                .any(|line| line.contains('›') && line.contains("xhigh"))
    })
    .await;
    tty.send("\x1b[Z").await;
    tty.until_visible("Thinking level: default").await;
    tty.send("\x1b[Z\x1b[F").await;
    tty.until_visible("Shift+Tab select").await;
    tty.send("\x1b[27u\x1b[Z").await;
    tty.until_visible("› default").await;
    tty.send("\x1b[F\r").await;
    tty.until_frame("accepted highlighted level", |s| {
        s.contains("Thinking level: xhigh") && !s.contains("Thinking (")
    })
    .await;
    tty.send("/quit\r").await;
    tty.done().await;
}

#[tokio::test]
async fn model_favorites_save_immediately_and_last_removal_restores_all() {
    let cli = Cli::new();
    let home = save(
        &cli,
        vec![route("alpha", "127.0.0.1:1"), route("beta", "127.0.0.1:1")],
    );
    let mut tty = Pty::open(&mut cli.cmd(["--no-session"]));
    tty.ready().await;
    tty.send("\x0cbeta").await;
    tty.until_frame("filtered favorite", |frame| {
        frame.contains("Ctrl+F favorite")
            && frame.contains("Model (1/1)")
            && model_row(frame, "beta", "local")
    })
    .await;
    tty.send("\x06").await;
    tty.until_visible("Ctrl+F unfavorite").await;
    assert_eq!(home.load().unwrap().enabled_models, ["local/beta"]);
    tty.send("\x15alpha").await;
    tty.until_frame("second favorite", |frame| {
        frame.contains("Ctrl+F favorite")
            && frame.contains("Model (1/1)")
            && model_row(frame, "alpha", "local")
    })
    .await;
    tty.send("\x06").await;
    tty.until_visible("Added to favorites").await;
    assert_eq!(
        home.load().unwrap().enabled_models,
        ["local/beta", "local/alpha"]
    );
    tty.send("\x03\x0c").await;
    tty.until_frame("favorites in saved order", |frame| {
        frame.contains("Model (2/2)")
            && frame.contains("Ctrl+F unfavorite")
            && model_row(frame, "beta", "local")
            && model_row(frame, "alpha", "local")
    })
    .await;
    tty.send("alpha\x06").await;
    tty.until_frame("unfavorited model still highlighted", |frame| {
        frame.contains("Ctrl+F favorite") && model_row(frame, "alpha", "local")
    })
    .await;
    assert_eq!(home.load().unwrap().enabled_models, ["local/beta"]);
    tty.send("\x15\x1b[H").await;
    tty.until_visible("Ctrl+F unfavorite").await;
    tty.send("\x06").await;
    tty.until_frame("all restored", |frame| {
        frame.contains("Removed from favorites")
            && frame.contains("Ctrl+F favorite")
            && model_row(frame, "alpha", "local")
            && model_row(frame, "beta", "local")
    })
    .await;
    assert!(home.load().unwrap().enabled_models.is_empty());
    tty.send("\x1b[27u/quit\r").await;
    tty.done().await;
}

#[tokio::test]
async fn model_favorites_leave_overrides_and_patterns_to_the_editor() {
    for (args, saved, edit) in [
        (
            vec!["--no-session", "--models", "local/alpha"],
            vec![],
            false,
        ),
        (vec!["--no-session"], vec!["local/*".to_owned()], false),
        (vec!["--no-session"], vec![], true),
    ] {
        let cli = Cli::new();
        let home = save(
            &cli,
            vec![route("alpha", "127.0.0.1:1"), route("beta", "127.0.0.1:1")],
        );
        home.update_config::<_, ConfigError>(|cfg| {
            cfg.enabled_models = saved.clone();
            Ok(())
        })
        .unwrap();
        let mut tty = Pty::open(&mut cli.cmd(args));
        tty.ready().await;
        if edit {
            tty.send("/selected-models\r").await;
            tty.until_visible("2 enabled").await;
            tty.send("beta\r").await;
            tty.until_visible("1 enabled").await;
            tty.send("\x03").await;
        }
        tty.send("\x0c").await;
        tty.until_model_row("alpha", "local").await;
        tty.send("\x06").await;
        tty.until_visible("Use Ctrl+E").await;
        assert_eq!(home.load().unwrap().enabled_models, saved);
        tty.send("\x05").await;
        tty.until_visible("Selected models").await;
        tty.send("\x1b[27u\x1b[27u/quit\r").await;
        tty.done().await;
    }
}

#[tokio::test]
async fn scoped_models_edit_cli_order_without_restricting_the_picker() {
    let cli = Cli::new();
    let home = save(
        &cli,
        ["a", "b", "c", "d"]
            .map(|m| route(m, "127.0.0.1:1"))
            .to_vec(),
    );
    let mut tty = Pty::open(&mut cli.cmd(["--no-session", "--models", "a,c,b,d"]));
    tty.ready().await;
    tty.send("/selected-models\r").await;
    tty.until_visible("2. c").await;
    tty.send("\x1b[F ").await;
    tty.until_visible("3 enabled").await;
    tty.send("local b\x1b[1;3A").await;
    tty.until_visible("3. b").await;
    tty.send("\x15\x1b[H\x1b[B\x1b[B\x1b[1;3A").await;
    tty.until_visible("2. b").await;
    tty.send("\x03").await;
    assert!(home.load().unwrap().enabled_models.is_empty());
    tty.send("\x10").await;
    tty.check_model("local/b").await;
    tty.send("\x0c").await;
    tty.until_model_row("d", "local").await;
    tty.send("local/d").await;
    tty.until_visible("Model (1/1)").await;
    tty.send("\r").await;
    tty.until("Model: local/d").await;
    tty.check_model("local/d").await;
    tty.send("\x10").await;
    tty.check_model("local/a").await;
    tty.send("/settings\r").await;
    tty.until_visible("Settings (").await;
    tty.send("models").await;
    tty.until_visible("No matches").await;
    tty.send("\x1b[27u\x1b[27u/model\r").await;
    tty.until_model_row("d", "local").await;
    tty.send("\x05").await;
    tty.until_visible("2. b").await;
    home.update_config::<_, ConfigError>(|cfg| {
        cfg.ui.show_tokens = true;
        Ok(())
    })
    .unwrap();
    tty.send("\x13").await;
    tty.until_visible("saved to config.json").await;
    tty.send("\x1b[27u").await;
    tty.until_model_row("d", "local").await;
    tty.send("\x1b[27u/quit\r").await;
    tty.done().await;
    let cfg = home.load().unwrap();
    assert_eq!(cfg.enabled_models, ["a", "b", "c"]);
    assert!(cfg.ui.show_tokens);
}

#[tokio::test]
async fn scoped_models_edit_filtered_matches_and_a_whole_provider_in_place() {
    let cli = Cli::new();
    let mut routes = vec![route("alpha", "127.0.0.1:1"), route("beta", "127.0.0.1:1")];
    for name in ["alpha", "gamma"] {
        let mut r = route(name, "127.0.0.1:1");
        r.provider = "lab".into();
        routes.push(r);
    }
    let home = save(&cli, routes);
    let mut tty = Pty::open(&mut cli.cmd(["--no-session"]));
    tty.ready().await;
    tty.send("/sel").await;
    tty.until_visible("/selected-models").await;
    tty.send("\t\r").await;
    tty.until_visible("4 enabled").await;
    tty.send("local/loc").await;
    tty.until_visible("No matches").await;
    tty.send("\x18\x15").await;
    tty.until_frame("empty filter cleared no models", |frame| {
        frame.contains("4 enabled") && frame.contains("beta")
    })
    .await;
    tty.send("\x18alpha\x01\x13").await;
    tty.until_visible("saved to config.json").await;
    assert_eq!(
        home.load().unwrap().enabled_models,
        ["lab/alpha", "local/alpha"]
    );
    tty.send("\x1b[1;3B\x10").await;
    tty.until_visible("3 enabled").await;
    tty.send("\x13").await;
    tty.until_visible("saved to config.json").await;
    assert_eq!(
        home.load().unwrap().enabled_models,
        ["local/alpha", "lab/alpha", "lab/gamma"]
    );
    tty.send("\x03/quit\r").await;
    tty.done().await;
}

#[tokio::test]
async fn removing_the_last_favorite_of_a_provider_preserves_the_filter() {
    let cli = Cli::new();
    let mut lab = route("test", "127.0.0.1:1");
    lab.provider = "lab".into();
    save(&cli, vec![route("test", "127.0.0.1:1"), lab]);
    let mut tty = Pty::open(&mut cli.cmd(["--no-session", "--models", "lab/test,local/test"]));
    tty.ready().await;
    tty.send("\x0c").await;
    tty.until_model_row("test", "lab").await;
    tty.send("\t").await;
    tty.until_visible("All providers").await;
    tty.send("lab").await;
    tty.until_visible("Filter by provider (1/1)").await;
    tty.send("\r").await;
    tty.until_visible("Model (1/1) · lab").await;
    tty.send("\x05").await;
    tty.until_visible("2 enabled").await;
    tty.send("\r").await;
    tty.until_visible("1 enabled").await;
    tty.send("\x1b[27u").await;
    tty.until_frame("same provider after list edit", |frame| {
        frame.contains("Model (1/1) · lab") && model_row(frame, "test", "lab")
    })
    .await;
    tty.send("\x1b[27u/quit\r").await;
    tty.done().await;
}

#[tokio::test]
async fn missing_favorite_can_be_removed_from_the_list_editor() {
    let cli = Cli::new();
    let home = save(&cli, vec![route("a", "127.0.0.1:1")]);
    home.update_config::<_, ConfigError>(|cfg| {
        cfg.enabled_models = vec!["local/a".into(), "local/missing".into()];
        Ok(())
    })
    .unwrap();
    let mut tty = Pty::open(&mut cli.cmd(["--no-session"]));
    tty.ready().await;
    tty.send("\x0cmissing").await;
    tty.until_visible("No matches").await;
    tty.send("\x05").await;
    tty.until_visible("Selected models").await;
    tty.send("missing").await;
    tty.until_frame("filtered missing favorite", |frame| {
        frame.contains("unavailable") && frame.lines().any(|line| line.trim() == "missing")
    })
    .await;
    tty.send("\r").await;
    tty.until_visible("session only").await;
    tty.send("\x13").await;
    tty.until_visible("saved to config.json").await;
    assert_eq!(home.load().unwrap().enabled_models, ["local/a"]);
    tty.send("\x03").await;
    tty.until_visible("No matches").await;
    tty.send("\x03/quit\r").await;
    tty.done().await;
}

#[tokio::test]
async fn scoped_models_failed_save_keeps_session_and_concurrent_edit() {
    let cli = Cli::new();
    let home = save(
        &cli,
        ["a", "b", "c"].map(|m| route(m, "127.0.0.1:1")).to_vec(),
    );
    let mut tty = Pty::open(&mut cli.cmd(["--no-session", "--models", "a,c,missing*"]));
    tty.ready().await;
    tty.send("/selected-models\r").await;
    tty.until_visible("missing*").await;
    home.update_config::<_, ConfigError>(|cfg| {
        cfg.enabled_models = vec!["b".into()];
        Ok(())
    })
    .unwrap();
    tty.send("\x13").await;
    tty.until_visible("Could not save model selection").await;
    tty.send("\x1b[27u\x10").await;
    tty.check_model("local/c").await;
    assert_eq!(home.load().unwrap().enabled_models, ["b"]);
    tty.send("/selected-models\r").await;
    tty.until_visible("Selected models").await;
    tty.send("\x01\x13").await;
    tty.until_visible("saved to config.json").await;
    tty.send("\x1b[27u/quit\r").await;
    tty.done().await;
    assert!(home.load().unwrap().enabled_models.is_empty());
}

#[tokio::test]
async fn selected_models_keep_dynamic_groups_across_edits_and_new_routes() {
    let cli = Cli::new();
    let mut other = route("extra", "127.0.0.1:1");
    other.provider = "lab".into();
    let home = save(
        &cli,
        vec![route("a", "127.0.0.1:1"), route("b", "127.0.0.1:1"), other],
    );
    home.update_config::<_, ConfigError>(|cfg| {
        cfg.enabled_models = vec!["local/*".into(), "offline/*".into()];
        Ok(())
    })
    .unwrap();
    let mut tty = Pty::open(&mut cli.cmd(["--no-session"]));
    tty.ready().await;
    tty.send("/selected-models\r").await;
    tty.until_visible("2 enabled").await;
    tty.send("local/\x01\x13").await;
    tty.until_visible("saved to config.json").await;
    assert_eq!(
        home.load().unwrap().enabled_models,
        ["local/*", "offline/*"]
    );
    tty.send("\x15lab/extra\r\x13").await;
    tty.until_visible("saved to config.json").await;
    assert_eq!(
        home.load().unwrap().enabled_models,
        ["local/*", "offline/*", "lab/extra"]
    );
    tty.send("\x03/quit\r").await;
    tty.done().await;

    home.update_config::<_, ConfigError>(|cfg| {
        cfg.update_route(route("c", "127.0.0.1:1"));
        Ok(())
    })
    .unwrap();
    let mut tty = Pty::open(&mut cli.cmd(["--no-session"]));
    tty.ready().await;
    for id in ["local/b", "local/c", "lab/extra"] {
        tty.send("\x10").await;
        tty.check_model(id).await;
    }
    tty.send("/selected-models\r").await;
    tty.until_visible("3. c").await;
    tty.send("local/\x1b[H\x1b[B\x1b[1;3A\x13").await;
    tty.until_visible("saved to config.json").await;
    let reordered = ["local/b", "local/*", "offline/*", "lab/extra"];
    assert_eq!(home.load().unwrap().enabled_models, reordered);
    tty.send("b\r\x1b[115;5:1u\x1b[115;5:2u\x1b[115;5:2u").await;
    tty.until_visible("Ctrl+S again").await;
    // Paste bypasses the picker key handler but still cancels confirmation.
    tty.send("\x1b[200~x\x1b[201~").await;
    tty.until_visible("local/bx").await;
    assert_eq!(home.load().unwrap().enabled_models, reordered);
    tty.send("\x13").await;
    tty.until_visible("Ctrl+S again").await;
    assert_eq!(home.load().unwrap().enabled_models, reordered);
    tty.send("\x13").await;
    tty.until_visible("saved to config.json").await;
    assert_eq!(
        home.load().unwrap().enabled_models,
        ["local/a", "local/c", "offline/*", "lab/extra"]
    );
    tty.send("\x03/quit\r").await;
    tty.done().await;
}

#[tokio::test]
async fn model_cycle_follows_the_first_matching_pattern_in_both_directions() {
    let cli = Cli::new();
    let home = save(
        &cli,
        ["a", "b", "c"].map(|m| route(m, "127.0.0.1:1")).to_vec(),
    );
    let mut tty = Pty::open(&mut cli.cmd(["--no-session", "--models", "a,local/c,local/*"]));
    tty.ready().await;
    for (key, model) in [("\x10", "c"), ("\x10", "b"), ("\x10", "a"), ("\x1bp", "b")] {
        tty.send(key).await;
        tty.check_model(&format!("local/{model}")).await;
        assert_eq!(active(&home).model, "a");
    }
    tty.send("/quit\r").await;
    tty.done().await;
}

#[tokio::test]
async fn discovered_literal_effort_suffix_is_the_same_request_on_cli_and_terminal() {
    let sock = listen().await;
    let cli = Cli::new();
    let home = save(&cli, vec![route("next", sock.local_addr().unwrap())]);
    let mut tty = Pty::open(&mut cli.cmd(["--no-session"]));
    tty.ready().await;
    tty.send("\x0c").await;
    let mut conn = model_list_request(&sock, false).await;
    let body = r#"{"data":[{"id":"next:high"}]}"#;
    conn.write_all(
        format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )
        .as_bytes(),
    )
    .await
    .unwrap();
    tty.until_model_row("next:high", "local").await;
    tty.send("\x1b[27u").await;
    let bare = cli
        .run(&[
            "--no-session",
            "--model",
            "next:high",
            "-p",
            "must not guess",
        ])
        .await;
    assert!(!bare.status.success());
    assert!(String::from_utf8_lossy(&bare.stderr).contains("local/next:high"));
    let spec = "local/next:high";
    let args = ["--no-session", "--model", spec, "-p", "check"];
    let serve = async {
        let (mut conn, req) = request(&sock).await;
        say(&mut conn, "checked").await;
        req
    };
    let (out, headless) = tokio::join!(cli.run(&args), serve);
    success(out);
    assert!(home.load().unwrap().route("local", "next:high").is_none());
    tty.send(&format!("/model {spec}\rcheck\r")).await;
    let (mut conn, interactive) = request(&sock).await;
    say(&mut conn, "checked").await;
    tty.until("checked").await;
    tty.send("/quit\r").await;
    tty.done().await;
    for req in [interactive, headless] {
        assert_eq!(req["model"], "next:high");
        assert!(req.get("reasoning_effort").is_none());
    }
}

#[tokio::test]
async fn unsupported_saved_effort_can_be_removed_without_applying_it() {
    let sock = listen().await;
    let cli = Cli::new();
    let mut base = route("base", sock.local_addr().unwrap());
    base.default_effort = Some(Effort::Max);
    let home = save(&cli, vec![base]);
    let mut tty = Pty::open(&mut cli.cmd(["--no-session"]));
    tty.ready().await;
    tty.send("/thinking\r").await;
    tty.until_frame("saved max unavailable", |frame| {
        frame.contains("saved max unavailable") && frame.contains("Backspace remove default")
    })
    .await;
    tty.send("\x7f").await;
    tty.until_frame("stale preference removed", |frame| {
        frame.contains("Thinking") && !frame.contains("saved max unavailable")
    })
    .await;
    assert_eq!(active(&home).default_effort, None);
    tty.send("\x1b[27ucheck\r").await;
    let (mut conn, req) = request(&sock).await;
    assert!(req.get("reasoning_effort").is_none());
    say(&mut conn, "checked").await;
    tty.until("checked").await;
    tty.send("/quit\r").await;
    tty.done().await;
}

#[tokio::test]
async fn thinking_picker_does_not_overwrite_a_concurrent_preference() {
    let cli = Cli::new();
    let mut base = route("base", "127.0.0.1:1");
    base.default_effort = Some(Effort::High);
    let home = save(&cli, vec![base.clone()]);
    let mut tty = Pty::open(&mut cli.cmd(["--no-session"]));
    tty.ready().await;
    tty.send("/thinking\r").await;
    tty.until_visible("Backspace remove default").await;
    home.update_config::<_, ConfigError>(|cfg| {
        base.default_effort = Some(Effort::Low);
        cfg.update_route(base);
        Ok(())
    })
    .unwrap();
    tty.send("\x7f").await;
    tty.until_visible("Model settings changed; /reload").await;
    assert_eq!(active(&home).default_effort, Some(Effort::Low));
    tty.send("\x1b[27u/reload\r").await;
    tty.until_visible("Reloaded configuration").await;
    tty.send("/thinking\r").await;
    tty.until_visible("low  default").await;
    tty.send("\x13").await;
    tty.until_visible("Backspace remove default").await;
    assert_eq!(active(&home).default_effort, Some(Effort::High));
    tty.send("\x1b[27u/quit\r").await;
    tty.done().await;
}

#[tokio::test]
async fn background_report_wakes_waiting_parent_without_submitting_the_draft() {
    let cli = Cli::new();
    let parent = listen().await;
    let worker = listen().await;
    save(
        &cli,
        vec![
            route("parent", parent.local_addr().unwrap()),
            route("worker", worker.local_addr().unwrap()),
        ],
    );
    let mut tty = Pty::open(&mut cli.cmd([
        "--no-session",
        "--model",
        "local/parent",
        "--tools",
        "+subagent",
    ]));
    tty.ready().await;
    tty.send("start review\r").await;
    extensions::call(
        &parent,
        "subagent",
        json!({"prompt":"inspect","model":"local/worker","tools":[],"background":true}),
    )
    .await;
    let (mut child, _) = request(&worker).await;
    let (mut conn, req) = request(&parent).await;
    assert!(req["messages"].to_string().contains("accepted"));
    say(&mut conn, "other work finished").await;
    tty.until_visible("other work finished").await;
    tty.send("parked draft").await;
    tty.until_visible("parked draft").await;
    say(&mut child, "child-marker").await;
    let (mut conn, req) = request(&parent).await;
    let messages = req["messages"].to_string();
    assert_eq!(messages.matches("child-marker").count(), 1);
    assert!(!messages.contains("parked draft"));
    say(&mut conn, "review integrated").await;
    tty.until_idle("review integrated").await;
    assert!(tty.parser.screen().contents().contains("parked draft"));
    tty.send("\x15/quit\r").await;
    tty.done().await;
}

async fn message(conn: &mut tokio::net::TcpStream, id: &str, args: Value) {
    respond(
        conn,
        &[
            json!({"choices":[{"index":0,"delta":{"tool_calls":[
                {"index":0,"id":id,"function":{"name":"message","arguments":args.to_string()}}
            ]}}]}),
            json!({"choices":[{"index":0,"finish_reason":"tool_calls"}]}),
        ],
    )
    .await;
}

#[tokio::test]
async fn local_group_routes_between_independent_terminals_only_while_live() {
    fn result(req: &Value) -> Value {
        let tool = req["messages"]
            .as_array()
            .unwrap()
            .iter()
            .rev()
            .find(|v| v["role"] == "tool")
            .unwrap();
        serde_json::from_str(tool["content"].as_str().unwrap()).unwrap()
    }
    let name = uuid::Uuid::now_v7().simple().to_string();
    let dir = PathBuf::from(format!(
        "/tmp/ion-peers-{}/{}",
        rustix::process::geteuid().as_raw(),
        name
    ));
    let a = Cli::new();
    let b = Cli::new();
    let private = Cli::new();
    let alice = listen().await;
    let bob = listen().await;
    let other = listen().await;
    for (cli, sock) in [(&a, &alice), (&b, &bob), (&private, &other)] {
        save(cli, vec![route("base", sock.local_addr().unwrap())]);
    }
    let flags = ["--no-session", "--tools", "+message", "--peer-group", &name];
    let mut one = Pty::open(&mut a.cmd(flags));
    let mut two = Pty::open(&mut b.cmd(flags));
    let mut isolated = Pty::open(&mut private.cmd(&flags[..3]));
    for tty in [&mut one, &mut two, &mut isolated] {
        tty.ready().await;
        tty.send("independent task\r").await;
    }
    let (mut from, _) = request(&alice).await;
    let (mut to, _) = request(&bob).await;
    let (mut outside, _) = request(&other).await;
    message(&mut outside, "private", json!({"action":"list"})).await;
    let (mut outside, req) = request(&other).await;
    assert_eq!(result(&req), json!([]));
    message(&mut from, "here", json!({"action":"list","cwd":"."})).await;
    let (mut from, req) = request(&alice).await;
    assert_eq!(result(&req), json!([]));
    message(&mut from, "all", json!({"action":"list"})).await;
    let (mut from, req) = request(&alice).await;
    let peers = result(&req);
    assert_eq!(peers.as_array().unwrap().len(), 1);
    assert_eq!(peers[0]["cwd"], json!(b.path().canonicalize().unwrap()));
    let run = &peers[0]["run"];
    message(
        &mut outside,
        "guess",
        json!({"action":"send","to":run,"message":"private-marker"}),
    )
    .await;
    let (mut outside, req) = request(&other).await;
    assert!(
        req["messages"]
            .to_string()
            .contains("not a live messaging peer")
    );
    say(&mut outside, "private done").await;
    message(
        &mut from,
        "note",
        json!({"action":"send","to":run,"message":"quiet-marker","quiet":true}),
    )
    .await;
    let (mut from, req) = request(&alice).await;
    assert_eq!(result(&req)["accepted"], true);
    message(
        &mut from,
        "ask",
        json!({"action":"ask","to":run,"message":"which branch?"}),
    )
    .await;
    // Wait for acceptance before releasing the recipient's in-flight request.
    two.until_visible("which branch?").await;
    say(&mut to, "first answer").await;
    let (mut to, req) = request(&bob).await;
    let history = req["messages"].to_string();
    assert!(!history.contains("private-marker"));
    assert_eq!(history.matches("quiet-marker").count(), 1);
    let header = history.split_once("Agent question ").unwrap().1;
    let (id, from) = header.split_once(" from run ").unwrap();
    let sender = from.split_once('.').unwrap().0;
    message(
        &mut to,
        "reply",
        json!({"action":"reply","question":id,"to":sender,"message":"use main"}),
    )
    .await;
    let (mut to, req) = request(&bob).await;
    assert_eq!(result(&req)["accepted"], true);
    let (mut from, req) = request(&alice).await;
    assert_eq!(result(&req)["wait"], "answered");
    let history = req["messages"].to_string();
    assert_eq!(history.matches("use main").count(), 1);
    assert!(history.contains(&format!("reply to {id}")) && history.contains(run.as_str().unwrap()));
    say(&mut to, "remote done").await;
    two.until_idle("remote done").await;
    two.send("another task\r").await;
    let (mut next, _) = request(&bob).await;
    message(
        &mut from,
        "old",
        json!({"action":"send","to":run,"message":"stale-marker"}),
    )
    .await;
    let (mut from, req) = request(&alice).await;
    assert!(
        req["messages"]
            .to_string()
            .contains("not a live messaging peer")
    );
    say(&mut from, "sender done").await;
    say(&mut next, "second done").await;
    for (tty, done) in [
        (&mut one, "sender done"),
        (&mut two, "second done"),
        (&mut isolated, "private done"),
    ] {
        tty.until_idle(done).await;
        tty.send("/quit\r").await;
    }
    one.done().await;
    two.done().await;
    isolated.done().await;
    fs::remove_dir(dir).unwrap();
}

#[tokio::test]
async fn agent_question_wakes_parent_and_reply_reaches_only_the_asking_run() {
    let cli = Cli::new();
    let parent = listen().await;
    let worker = listen().await;
    save(
        &cli,
        vec![
            route("parent", parent.local_addr().unwrap()),
            route("worker", worker.local_addr().unwrap()),
        ],
    );
    let mut tty = Pty::open(&mut cli.cmd([
        "--no-session",
        "--model",
        "local/parent",
        "--tools",
        "+subagent,+message",
    ]));
    tty.ready().await;
    tty.send("start review\r").await;
    extensions::call(
        &parent,
        "subagent",
        json!({
            "prompt":"inspect","model":"local/worker","background":true
        }),
    )
    .await;
    let (mut child, initial) = request(&worker).await;
    let tools = initial["tools"].as_array().unwrap();
    assert!(tools.iter().any(|t| t["function"]["name"] == "message"));
    assert!(!tools.iter().any(|t| t["function"]["name"] == "subagent"));
    let (mut conn, launch) = request(&parent).await;
    let receipt = launch["messages"].as_array().unwrap().last().unwrap();
    let run =
        serde_json::from_str::<Value>(receipt["content"].as_str().unwrap()).unwrap()["run"].clone();
    say(&mut conn, "independent work done").await;
    tty.until_visible("independent work done").await;
    message(
        &mut child,
        "note",
        json!({"action":"send","to":"parent","quiet":true,"message":"checked inputs"}),
    )
    .await;
    let (mut child, accepted) = request(&worker).await;
    assert!(accepted["messages"].to_string().contains("accepted"));
    message(
        &mut child,
        "ask",
        json!({"action":"ask","to":"parent","message":"which format?"}),
    )
    .await;
    let (mut conn, question) = request(&parent).await;
    let messages = question["messages"].to_string();
    assert!(messages.contains("checked inputs") && messages.contains("which format?"));
    let header = messages.split_once("Agent question ").unwrap().1;
    let (id, from) = header.split_once(" from run ").unwrap();
    assert!(from.starts_with(run.as_str().unwrap()));
    let reply = json!({"action":"reply","to":run,"question":id,"message":"use TSV"});
    message(&mut conn, "reply", reply.clone()).await;
    let (mut child, answer) = request(&worker).await;
    let messages = answer["messages"].to_string();
    assert_eq!(messages.matches("use TSV").count(), 1);
    assert!(messages.contains("answered") && messages.contains(&format!("reply to {id}")));
    let (mut conn, _) = request(&parent).await;
    message(&mut conn, "again", reply).await;
    let (mut conn, duplicate) = request(&parent).await;
    assert!(
        duplicate["messages"]
            .to_string()
            .contains("not an open question")
    );
    say(&mut conn, "decision sent").await;
    tty.until_visible("decision sent").await;
    say(&mut child, "checked TSV").await;
    let (mut conn, final_req) = request(&parent).await;
    assert_eq!(
        final_req["messages"]
            .to_string()
            .matches("checked TSV")
            .count(),
        1
    );
    say(&mut conn, "clarification integrated").await;
    tty.until_idle("clarification integrated").await;
    tty.send("/quit\r").await;
    tty.done().await;
}

#[tokio::test]
async fn filtered_efforts_apply_to_launch_picker_and_child_requests() {
    let cli = Cli::new();
    let sock = listen().await;
    let mut base = route("base", sock.local_addr().unwrap());
    base.enabled_efforts = Some(vec![Effort::Low, Effort::High]);
    base.default_effort = Some(Effort::High);
    let mut alt = base.for_model("other", None);
    alt.enabled_efforts = Some(vec![Effort::Medium]);
    let home = save(&cli, vec![base.clone(), alt]);
    for args in [["--thinking", "medium"], ["--model", "local/base:off"]] {
        let out = cli.run(&[args[0], args[1], "-p", "no request"]).await;
        assert!(!out.status.success());
        assert!(String::from_utf8_lossy(&out.stderr).contains("unsupported"));
    }
    let mut tty = Pty::open(&mut cli.cmd(["--no-session", "--tools", "+subagent"]));
    tty.ready().await;
    tty.send("/thinking medium\r").await;
    tty.until_visible("Available: default, low, high").await;
    tty.send("/thinking low\r").await;
    tty.until_visible("Thinking level: low").await;
    tty.send("/thinking\r").await;
    tty.until_visible("Ctrl+S save default").await;
    tty.send("\x1b[B").await;
    tty.until_visible("› high").await;
    tty.send("\x1b[27u").await;
    for (n, (args, expected)) in [
        (
            json!({"prompt":"a","model":"local/base"}),
            Some(("base", "low")),
        ),
        (
            json!({"prompt":"b","thinking":"high"}),
            Some(("base", "high")),
        ),
        (
            json!({"prompt":"c","model":"local/other","thinking":"medium"}),
            Some(("other", "medium")),
        ),
        (
            json!({"prompt":"d","model":"local/other","thinking":"low"}),
            None,
        ),
        (json!({"prompt":"e","thinking":"medium"}), None),
    ]
    .into_iter()
    .enumerate()
    {
        tty.send("delegate\r").await;
        let req = extensions::call(&sock, "subagent", args).await;
        assert_eq!(req["reasoning_effort"], "low");
        if let Some((model, level)) = expected {
            let (mut conn, req) = request(&sock).await;
            assert_eq!(req["model"], model);
            assert_eq!(req["reasoning_effort"], level);
            say(&mut conn, "child finished").await;
        }
        let (mut conn, req) = request(&sock).await;
        assert_eq!(req["model"], "base");
        assert_eq!(req["reasoning_effort"], "low");
        let result = req["messages"]
            .as_array()
            .unwrap()
            .last()
            .unwrap()
            .to_string();
        assert!(
            result.contains(if expected.is_some() {
                "child finished"
            } else {
                "unsupported"
            }),
            "{result}"
        );
        let answer = format!("done {n}");
        say(&mut conn, &answer).await;
        tty.until(&answer).await;
    }
    tty.send("/quit\r").await;
    tty.done().await;
    assert_eq!(active(&home), base);
}

#[tokio::test]
async fn thinking_preferences_are_independent_of_session_effort() {
    let sock = listen().await;
    let cli = Cli::new();
    let mut base = route("base", sock.local_addr().unwrap());
    base.default_effort = Some(Effort::High);
    let home = save(&cli, vec![base.clone()]);
    let mut tty = Pty::open(&mut cli.cmd(["--no-session"]));
    tty.ready().await;
    tty.send("/thinking low\r").await;
    tty.until_visible("Thinking level: low").await;
    tty.send("/thinking\r").await;
    tty.until_visible("Ctrl+S save default").await;
    tty.send("\x1b[B").await;
    tty.until_visible("› medium").await;
    tty.send("\x13").await;
    tty.until_visible("Backspace remove default").await;
    assert_eq!(active(&home).default_effort, Some(Effort::Medium));
    tty.send("\x7f").await;
    tty.until_visible("Ctrl+S save default").await;
    assert_eq!(active(&home).default_effort, None);
    tty.send("\x1b[27u\x0c").await;
    model_list_request(&sock, false)
        .await
        .write_all(
            b"HTTP/1.1 200 OK\r\nContent-Length: 11\r\nConnection: close\r\n\r\n{\"data\":[]}",
        )
        .await
        .unwrap();
    tty.until_visible("→ options").await;
    tty.send("\x1b[C").await;
    tty.until_visible("› low").await;
    tty.send("\x1b[27u\x1b[27ucheck\r").await;
    let (mut conn, req) = request(&sock).await;
    assert_eq!(req["reasoning_effort"], "low");
    say(&mut conn, "checked").await;
    tty.until("checked").await;
    tty.send("/quit\r").await;
    tty.done().await;

    let serve = async {
        let (mut conn, req) = request(&sock).await;
        say(&mut conn, "checked").await;
        req
    };
    let (out, req) = tokio::join!(cli.run(&["--no-session", "-p", "fresh"]), serve);
    success(out);
    assert!(req.get("reasoning_effort").is_none());
}

#[tokio::test]
async fn model_suffix_remembers_effort_without_overriding_literal_ids() {
    let sock = listen().await;
    let cli = Cli::new();
    let addr = sock.local_addr().unwrap();
    let mut base = route("vendor/model", addr);
    base.default_effort = Some(Effort::Medium);
    let home = save(&cli, vec![base.clone(), route("vendor/model:high", addr)]);
    let mut tty = Pty::open(&mut cli.cmd(["--no-session"]));
    tty.ready().await;
    // A completed "local/vendor/model:high" would name a different route.
    tty.send("/model local/vendor/mod:high\t\r").await;
    let mut discovery = model_list_request(&sock, false).await;
    discovery
        .write_all(
            b"HTTP/1.1 200 OK\r\nContent-Length: 11\r\nConnection: close\r\n\r\n{\"data\":[]}",
        )
        .await
        .unwrap();
    tty.until_frame("effort query in picker", |frame| {
        frame.contains("local/vendor/mod:high") && frame.contains("Enter select")
    })
    .await;
    tty.send("\rcheck\r").await;
    let (mut conn, req) = request(&sock).await;
    assert_eq!(req["model"], "vendor/model");
    assert_eq!(req["reasoning_effort"], "high");
    say(&mut conn, "collision checked").await;
    tty.until("collision checked").await;
    for (spec, model, effort) in [
        ("vendor/model:high", "vendor/model:high", None),
        ("vendor/model:low \t", "vendor/model", Some("low")),
        ("vendor/model:low", "vendor/model", Some("low")),
        ("local/vendor/model:off", "vendor/model", None),
    ] {
        tty.send(&format!("/model {spec}\rcheck\r")).await;
        let (mut conn, req) = request(&sock).await;
        assert_eq!(req["model"], model);
        assert_eq!(req["reasoning_effort"].as_str(), effort);
        say(&mut conn, "checked").await;
        tty.until("checked").await;
    }
    base.default_effort = Some(Effort::Off);
    assert_eq!(active(&home), base);
    tty.send("/quit\r").await;
    tty.done().await;
}

#[tokio::test]
async fn unsupported_suffix_is_rejected_before_switching() {
    let cli = Cli::new();
    let first = route("first", "127.0.0.1:1");
    let mut second = route("gemini-4-argon", "127.0.0.1:1");
    second.wire = WireFormat::Gemini;
    save(&cli, vec![first, second]);
    let spec = "local/gemini-4-argon:xhigh";
    let out = cli.run(&["--model", spec, "-p", "fixture"]).await;
    assert!(!out.status.success());
    let msg = "Thinking level xhigh is unsupported";
    assert!(String::from_utf8_lossy(&out.stderr).contains(msg));
    let mut tty = Pty::open(&mut cli.cmd(["--no-session"]));
    tty.ready().await;
    tty.send(&format!("/model {spec}\r")).await;
    tty.until(msg).await;
    tty.check_model("local/first").await;
    tty.send("/quit\r").await;
    tty.done().await;
}

#[tokio::test]
async fn bare_model_stays_ambiguous_without_catalog_credentials() {
    let cli = Cli::new();
    save(
        &cli,
        vec![
            route("first", "127.0.0.1:1"),
            route("gpt-6.3-astra", "127.0.0.1:1"),
        ],
    );
    let mut tty = Pty::open(&mut cli.cmd(["--no-session"]));
    tty.ready().await;
    tty.send("/model gpt-6.3-astra:low\r").await;
    tty.until("Model (").await;
    tty.until_model_row("gpt-6.3-astra", "openai").await;
    tty.send("\x03/quit\r").await;
    tty.done().await;
}

#[tokio::test]
async fn scoped_models_disable_only_the_selected_case_variant() {
    let cli = Cli::new();
    let home = save(
        &cli,
        ["foo", "Foo"].map(|m| route(m, "127.0.0.1:1")).to_vec(),
    );
    let mut tty = Pty::open(&mut cli.cmd(["--no-session"]));
    tty.ready().await;
    tty.send("/selected-models\r").await;
    tty.until_visible("2. foo").await;
    tty.send("\r\x13").await;
    tty.until_visible("saved to config.json").await;
    assert_eq!(home.load().unwrap().enabled_models, ["local/foo"]);
    tty.send("\x1b[27u\x10").await;
    // The status diff reuses cells from the save confirmation.
    tty.until("other model").await;
    tty.send("/quit\r").await;
    tty.done().await;
}

#[tokio::test]
async fn qualified_model_preserves_case_when_folded_ids_collide() {
    let cli = Cli::new();
    let home = save(
        &cli,
        ["test", "Test"].map(|m| route(m, "127.0.0.1:1")).to_vec(),
    );
    let mut tty = Pty::open(&mut cli.cmd(["--no-session"]));
    tty.ready().await;
    tty.send("/model local/Test\r").await;
    tty.check_model("local/Test").await;
    tty.send("/model LOCAL/TEST\r").await;
    tty.until("Model (").await;
    assert_eq!(active(&home).model, "test");
    tty.send("\x03/quit\r").await;
    tty.done().await;
}

#[tokio::test]
async fn qualified_cycle_scope_does_not_limit_the_full_picker() {
    let cli = Cli::new();
    let mut peer = route("local/test", "127.0.0.1:1");
    peer.provider = "peer".into();
    let home = save(&cli, vec![route("test", "127.0.0.1:1"), peer]);
    let mut tty = Pty::open(&mut cli.cmd(["--no-session", "--models", "local/test"]));
    tty.ready().await;
    tty.send("\x10").await;
    tty.until_visible("No other model available").await;
    tty.send("/model peer/local/test\r").await;
    tty.check_model("peer/local/test").await;
    tty.send("\x10").await;
    tty.check_model("local/test").await;
    assert_eq!(active(&home).provider, "local");
    tty.send("/quit\r").await;
    tty.done().await;
}

#[tokio::test]
async fn missing_qualified_model_does_not_silently_select_a_proxy() {
    let cli = Cli::new();
    let first = route("first", "127.0.0.1:1");
    let proxy = |model| Route {
        provider: "proxy".into(),
        ..route(model, "127.0.0.1:1")
    };
    let home = save(
        &cli,
        vec![
            first.clone(),
            proxy("local/test"),
            proxy("openai/test"),
            proxy("vendor/test"),
        ],
    );
    let mut tty = Pty::open(&mut cli.cmd(["--no-session", "--models", "LOCAL/test,openai/test"]));
    tty.ready().await;
    tty.send("\x10").await;
    tty.until_visible("No other model available").await;
    for id in ["local/test", "openai/test", "local/local"] {
        tty.send(&format!("/model {id}\r")).await;
        tty.until_visible("No matches").await;
        tty.send("\r\x13x").await;
        tty.until_visible(&format!("{id}x")).await;
        assert_eq!(active(&home), first);
        tty.send("\x03").await;
    }
    tty.send("/model vendor/test\r").await;
    tty.until("Model: proxy/vendor/test").await;
    assert_eq!(active(&home), first);
    tty.send("/quit\r").await;
    tty.done().await;
}

#[tokio::test]
async fn model_pin_and_last_selection_survive_restarts_but_cycling_does_not() {
    let cli = Cli::new();
    let home = save(
        &cli,
        vec![route("alpha", "127.0.0.1:1"), route("beta", "127.0.0.1:1")],
    );
    let mut tty = Pty::open(&mut cli.cmd(["--no-session"]));
    tty.ready().await;
    tty.send("/model beta\r").await;
    tty.until_visible("Model: local/beta").await;
    assert_eq!(active(&home).model, "alpha");
    tty.send("/new\r").await;
    tty.check_model("local/alpha").await;
    tty.send("\x0calpha").await;
    tty.until_frame("filtered unpin target", |frame| {
        frame.contains("Model (1/1)")
            && frame.contains("Ctrl+S unpin default")
            && model_row(frame, "alpha", "local")
    })
    .await;
    tty.send("\x13").await;
    tty.until_visible("Unpinned model: local/alpha").await;
    assert!(home.load().unwrap().default_model.is_none());
    tty.send("\x15beta").await;
    tty.until_visible("Model (1/1)").await;
    tty.send("\r").await;
    tty.until_visible("Model: local/beta").await;
    assert_eq!(
        home.load().unwrap().last_model.as_deref(),
        Some("local/beta")
    );
    tty.send("\x10").await;
    tty.check_model("local/alpha").await;
    tty.send("\x04").await;
    tty.done().await;

    let mut tty = Pty::open(&mut cli.cmd(["--no-session"]));
    tty.ready().await;
    tty.check_model("local/beta").await;
    tty.send("\x0calpha").await;
    tty.until_frame("filtered pin target", |frame| {
        frame.contains("Model (1/1)")
            && frame.contains("Ctrl+S pin default")
            && model_row(frame, "alpha", "local")
    })
    .await;
    tty.send("\x13").await;
    tty.until_frame("pinned without switching", |frame| {
        frame.contains("Default model: local/alpha")
            && frame.contains("★ alpha")
            && !frame.contains("✓★ alpha")
    })
    .await;
    let cfg = home.load().unwrap();
    assert_eq!(cfg.default_model.as_deref(), Some("local/alpha"));
    assert_eq!(cfg.last_model.as_deref(), Some("local/beta"));
    tty.send("\x13").await;
    tty.until_frame("unpinned without switching", |frame| {
        frame.contains("Unpinned model: local/alpha") && !frame.contains("★ alpha")
    })
    .await;
    assert_eq!(active(&home).model, "beta");
    tty.send("\x03").await;
    tty.until("\x1b[?2026l").await;
    tty.check_model("local/beta").await;
    tty.send("\x04").await;
    tty.done().await;
}

#[tokio::test]
async fn completed_model_command_reopens_from_up_arrow_history() {
    let cli = Cli::new();
    save(
        &cli,
        vec![route("alpha", "127.0.0.1:1"), route("beta", "127.0.0.1:1")],
    );
    let mut tty = Pty::open(&mut cli.cmd(["--no-session"]));
    tty.ready().await;
    tty.send("/model\r").await;
    tty.until_model_row("beta", "local").await;
    tty.send("beta").await;
    tty.until_visible("Model (1/1)").await;
    tty.send("\r").await;
    tty.until_visible("Model: local/beta").await;
    tty.send("\x1b[A\r").await;
    tty.until_model_row("alpha", "local").await;
    tty.send("\x1b[27u\x04").await;
    tty.done().await;
}

#[tokio::test]
async fn model_browsing_groups_providers_and_preserves_version_order_during_search() {
    let cli = Cli::new();
    let routes = [
        ("zulu", "seed"),
        ("local", "qwen4.9"),
        ("local", "qwen4.10"),
        ("local", "qwen4"),
        ("local", "qwen3"),
        ("alpha", "other"),
    ]
    .map(|(provider, model)| Route {
        provider: provider.into(),
        ..route(model, "127.0.0.1:1")
    });
    save(&cli, routes.to_vec());
    let mut tty = Pty::open(&mut cli.cmd(["--no-session"]));
    tty.ready().await;
    tty.send("/model local/qwen3\r").await;
    tty.until_visible("Model: local/qwen3").await;
    tty.send("\x0c").await;
    tty.until_visible("Model (4/6)").await;
    let rows = tty.parser.screen().contents();
    let normalized = rows.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut rest = normalized.as_str();
    for label in [
        "qwen4.10 local",
        "qwen4.9 local",
        "qwen4 local",
        "› ✓ qwen3 local",
        "★ seed zulu",
        "other alpha",
    ] {
        rest = rest
            .split_once(label)
            .unwrap_or_else(|| panic!("missing {label} in {rows}"))
            .1;
    }
    tty.send("local/qwen4.").await;
    tty.until_visible("›    qwen4.10").await;
    tty.send("\x03/model qwen4.\t").await;
    tty.until_visible("/model local/qwen4.10").await;
    tty.send("\x15/quit\r").await;
    tty.done().await;
}

#[tokio::test]
async fn picker_prefers_the_named_provider_over_a_proxy_model_id() {
    let cli = Cli::new();
    let mut proxy = route("local/test", "127.0.0.1:1");
    proxy.provider = "proxy".into();
    let home = save(&cli, vec![proxy, route("test", "127.0.0.1:1")]);
    let mut tty = Pty::open(&mut cli.cmd(["--no-session"]));
    tty.ready().await;
    tty.send("\x0c").await;
    tty.until("1/2)").await;
    tty.until("\x1b[?2026l").await;
    tty.send("local/test\x13").await;
    tty.until("Default model: local/test").await;
    assert_eq!(active(&home).provider, "local");
    tty.send("\x03").await;
    tty.until("\x1b[?2026l").await;
    tty.check_model("proxy/local/test").await;
    tty.send("/quit\r").await;
    tty.done().await;
}

#[tokio::test]
async fn completing_a_directory_mid_prompt_keeps_the_instructions_after_it() {
    let sock = listen().await;
    let cli = Cli::new();
    save(&cli, vec![route("alpha", sock.local_addr().unwrap())]);
    fs::create_dir(cli.path().join("my dir")).unwrap();
    fs::write(cli.path().join("my dir/file.txt"), "").unwrap();
    let mut tty = Pty::open(&mut cli.cmd(["--no-session"]));
    tty.ready().await;
    tty.send("@my do not edit\x01\x1b[C\x1b[C\x1b[C").await;
    tty.until_visible("my dir/").await;
    tty.send("\t").await;
    tty.until_frame("inside directory", |s| {
        s.contains("@\"my dir/") && s.contains("file.txt")
    })
    .await;
    tty.send("\t\r").await;
    let (mut conn, req) = request(&sock).await;
    let msg = req["messages"].as_array().unwrap().last().unwrap();
    assert_eq!(msg["content"], "\"my dir/file.txt\" do not edit");
    say(&mut conn, "checked").await;
    tty.until_visible("checked").await;
    tty.send("/quit\r").await;
    tty.done().await;
}

#[tokio::test]
async fn fast_completions_and_model_search_preserve_intent() {
    let cli = Cli::new();
    let mut other = route("alpha", "127.0.0.1:1");
    other.provider = "other".into();
    save(
        &cli,
        vec![
            route("alpha", "127.0.0.1:1"),
            route("beta", "127.0.0.1:1"),
            other,
        ],
    );
    fs::create_dir(cli.path().join("src")).unwrap();
    for name in ["one.rs", "two.rs"] {
        fs::write(cli.path().join("src").join(name), "").unwrap();
    }
    let mut tty = Pty::open(&mut cli.cmd(["--no-session", "--models", "local/alpha,local/beta"]));
    tty.ready().await;
    tty.send("/model be\t").await;
    tty.until_visible("/model local/beta").await;
    tty.send("\r").await;
    tty.until_visible("Model: local/beta").await;
    tty.send("/model alpha\r").await;
    tty.until_frame("all matching routes", |s| {
        model_row(s, "alpha", "local") && model_row(s, "alpha", "other")
    })
    .await;
    tty.send("\x03\x0c").await;
    // Only the reopened, unfiltered picker includes beta. Enter before its
    // catalog arrives cannot authorize a future model selection.
    tty.until_model_row("beta", "local").await;
    tty.send("alpha\r").await;
    tty.until_visible("Model: local/alpha").await;
    tty.send("@src/").await;
    tty.until_visible("src/two.rs").await;
    tty.send("\x1b[B\t").await;
    tty.until_frame("completed second file", |s| {
        s.lines().any(|line| line.trim_end() == " src/two.rs") && !s.contains("@src/")
    })
    .await;
    tty.send("\x15/quit\r").await;
    tty.done().await;
}

#[tokio::test]
async fn rejected_agent_and_model_cycle_keep_typeahead_for_review() {
    for (switch, error) in [
        ("/agent missing\r", "Unknown agent missing"),
        ("\x10", "No other model available"),
    ] {
        let cli = Cli::new();
        save(&cli, vec![route("base", "127.0.0.1:1")]);
        let mut tty = Pty::open(&mut cli.cmd(["--fullscreen", "--models", "local/base"]));
        tty.ready().await;
        tty.send(&format!("{switch}!printf once >> effects\r\x1b[13;3u"))
            .await;
        tty.until_frame("rejected target and editable command", |s| {
            s.contains(error) && s.contains("!printf once >> effects")
        })
        .await;
        tty.send("; printf '%s%s' FRESH_ ENTER").await;
        tty.until_visible("effects; printf '%s%s' FRESH_ ENTER")
            .await;
        assert!(!cli.path().join("effects").exists());
        tty.send("\r").await;
        tty.until_visible("FRESH_ENTER").await;
        tty.send("/quit\r").await;
        tty.done().await;
        assert_eq!(
            fs::read_to_string(cli.path().join("effects")).unwrap(),
            "once"
        );
    }
}

#[tokio::test]
async fn picker_reports_broken_config_and_reopens_after_repair() {
    let cli = Cli::new();
    let home = save(&cli, vec![route("base", "127.0.0.1:1")]);
    let path = home.path().join("config.json");
    let saved = std::fs::read(&path).unwrap();
    let mut tty = Pty::open(&mut cli.cmd(["--no-session"]));
    tty.ready().await;
    std::fs::write(&path, "{").unwrap();
    tty.send("draft\x0c").await;
    tty.until("Could not load models").await;
    tty.until("\x1b[?2026l").await;
    std::fs::write(path, saved).unwrap();
    tty.send("\x12").await;
    tty.until_model_row("base", "local").await;
    tty.send("\x1b[27u").await;
    tty.until("draft").await;
    tty.send("\x15/quit\r").await;
    tty.done().await;
}

#[tokio::test]
async fn selected_models_refresh_preserves_edits_and_a_cleared_list() {
    let sock = listen().await;
    let cli = Cli::new();
    let routes = ["alpha", "beta"]
        .into_iter()
        .map(|id| Route {
            api_key_env: Some("ION_TEST_LIST_KEY".into()),
            ..route(id, sock.local_addr().unwrap())
        })
        .collect();
    let home = save(&cli, routes);
    let mut tty = Pty::open(
        cli.cmd(["--no-session"])
            .env("ION_TEST_LIST_KEY", "fixture-key"),
    );
    tty.ready().await;
    for (open, edit, count, discovered) in [
        ("/selected-models\r", "beta\r", "1 enabled", "new-one"),
        ("/selected-models\r", "\x18", "0 enabled", "new-two"),
    ] {
        tty.send(open).await;
        tty.until_visible("Selected models (loading)").await;
        let mut conn = models_request(&sock).await;
        tty.send(edit).await;
        tty.until_visible(count).await;
        tty.send("\x15new-").await;
        let body = json!({"data":[{"id":discovered}]}).to_string();
        conn.write_all(
            format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
            .as_bytes(),
        )
        .await
        .unwrap();
        tty.until_visible(discovered).await;
        tty.send("\r\x13").await;
        tty.until_visible("saved to config.json").await;
        tty.send("\x03").await;
        if discovered == "new-one" {
            assert_eq!(
                home.load().unwrap().enabled_models,
                ["local/alpha", "local/new-one"]
            );
        } else {
            assert_eq!(home.load().unwrap().enabled_models, ["local/new-two"]);
        }
    }
    tty.send("\x03/selected-models\r").await;
    tty.until_visible("Selected models (loading)").await;
    let mut conn = models_request(&sock).await;
    home.update_config::<_, ConfigError>(|cfg| {
        cfg.enabled_models = vec!["local/beta".into()];
        Ok(())
    })
    .unwrap();
    conn.write_all(b"HTTP/1.1 503 Unavailable\r\nContent-Length: 0\r\n\r\n")
        .await
        .unwrap();
    tty.until_visible("Could not refresh local").await;
    tty.send("\x13").await;
    tty.until_visible("Could not save model selection").await;
    tty.send("\x1b[27u\x10").await;
    tty.check_model("local/new-two").await;
    assert_eq!(home.load().unwrap().enabled_models, ["local/beta"]);
    tty.send("/quit\r").await;
    tty.done().await;
}

#[tokio::test]
async fn picker_keeps_cached_selection_when_catalog_refresh_fails() {
    check_failed_refresh(
        WireFormat::Responses,
        "302 Found",
        json!({"data":[{"id":"wrong"}]}),
    )
    .await;
}

#[tokio::test]
async fn conflicting_connections_require_a_binding_before_selection() {
    check_connection_conflict(false).await;
    check_connection_conflict(true).await;
}

async fn check_connection_conflict(same_server: bool) {
    let a = listen().await;
    let b = listen().await;
    let cli = Cli::new();
    let seed = |model, sock: &TcpListener| Route {
        api_key_env: Some("ION_TEST_LIST_KEY".into()),
        ..route(model, sock.local_addr().unwrap())
    };
    let first = seed("first", &a);
    let second = if same_server {
        Route {
            api_key_env: Some("ION_TEST_OTHER_KEY".into()),
            ..seed("second", &a)
        }
    } else {
        seed("second", &b)
    };
    let home = save(&cli, vec![first.clone(), second]);
    let mut tty = Pty::open(
        cli.cmd(["--no-session", "--models", "shared"])
            .env("ION_TEST_LIST_KEY", "fixture-key"),
    );
    tty.ready().await;
    tty.send("/model shared\r").await;
    for sock in std::iter::once(&a).chain((!same_server).then_some(&b)) {
        let mut conn = models_request(sock).await;
        let body = r#"{"data":[{"id":"shared"}]}"#;
        conn.write_all(
            format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
            .as_bytes(),
        )
        .await
        .unwrap();
    }
    tty.until_visible("conflict: ion use PROVIDER MODEL --endpoint URL")
        .await;
    tty.send("\x13\x03\x10").await;
    tty.until_visible("No other model available").await;
    assert_eq!(active(&home), first);
    assert!(home.load().unwrap().route("local", "shared").is_none());
    tty.send("/quit\r").await;
    tty.done().await;
}

#[tokio::test]
async fn unusable_catalog_does_not_erase_cached_models() {
    check_failed_refresh(
        WireFormat::ChatCompletions,
        "200 OK",
        json!({"data":[{"id":" "}, {"error":"fixture-key"}]}),
    )
    .await;
}

async fn check_failed_refresh(wire: WireFormat, status: &str, failure: Value) {
    let sock = listen().await;
    let cli = Cli::new();
    let mut base = route("base", sock.local_addr().unwrap());
    base.wire = wire;
    base.api_key_env = Some("ION_TEST_LIST_KEY".into());
    let home = save(&cli, vec![base.clone()]);
    let mut tty = Pty::open(
        cli.cmd(["--no-session"])
            .env("ION_TEST_LIST_KEY", "fixture-key"),
    );
    tty.ready().await;
    for (status, body, cached) in [
        (
            "200 OK",
            json!({"data":[{"id":"cached","meta":{"n_ctx":65536},"extra":"private-fixture"}]}),
            false,
        ),
        (status, failure, true),
    ] {
        tty.send("\x0c").await;
        let mut conn = models_request(&sock).await;
        if cached {
            tty.until_model_row("cached", "local").await;
            tty.send("\x1b[B").await;
            tty.until_visible("›    cached").await;
        }
        let body = body.to_string();
        conn.write_all(
            format!(
                "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
            .as_bytes(),
        )
        .await
        .unwrap();
        if !cached {
            tty.until_model_row("cached", "local").await;
            tty.send("\x1b[27u").await;
            tty.until("\x1b[?2026l").await;
            if wire == WireFormat::Responses {
                tty.send("/quit\r").await;
                tty.done().await;
                let file = fs::read_dir(cli.home().join("model-cache"))
                    .unwrap()
                    .next()
                    .unwrap()
                    .unwrap();
                assert_eq!(
                    fs::read_to_string(file.path()).unwrap(),
                    r#"[["cached",65536]]"#
                );
                tty = Pty::open(
                    cli.cmd(["--no-session"])
                        .env("ION_TEST_LIST_KEY", "fixture-key"),
                );
                tty.ready().await;
            }
        }
    }
    tty.until_clean("Could not refresh local", Some("fixture-key"))
        .await;
    tty.until("\x1b[?2026l").await;
    tty.send("\r").await;
    tty.until("Model: local/cached").await;
    base.model = "cached".into();
    base.reported_context_window = Some(65_536);
    assert_eq!(home.load().unwrap().route("local", "cached"), Some(base));
    assert_ne!(active(&home).model, "cached");
    tty.send("\x0c").await;
    let mut conn = models_request(&sock).await;
    let body = r#"{"data":[{"id":"cached","meta":{"n_ctx":131072}}]}"#;
    conn.write_all(
        format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )
        .as_bytes(),
    )
    .await
    .unwrap();
    tty.until_visible("131k context").await;
    tty.send("\x13").await;
    tty.until("Default model: local/cached").await;
    assert_eq!(active(&home).context_window, None);
    assert_eq!(active(&home).effective_context_window(), Some(131_072));
    tty.send("\x1b[27u").await;
    tty.send("/quit\r").await;
    tty.done().await;
}

#[tokio::test]
async fn rejected_model_switch_does_not_cancel_a_live_mcp_call() {
    let sock = listen().await;
    let cli = Cli::new();
    let addr = sock.local_addr().unwrap();
    let a = route("a", addr);
    let home = save(&cli, vec![a.clone()]);
    mcp::configure(&cli, &home);
    let hold = cli.path().join("hold-call");
    fs::write(&hold, "").unwrap();
    let mut tty = Pty::open(cli.cmd(["--no-session"]).env("NEW_CRED", "synthetic"));
    tty.ready().await;
    tty.send("run fixture\r").await;
    mcp::activate(&sock).await;
    let req = extensions::call(&sock, mcp::ECHO, json!({})).await;
    assert_eq!(req["model"], "a");
    let pid = mcp::entered(&cli, "call").await;
    let mut b = route("b", addr);
    b.api_key_env = Some("NEW_CRED".into());
    save(&cli, vec![a, b]);
    tty.send("/model local/b\r").await;
    tty.until("A turn is active. Press Esc to stop it first.")
        .await;
    rustix::process::test_kill_process(pid).unwrap();
    fs::remove_file(hold).unwrap();
    let (mut conn, req) = request(&sock).await;
    assert_eq!(req["model"], "a");
    assert!(req["messages"].to_string().contains("MCP call completed"));
    say(&mut conn, "finished without cancellation").await;
    tty.until("finished without cancellation").await;
    assert_eq!(fs::read_to_string(cli.path().join("starts")).unwrap(), "x");
    tty.send("/quit\r").await;
    tty.done().await;
}

#[tokio::test]
async fn rotating_credentials_keeps_old_and_new_names_out_of_bash() {
    let cli = Cli::new();
    let mut a = route("a", "127.0.0.1:1");
    a.api_key_env = Some("OLD_CRED".into());
    save(&cli, vec![a.clone()]);
    let mut tty = Pty::open(
        cli.cmd(["--no-session"])
            .envs([("OLD_CRED", "synthetic-old"), ("NEW_CRED", "synthetic-new")]),
    );
    tty.ready().await;
    a.api_key_env = Some("NEW_CRED".into());
    save(&cli, vec![a]);
    tty.send("/model local/a\r").await;
    tty.send("! printf 'credential-check:%s/%s\\n' \"${OLD_CRED-unset}\" \"${NEW_CRED-unset}\"\r")
        .await;
    tty.until("credential-check:unset/unset").await;
    tty.send("/quit\r").await;
    tty.done().await;
}

#[tokio::test]
async fn missing_child_provider_never_delegates_to_a_matching_proxy_id() {
    let sock = listen().await;
    let cli = Cli::new();
    let addr = sock.local_addr().unwrap();
    save(
        &cli,
        vec![route("parent", addr), route("retired/child", addr)],
    );
    let mut tty = Pty::open(&mut cli.cmd(["--no-session", "--tools", "+subagent"]));
    tty.ready().await;
    tty.send("delegate fixture\r").await;
    extensions::call(
        &sock,
        "subagent",
        json!({"prompt":"fixture", "model":"retired/child"}),
    )
    .await;
    let (mut conn, req) = request(&sock).await;
    assert_eq!(req["model"], "parent");
    assert!(
        req["messages"]
            .to_string()
            .contains("unknown route retired/child")
    );
    super::agents::calls(
        &mut conn,
        &[(
            "unknown",
            "subagent",
            json!({
                "prompt":"test","model":"openai/not-saved"
            }),
        )],
    )
    .await;
    let (mut conn, req) = request(&sock).await;
    assert!(
        req["messages"]
            .to_string()
            .contains("unknown route openai/not-saved")
    );
    say(&mut conn, "delegation declined").await;
    tty.until("delegation declined").await;
    tty.send("/quit\r").await;
    tty.done().await;
}

#[tokio::test]
async fn exhausted_retries_identify_the_server_without_the_request_path() {
    let sock = listen().await;
    let addr = sock.local_addr().unwrap();
    drop(sock);
    let cli = Cli::new();
    let mut offline = route("offline", addr);
    offline.endpoint = format!("http://{addr}/private-route/v1/");
    save(&cli, vec![offline]);
    let mut tty = Pty::open(&mut cli.cmd(["--read-only", "--no-session"]));
    tty.ready().await;
    tty.send("offline check\r").await;
    tty.until_visible("Retrying 3/3").await;
    tty.until_idle(&format!("{addr} refused the connection."))
        .await;
    let screen = tty.parser.screen().contents();
    assert!(!screen.contains("private-route") && !screen.contains("transport error"));
    tty.send("/quit\r").await;
    tty.done().await;
}

#[tokio::test]
async fn refused_connection_shows_bounded_retries_and_recovers() {
    let sock = listen().await;
    let addr = sock.local_addr().unwrap();
    drop(sock);
    let cli = Cli::new();
    save(&cli, vec![route("offline", addr)]);
    let mut tty = Pty::open(&mut cli.cmd(["--read-only", "--no-session"]));
    tty.ready().await;
    tty.send("try once connected\r").await;
    tty.until_visible("Connection refused · Retrying 1/3").await;
    let sock = TcpListener::bind(addr).await.unwrap();
    let (mut conn, req) = request(&sock).await;
    assert_eq!(
        req["messages"].as_array().unwrap().last().unwrap()["content"],
        "try once connected"
    );
    say(&mut conn, "connected now").await;
    tty.until_idle("connected now").await;
    assert!(!tty.parser.screen().contents().contains("Retrying"));
    tty.send("/quit\r").await;
    tty.done().await;
}

#[tokio::test]
async fn native_search_settings_follow_model_switch_and_logout() {
    let cli = Cli::new();
    let mut google = ion_harness::config::Provider::find("google")
        .unwrap()
        .route("fixture");
    google.api_key_env = Some("ION_TEST_MISSING_SEARCH_KEY".into());
    let home = save(&cli, vec![route("first", "127.0.0.1:1"), google]);
    let store = ion_harness::auth::AuthStore::new(home);
    store
        .save_api_key("google", "private-google-key".into())
        .await
        .unwrap();
    let mut tty = Pty::sized(&mut cli.cmd(["--no-session"]), None, 150, 32);
    tty.ready().await;
    tty.send("/model google/fixture\r").await;
    tty.until_visible("Model: google/fixture").await;
    for status in ["ready", "missing credential"] {
        tty.send("/settings\rsearch providers\r").await;
        tty.until_visible(&format!("1. Native (Gemini) · metered · {status}"))
            .await;
        assert!(!tty.parser.screen().contents().contains("https://"));
        assert!(
            !tty.parser
                .screen()
                .contents()
                .contains("private-google-key")
        );
        tty.send("\x1b[27u\x1b[27u\x1b[27u").await;
        if status == "ready" {
            tty.send("/logout google\r").await;
            tty.until_visible("Removed stored API key for google").await;
        }
    }
    tty.send("/quit\r").await;
    tty.done().await;
}

#[tokio::test]
async fn web_settings_advertise_only_the_selected_network_tools() {
    let sock = listen().await;
    let cli = Cli::new();
    let home = save(&cli, vec![route("first", sock.local_addr().unwrap())]);
    let mut tty = Pty::open(
        cli.cmd(["--no-session"])
            .env("OPENROUTER_API_KEY", "fixture-router-key"),
    );
    tty.ready().await;
    // A selected but unavailable tool is not an off preference.
    // Unavailable is also visible before the filter selects Web search.
    let selected = |frame: &str, state: &str| {
        frame.lines().any(|line| {
            line.trim_start().starts_with("› Web search ") && line.trim_end().ends_with(state)
        })
    };
    tty.send("/settings\rweb").await;
    tty.until_frame("filtered web search", |frame| {
        selected(frame, "Unavailable")
    })
    .await;
    tty.send("\r").await;
    tty.until_frame("search preference off", |frame| {
        frame.contains("Web search disabled") && selected(frame, "Off")
    })
    .await;
    tty.send("\r").await;
    tty.until_frame("search preference on", |frame| {
        selected(frame, "Unavailable")
    })
    .await;
    // A staged edit cannot affect disclosure until the owner accepts it.
    tty.send("\x15search providers\r").await;
    tty.until_frame("native status", |frame| {
        frame.contains("Each fallback may receive")
            && frame.contains("1. Native")
            && frame.contains("local unsupported")
    })
    .await;
    tty.send("openrouter").await;
    tty.until_visible("+ OpenRouter · metered · ready").await;
    assert!(!tty.parser.screen().contents().contains("://"));
    tty.send("\x15brave").await;
    tty.until_visible("+ Brave · metered · missing credential")
        .await;
    tty.send("\x15parallel").await;
    tty.until_visible("+ Parallel Fast · metered · missing credential")
        .await;
    assert!(
        !tty.parser
            .screen()
            .contents()
            .contains("fixture-router-key")
    );
    tty.send("\x15firecrawl\r").await;
    tty.until_visible("2. Firecrawl · keyless").await;
    tty.send("\x1b[1;3A").await;
    tty.until_visible("1. Firecrawl").await;
    assert_eq!(home.load().unwrap().search.chain(), "Native");
    tty.send("\x15native\r\x13").await;
    tty.until_visible("Search providers saved").await;
    assert_eq!(home.load().unwrap().search.chain(), "Firecrawl");
    tty.send("\x1b[27u\x1b[27u").await;
    for (setting, search, fetch, answer) in [
        ("Web search", false, true, "direct only"),
        ("Web fetch", false, false, "offline tools"),
        ("Web search", true, false, "search only"),
    ] {
        tty.send("/settings\r").await;
        tty.until_visible("Settings (").await;
        let filter = if setting == "Web search" {
            "web"
        } else {
            "fetch"
        };
        tty.send(filter).await;
        if setting == "Web search" {
            tty.until_visible(if search { "Off" } else { "On · Firecrawl" })
                .await;
        }
        tty.send("\r").await;
        let state = if search { "enabled" } else { "disabled" };
        tty.until_visible(&format!("{setting} {state}")).await;
        tty.send("\x1b[27u\x1b[27ucheck tools\r").await;
        let (mut conn, req) = request(&sock).await;
        let tools = req["tools"].as_array().unwrap();
        for (name, expected) in [("web_search", search), ("web_fetch", fetch)] {
            let tool = tools.iter().find(|t| t["function"]["name"] == name);
            assert_eq!(tool.is_some(), expected);
            if name == "web_search"
                && let Some(tool) = tool
            {
                assert!(
                    tool["function"]["description"]
                        .as_str()
                        .unwrap()
                        .contains("configured routes")
                );
            }
        }
        say(&mut conn, answer).await;
        tty.until_idle(answer).await;
    }
    assert_eq!(home.load().unwrap().default_tools, ["-web_fetch"]);
    assert_eq!(home.load().unwrap().search.chain(), "Firecrawl");
    tty.send("/quit\r").await;
    tty.done().await;
}

#[tokio::test]
async fn file_search_setting_changes_the_whole_group_and_respects_partial_overrides() {
    let sock = listen().await;
    let cli = Cli::new();
    let home = save(&cli, vec![route("first", sock.local_addr().unwrap())]);
    let mut tty = Pty::open(&mut cli.cmd(["--no-session"]));
    tty.ready().await;
    for enabled in [true, false] {
        tty.send("/settings\r").await;
        tty.until_visible("Settings (").await;
        tty.send("file\r").await;
        tty.until_visible(if enabled {
            "File search tools enabled"
        } else {
            "File search tools disabled"
        })
        .await;
        tty.send("\x1b[27u\x1b[27ucheck\r").await;
        let (mut conn, req) = request(&sock).await;
        for name in ["grep", "find", "ls"] {
            assert_eq!(
                req["tools"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|t| t["function"]["name"] == name),
                enabled
            );
            assert!(
                !req["messages"][0]["content"]
                    .as_str()
                    .unwrap()
                    .contains(&format!("- {name}:"))
            );
        }
        let reply = if enabled {
            "search ready"
        } else {
            "shell only"
        };
        say(&mut conn, reply).await;
        tty.until_idle(reply).await;
        tty.send("/reload\r").await;
        tty.until_visible("Reloaded configuration").await;
        let saved = home.load().unwrap().default_tools;
        if enabled {
            assert_eq!(saved, ["+grep", "+find", "+ls"]);
        } else {
            assert!(saved.is_empty());
        }
    }
    tty.send("/quit\r").await;
    tty.done().await;
    let mut tty = Pty::open(&mut cli.cmd(["--no-session", "--tools", "+grep"]));
    tty.ready().await;
    tty.send("/settings\r").await;
    tty.until_visible("Settings (").await;
    tty.send("file").await;
    tty.until_frame("partial file search", |frame| {
        frame.contains("custom") && frame.contains("File search tools fixed")
    })
    .await;
    tty.send("\x1b[27u\x1b[27u/quit\r").await;
    tty.done().await;
}

#[tokio::test]
async fn code_mode_setting_updates_requests_and_respects_launch_policy() {
    let sock = listen().await;
    let cli = Cli::new();
    let home = save(&cli, vec![route("first", sock.local_addr().unwrap())]);
    for (flags, enabled) in [
        (vec!["--no-session"], true),
        (vec!["--no-session", "--tools", "+grep"], false),
        (vec!["--no-session", "--exclude-tools", "codemode"], false),
        (vec!["--no-session", "--tools", "read"], false),
    ] {
        let locked = flags.len() > 1 && !flags.contains(&"+grep");
        let instructions = cli.path().join("AGENTS.md");
        fs::write(&instructions, "original workspace instructions").unwrap();
        let mut tty = Pty::open(&mut cli.cmd(flags));
        tty.ready().await;
        fs::write(&instructions, "new instructions require reload").unwrap();
        tty.send("/settings\r").await;
        tty.until_visible("Settings (").await;
        tty.send(if locked { "code" } else { "code\r" }).await;
        tty.until_visible(if locked {
            "Code Mode is fixed"
        } else if enabled {
            "Code Mode enabled"
        } else {
            "Code Mode disabled"
        })
        .await;
        tty.send("\x1b[27u\x1b[27ucheck\r").await;
        let (mut conn, req) = request(&sock).await;
        assert_eq!(
            req["tools"]
                .as_array()
                .unwrap()
                .iter()
                .any(|t| t["function"]["name"] == "codemode"),
            enabled
        );
        let prompt = req["messages"][0]["content"].as_str().unwrap();
        assert!(prompt.contains("original workspace instructions"));
        assert!(!prompt.contains("new instructions require reload"));
        assert!(!prompt.contains("print(list_tools())"));
        say(&mut conn, "checked").await;
        tty.until_idle("checked").await;
        if !locked {
            tty.send("/reload\r").await;
            tty.until_visible("Reloaded configuration").await;
            tty.send("again\r").await;
            let (mut conn, req) = request(&sock).await;
            let prompt = req["messages"][0]["content"].as_str().unwrap();
            assert!(prompt.contains("new instructions require reload"));
            assert_eq!(
                req["tools"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|t| t["function"]["name"] == "codemode"),
                enabled
            );
            say(&mut conn, "rechecked").await;
            tty.until_idle("rechecked").await;
        }
        let saved = home.load().unwrap().default_tools;
        if enabled {
            assert_eq!(saved, ["+codemode"])
        } else {
            assert!(saved.is_empty())
        }
        tty.send("/quit\r").await;
        tty.done().await;
    }
}

#[tokio::test]
async fn enabling_subagents_does_not_reload_routes_from_disk() {
    let (active, edited) = (listen().await, listen().await);
    let cli = Cli::new();
    let addr = active.local_addr().unwrap();
    let save_child = |child| save(&cli, vec![route("parent", addr), route("child", child)]);
    let other = edited.local_addr().unwrap();
    save_child(other);
    let mut tty = Pty::open(&mut cli.cmd(["--no-session"]));
    tty.ready().await;
    save_child(addr);
    tty.send("/reload\r").await;
    tty.until("Reloaded configuration").await;
    save_child(other);
    tty.send("/settings\r").await;
    tty.until("Settings (").await;
    tty.send("Subagents").await;
    tty.until_visible("Let the agent delegate tasks").await;
    tty.send("\r\x1b[27u\x1b[27udelegate fixture\r").await;
    timeout(
        WAIT,
        extensions::call(
            &active,
            "subagent",
            json!({"prompt":"fixture", "model":"local/child"}),
        ),
    )
    .await
    .unwrap();
    let (mut conn, req) = tokio::select! {
        req = request(&active) => req,
        _ = request(&edited) => panic!("toggle adopted an unaccepted route"),
    };
    assert_eq!(req["model"], "child");
    say(&mut conn, "child done").await;
    let (mut conn, _) = request(&active).await;
    say(&mut conn, "delegation complete").await;
    tty.until("delegation complete").await;
    tty.send("/quit\r").await;
    tty.done().await;
}

#[tokio::test]
async fn switching_models_keeps_independent_worker_connections_until_reload() {
    let (lead, accepted, edited) = (listen().await, listen().await, listen().await);
    let cli = Cli::new();
    let addr = lead.local_addr().unwrap();
    let save_worker = |worker| {
        save(
            &cli,
            vec![
                route("first", addr),
                route("second", addr),
                route("worker", worker),
            ],
        )
    };
    save_worker(accepted.local_addr().unwrap());
    let mut tty = Pty::open(&mut cli.cmd(["--no-session", "--tools", "+subagent"]));
    tty.ready().await;
    save_worker(edited.local_addr().unwrap());
    tty.send("/model local/second\r").await;
    tty.until_visible("Model: local/second").await;
    for (expected, unexpected, tag) in [
        (&accepted, &edited, "before"),
        (&edited, &accepted, "after"),
    ] {
        tty.send(&format!("delegate {tag}\r")).await;
        let parent = extensions::call(
            &lead,
            "subagent",
            json!({"prompt":tag,"model":"local/worker"}),
        )
        .await;
        assert_eq!(parent["model"], "second");
        let (mut conn, req) = tokio::select! {
            req = request(expected) => req,
            _ = request(unexpected) => panic!("wrong worker connection {tag} reload"),
        };
        assert_eq!(req["model"], "worker");
        say(&mut conn, "worker done").await;
        let (mut conn, _) = request(&lead).await;
        let done = format!("completed {tag}");
        say(&mut conn, &done).await;
        tty.until_visible(&done).await;
        if tag == "before" {
            tty.send("/reload\r").await;
            tty.until_visible("Reloaded configuration").await;
        }
    }
    tty.send("/quit\r").await;
    tty.done().await;
}

#[tokio::test]
async fn endpoint_only_reload_changes_the_explicit_subagent_route() {
    let old = listen().await;
    let new = listen().await;
    let cli = Cli::new();
    let save_routes = |addr| {
        let mut parent = route("parent", addr);
        parent.default_effort = Some(ion_ai::Effort::High);
        let mut child = route("child", addr);
        child.default_effort = Some(ion_ai::Effort::Low);
        save(&cli, vec![parent, child])
    };
    save_routes(old.local_addr().unwrap());
    let mut tty = Pty::open(&mut cli.cmd(["--no-session", "--tools", "+subagent"]));
    tty.ready().await;
    save_routes(new.local_addr().unwrap());
    tty.send("/model local/parent\r").await;
    tty.send("delegate fixture\r").await;
    let req = extensions::call(
        &new,
        "subagent",
        json!({"prompt":"fixture", "model":"local/child"}),
    )
    .await;
    assert_eq!(req["model"], "parent");
    assert_eq!(req["reasoning_effort"], "high");
    let (mut conn, req) = request(&new).await;
    assert_eq!(req["reasoning_effort"], "low");
    assert_eq!(req["model"], "child");
    say(&mut conn, "child used new endpoint").await;
    let (mut conn, req) = request(&new).await;
    assert!(
        req["messages"]
            .to_string()
            .contains("child used new endpoint")
    );
    say(&mut conn, "new route confirmed").await;
    tty.until("new route confirmed").await;
    tty.send("/quit\r").await;
    tty.done().await;
}
