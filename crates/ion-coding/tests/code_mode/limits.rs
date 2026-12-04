use super::*;

#[tokio::test]
async fn cancellation_escapes_guest_handlers_during_bytecode_execution() {
    let cx = ctx(1024);
    let cancel = cx.cancel.clone();
    let step = MontyRuntime.start(
        "list_tools()\nwhile True:\n    try:\n        while True:\n            pass\n    except BaseException:\n        pass".into(),
        Value::Null,
        CodeLimits { max_duration: Duration::from_secs(10), ..CodeLimits::default() },
        &cx,
    ).await.unwrap_or_else(|err| panic!("{err}"));
    let CodeStep::Yield { state, .. } = step else {
        panic!("expected a suspended script")
    };
    let task = tokio::spawn(async move { MontyRuntime.resume(state, Ok(json!([])), &cx).await });
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(!task.is_finished());
    cancel.cancel();
    let out = tokio::time::timeout(Duration::from_secs(1), task)
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(out, Err(CodeError::Cancelled)));
}

#[tokio::test]
async fn list_tools_fits_the_conversion_budget_with_a_large_catalog() {
    let mut tools: Vec<Arc<dyn Tool>> = (0..200)
        .map(|i| {
            Arc::new(fn_tool(
                ToolSpec {
                    description: "🦀".repeat(512),
                    ..spec(&format!("tool_{i:03}"))
                },
                |_: Value, _| async { Ok(ToolOutput::default()) },
            )) as Arc<dyn Tool>
        })
        .collect();
    tools.push(Arc::new(CodeExecTool::default()));
    let p = provider(json!({
        "code":"tools = list_tools()\n[len(tools), len(tools[0]['description']), tools[0]['name']]"
    }));
    let rt = Runtime::builder(p, model()).tools(tools).build().unwrap();
    let s = rt.open_memory().await.unwrap();
    s.prompt("list tools").await.unwrap();
    let page = s.page(Seq(0), 32).await.unwrap();
    let (status, view) = result(&page);
    assert_eq!(status, ToolStatus::Ok, "{view}");
    let value = read_result(view);
    assert!((1..=128).contains(&value[0].as_u64().unwrap()));
    assert_eq!(value[1], 256);
    assert_eq!(value[2], "tool_000");
    s.close().await.unwrap();
}
