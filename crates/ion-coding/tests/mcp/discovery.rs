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
    let activate = |id, lo, hi| call(id, "mcp_activate", json!({"tools":names(lo, hi)}));
    let search = |id, refresh| call(id, "mcp_search", json!({"limit":1,"refresh":refresh}));
    let done = || Response {
        stop: StopReason::EndTurn,
        ..batch(vec![])
    };
    let p = Arc::new(ScriptedProvider::new([
        batch(vec![
            search("list", false),
            activate("first", 0, 32),
            activate("second", 32, 64),
            activate("over", 64, 65),
        ]),
        done(),
        batch(vec![search("refresh", true), activate("room", 64, 65)]),
        done(),
    ]));
    let model = ModelRef {
        provider: ProviderId("script".into()),
        model: ModelId("test".into()),
    };
    let rt = Runtime::builder(p.clone(), model)
        .tools(mcp.discovery_tools())
        .build()
        .unwrap();
    let s = rt.open_memory().await.unwrap();
    s.prompt("activate").await.unwrap();
    assert_eq!(fs::read_to_string(dir.path().join("a")).unwrap(), "1");
    assert!(!dir.path().join("b").exists());
    let reqs = p.requests();
    let active = |i: usize| {
        reqs[i]
            .tools
            .iter()
            .filter(|t| t.name.starts_with("mcp__"))
            .map(|t| t.name.clone())
            .collect::<Vec<_>>()
    };
    assert_eq!(active(1), names(0, 64));
    let page = s.page(Seq(0), 128).await.unwrap();
    assert!(page.iter().any(|r| matches!(&r.entry, Entry::ToolResult {
        tool, model_view, status: ToolStatus::Error, ..
    } if tool == "mcp_activate" && model_view.contains("64 active tools"))));

    s.prompt("refresh").await.unwrap();
    assert_eq!(fs::read_to_string(dir.path().join("a")).unwrap(), "2");
    assert_eq!(fs::read_to_string(dir.path().join("b")).unwrap(), "1");
    let reqs = p.requests();
    let tools = reqs[3]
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
    use ion_runtime::RestoreTools;
    let catalog = ion_runtime::CatalogHandle::default();
    let names = [
        ECHO.into(),
        ECHO.into(),
        "mcp__demo__missing".into(),
        "read".into(),
    ];
    let a = stdio(dir.path(), &[]);
    let ids: Vec<_> = a
        .discovery_tools()
        .iter()
        .map(|tool| tool.execution_identity())
        .collect();
    assert_eq!(
        ids,
        ["ion-coding:mcp_search:v1", "ion-coding:mcp_activate:v1"]
    );
    let restored = a.restore(names.to_vec(), Default::default()).await.unwrap();
    let other = ion_runtime::Policy {
        permissions: ion_runtime::HostPermissions::Seatbelt,
        ..Default::default()
    };
    let restricted = Arc::new(McpManager::with_policy(
        McpConfig::default(),
        Default::default(),
        other.clone(),
    ));
    assert!(restricted.supports_policy(&other));
    assert!(!restricted.supports_policy(&Default::default()));
    for tool in restricted.discovery_tools() {
        assert!(tool.supports_policy(&other));
        assert!(!tool.supports_policy(&Default::default()));
    }
    assert!(!a.supports_policy(&other));
    for tool in a.discovery_tools().iter().chain(&restored) {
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
