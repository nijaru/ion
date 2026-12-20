use super::*;

const CATALOG: &str = r#"
import json, pathlib, sys
name = sys.argv[1]
pathlib.Path(name).touch()
rev = 0
for line in sys.stdin:
    msg = json.loads(line)
    if msg["method"] == "initialize":
        out = {"protocolVersion":"2025-03-26", "capabilities":{"tools":{}},
               "serverInfo":{"name":name, "version":"1"}}
    elif msg["method"] == "notifications/initialized":
        continue
    else:
        assert msg["method"] == "tools/list"
        rev += 1
        pathlib.Path(name).write_text(str(rev))
        out = {"tools":[{"name":f"tool{i:02}", "description":str(rev),
                         "inputSchema":{"type":"object"}}
                        for i in range(rev - 1, 65)]}
    print(json.dumps({"jsonrpc":"2.0","id":msg["id"],"result":out}), flush=True)
"#;

#[tokio::test]
async fn search_stops_early_and_refresh_reconciles_the_capped_catalog() {
    let dir = tempfile::tempdir().unwrap();
    let python = std::env::split_paths(&std::env::var_os("PATH").unwrap())
        .map(|p| p.join("python3"))
        .find(|p| p.is_file())
        .unwrap();
    let server = |name| {
        json!({
            "command":python, "args":["-u","-c",CATALOG,name], "cwd":dir.path()
        })
    };
    let cfg = json!({"servers":{"a":server("a"),"b":server("b")}});
    let mcp = Arc::new(McpManager::new(
        McpConfig::from_json(&serde_json::to_vec(&cfg).unwrap()).unwrap(),
    ));
    let names = |lo, hi| {
        (lo..hi)
            .map(|i| format!("mcp__a__tool{i:02}"))
            .collect::<Vec<_>>()
    };
    let search = |id, limit| call(id, "mcp_search", json!({"limit":limit}));
    let done = || Response {
        stop: StopReason::EndTurn,
        ..batch(vec![])
    };
    let p = Arc::new(ScriptedProvider::new([
        batch(vec![search("first", 16), search("same-batch", 16)]),
        batch(vec![search("second", 31)]),
        batch(vec![search("last-slot", 5)]),
        batch(vec![search("over", 1)]),
        done(),
        batch(vec![call(
            "refresh",
            "mcp_search",
            json!({"limit":1,"refresh":true}),
        )]),
        done(),
    ]));
    let model = ModelRef {
        provider: ProviderId("script".into()),
        model: ModelId("test".into()),
    };
    let rt = Runtime::builder(p.clone(), model)
        .tools(vec![mcp.search_tool()])
        .build()
        .unwrap();
    let s = rt.open_memory().await.unwrap();
    s.prompt("activate").await.unwrap();
    assert_eq!(fs::read_to_string(dir.path().join("a")).unwrap(), "1");
    let reqs = p.requests();
    let active = |i: usize| {
        reqs[i]
            .tools
            .iter()
            .filter(|t| t.name.starts_with("mcp__"))
            .map(|t| t.name.clone())
            .collect::<Vec<_>>()
    };
    assert_eq!(active(1), names(0, 32));
    assert_eq!(active(2), names(0, 63));
    assert_eq!(active(3), names(0, 64));
    assert!(!dir.path().join("b").exists());
    let page = s.page(Seq(0), 128).await.unwrap();
    for (id, expected) in [("same-batch", names(16, 32)), ("last-slot", names(63, 64))] {
        let result = page
            .iter()
            .find_map(|r| match &r.entry {
                Entry::ToolResult {
                    call_id,
                    model_view,
                    status: ToolStatus::Ok,
                    ..
                } if call_id == id => Some(serde_json::from_str::<Value>(model_view).unwrap()),
                _ => None,
            })
            .unwrap();
        assert_eq!(result["tools"], json!(expected));
        assert_eq!(result["truncated"], true);
    }
    assert!(page.iter().any(|r| matches!(&r.entry, Entry::ToolResult {
        tool, model_view, status: ToolStatus::Error, ..
    } if tool == "mcp_search" && model_view.contains("64 active tools"))));

    s.prompt("refresh").await.unwrap();
    assert_eq!(fs::read_to_string(dir.path().join("a")).unwrap(), "2");
    assert_eq!(fs::read_to_string(dir.path().join("b")).unwrap(), "1");
    let reqs = p.requests();
    let tools = reqs[6]
        .tools
        .iter()
        .filter(|t| t.name.starts_with("mcp__"))
        .collect::<Vec<_>>();
    assert!(tools.iter().all(|t| t.description == "2"));
    assert_eq!(
        tools.iter().map(|t| t.name.clone()).collect::<Vec<_>>(),
        names(1, 65)
    );
    s.close().await.unwrap();
    mcp.close().await.unwrap();
}

#[tokio::test]
async fn restores_recorded_names_and_checks_remote_configuration_identity() {
    let dir = tempfile::tempdir().unwrap();
    use ion_agent::RestoreTools;
    let catalog = ion_agent::CatalogHandle::default();
    let names = [
        ECHO.into(),
        ECHO.into(),
        "mcp__demo__missing".into(),
        "read".into(),
    ];
    let a = stdio(dir.path(), &[]);
    let restored = a.restore(names.to_vec(), Default::default()).await.unwrap();
    let other = ion_agent::Policy {
        permissions: ion_agent::HostPermissions::Seatbelt,
        ..Default::default()
    };
    let restricted = Arc::new(McpManager::with_policy(
        McpConfig::default(),
        Default::default(),
        other.clone(),
    ));
    assert!(restricted.supports_policy(&other));
    assert!(!restricted.supports_policy(&Default::default()));
    let search = restricted.search_tool();
    assert!(search.supports_policy(&other));
    assert!(!search.supports_policy(&Default::default()));
    assert!(!a.supports_policy(&other));
    for tool in [a.search_tool()].iter().chain(&restored) {
        assert!(tool.supports_policy(&Default::default()));
        assert!(!tool.supports_policy(&other));
    }
    assert_eq!(catalog.extend(restored).unwrap(), [ECHO]);
    assert_eq!(
        fs::read_to_string(dir.path().join("pids"))
            .unwrap()
            .lines()
            .count(),
        1
    );

    let b = stdio(dir.path(), &[]);
    assert_eq!(
        catalog
            .extend(b.restore(names.to_vec(), Default::default()).await.unwrap())
            .unwrap(),
        [ECHO]
    );
    let c = stdio(dir.path(), &["MCP_FIXTURE_TOKEN"]);
    let err = catalog
        .extend(c.restore(names.to_vec(), Default::default()).await.unwrap())
        .unwrap_err();
    assert!(err.to_string().contains("conflicting tool"));
    a.close().await.unwrap();
    b.close().await.unwrap();
    c.close().await.unwrap();
}
