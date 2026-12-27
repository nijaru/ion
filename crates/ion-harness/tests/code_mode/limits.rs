use super::*;

#[tokio::test]
async fn cancellation_escapes_guest_handlers_during_bytecode_execution() {
    let cx = ctx(1024);
    let cancel = cx.cancel.clone();
    let step = MontyRuntime.start(
        "list_tools()\nwhile True:\n    try:\n        while True:\n            pass\n    except BaseException:\n        pass".into(),
        Value::Null,
        CodeLimits { max_duration: Duration::from_secs(10), ..CodeLimits::default().allow_untracked_memory() },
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
    tools.push(Arc::new(CodeExecTool::new(
        CodeLimits::default().allow_untracked_memory(),
    )));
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
    assert!((1..=200).contains(&value[0].as_u64().unwrap()));
    assert_eq!(value[1], 256);
    assert_eq!(value[2], "tool_000");
    s.close().await.unwrap();
}

#[tokio::test]
async fn list_tools_returns_all_short_tools_past_128() {
    let mut tools: Vec<Arc<dyn Tool>> = (0..200)
        .map(|i| {
            Arc::new(fn_tool(
                ToolSpec {
                    description: format!("short {i}"),
                    ..spec(&format!("tool_{i:03}"))
                },
                |_: Value, _| async { Ok(ToolOutput::default()) },
            )) as Arc<dyn Tool>
        })
        .collect();
    tools.push(Arc::new(CodeExecTool::new(
        CodeLimits::default().allow_untracked_memory(),
    )));
    let p = provider(json!({
        "code":"tools = list_tools()\n[len(tools), tools[0]['name'], tools[-1]['name']]"
    }));
    let rt = Runtime::builder(p, model()).tools(tools).build().unwrap();
    let s = rt.open_memory().await.unwrap();
    s.prompt("list tools").await.unwrap();
    let page = s.page(Seq(0), 32).await.unwrap();
    let (status, view) = result(&page);
    assert_eq!(status, ToolStatus::Ok, "{view}");
    let value = read_result(view);
    assert_eq!(value[0], 200);
    assert_eq!(value[1], "tool_000");
    assert_eq!(value[2], "tool_199");
    s.close().await.unwrap();
}

#[tokio::test]
async fn codemode_requires_explicit_opt_out_without_a_tracking_allocator() {
    let args = json!({"code":"42"});
    let err = CodeExecTool::new(CodeLimits::default())
        .execute(args.clone(), ctx(1024))
        .await
        .unwrap_err();
    assert!(err.to_string().contains("requires monty-alloc"));

    let limits = CodeLimits::default().allow_untracked_memory();
    let out = CodeExecTool::new(limits)
        .execute(args, ctx(1024))
        .await
        .unwrap();
    assert_eq!(read_result(&out.model_view), 42);
}

#[tokio::test]
async fn execution_limits_and_self_call() {
    let limits = CodeLimits {
        max_duration: Duration::from_millis(120),
        max_suspensions: 2,
        ..CodeLimits::default().allow_untracked_memory()
    };
    for (code, msg) in [
        ("while True:\n    pass", "time limit"),
        ("def f():\n    return f()\nf()", "recursion depth"),
        ("print('x' * 100000)", "printed bytes"),
        ("'x' * 150000", "serialized JSON bytes"),
        (
            "x = [0]\nfor i in range(40):\n    x = [x, x]\nx",
            "serialized JSON bytes",
        ),
    ] {
        let Err(CodeError::LimitExceeded(err)) = complete(code, limits).await else {
            panic!("expected limit error for {code}");
        };
        assert!(err.contains(msg), "{err}");
    }
    let out = CodeExecTool::new(limits)
        .execute(
            json!({"code": "for i in range(3):\n    list_tools()"}),
            ctx(1024),
        )
        .await
        .unwrap_err();
    assert!(out.to_string().contains("host suspensions"), "{out}");
    let out = CodeExecTool::new(limits)
        .execute(json!({"code": "call_tool('codemode', {})"}), ctx(1024))
        .await
        .unwrap_err();
    assert!(
        out.to_string()
            .contains("RuntimeError: codemode cannot call itself"),
        "{out}"
    );
    let err = complete(
        "12345",
        CodeLimits {
            max_code_bytes: 4,
            ..limits
        },
    )
    .await
    .unwrap_err();
    assert!(matches!(err, CodeError::LimitExceeded(_)));
}
