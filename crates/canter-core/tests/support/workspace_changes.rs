use super::*;
use serde_json::{Value, json};
use std::{fs, path::Path};

fn runtime(root: &Path, work: bool) -> RuntimeContext {
    RuntimeContext {
        work_skills: work.then(|| root.join("skills")),
        environment: BTreeMap::from([
            ("HOME".into(), root.join("home").display().to_string()),
            (
                "CANTER_HOME".into(),
                root.join("state").display().to_string(),
            ),
            ("PATH".into(), "/usr/bin:/bin".into()),
        ]),
        ..Default::default()
    }
}

fn changes(turn: &Turn) -> Option<Value> {
    turn.items
        .iter()
        .map(|i| serde_json::to_value(i).unwrap())
        .find(|i| i["type"] == "workspaceChanges")
}

#[tokio::test]
async fn shell_changes_reach_the_work_turn_and_survive_reopening() {
    let temp = tempfile::tempdir().unwrap();
    let cwd = temp.path().join("office");
    fs::create_dir_all(cwd.join(".git")).unwrap();
    fs::write(cwd.join("invoice.pdf"), "invoice").unwrap();
    fs::write(cwd.join("notes"), "old").unwrap();
    fs::write(cwd.join("discard"), "").unwrap();
    let store = Arc::new(Store::new(temp.path().join("state/sessions")).unwrap());
    let command = "mkdir pdf && mv *.pdf pdf/ && printf sheet > report.xlsx && printf more >> notes && rm discard && touch .DS_Store .git/internal";
    let model = ScriptModel::new(vec![
        vec![
            call("arrange", "shell", &json!({"command":command}).to_string()),
            ModelEvent::Finished(FinishReason::ToolCalls),
        ],
        vec![ModelEvent::Finished(FinishReason::Stop)],
        vec![ModelEvent::Finished(FinishReason::Stop)],
    ]);
    let options = CoreOptions {
        sandbox: false,
        prompt_suggestions: false,
        ..Default::default()
    };
    let runtime = runtime(temp.path(), true);
    let (session, _) = Session::create(
        store.clone(),
        "office".into(),
        settings(&cwd),
        runtime.clone(),
        model.clone(),
        options.clone(),
    )
    .await
    .unwrap();
    let mut events = session.subscribe(0).await.unwrap();
    session
        .input(input("Archive invoices and write the report."))
        .await
        .unwrap();
    let seen = finished(&mut events).await;
    assert!(cwd.join("pdf/invoice.pdf").is_file() && cwd.join("report.xlsx").is_file());
    let snapshot = session.snapshot().await.session;
    let item = changes(&snapshot.turns[0]).expect("Work turn must include workspaceChanges");
    assert_eq!(item["created"], json!(["pdf/invoice.pdf", "report.xlsx"]));
    assert_eq!(item["modified"], json!(["notes"]));
    assert_eq!(item["deleted"], json!(["discard", "invoice.pdf"]));
    assert_eq!(item["complete"], true);
    assert!(seen.iter().any(|e| matches!(&e.payload, EventPayload::ItemCompleted { turn_id, item: sent } if turn_id == &snapshot.turns[0].id && serde_json::to_value(sent).unwrap() == item)));
    session.input(input("Thanks.")).await.unwrap();
    finished(&mut events).await;
    assert!(changes(&session.snapshot().await.session.turns[1]).is_none());
    // Only the scan sees the actual name. The shell used a glob and printed nothing.
    let requests = model.requests.lock().unwrap().clone();
    assert!(!format!("{:?}", requests.last().unwrap().messages).contains("invoice.pdf"));
    session.close().await.unwrap();
    let (session, reopened) = Session::open(store, "office".into(), runtime, model, options)
        .await
        .unwrap();
    assert_eq!(changes(&reopened.session.turns[0]), Some(item));
    session.close().await.unwrap();
}

#[tokio::test]
async fn unreadable_workspace_warns_once_only_for_work_and_the_turn_completes() {
    for work in [true, false] {
        let temp = tempfile::tempdir().unwrap();
        let cwd = temp.path().join("office");
        fs::create_dir(&cwd).unwrap();
        let (session, opened) = Session::create(
            Arc::new(Store::new(temp.path().join("state/sessions")).unwrap()),
            "office".into(),
            settings(&cwd),
            runtime(temp.path(), work),
            ScriptModel::new(vec![vec![ModelEvent::Finished(FinishReason::Stop)]]),
            CoreOptions {
                prompt_suggestions: false,
                ..Default::default()
            },
        )
        .await
        .unwrap();
        fs::remove_dir(&cwd).unwrap();
        let mut events = session.subscribe(opened.event_seq).await.unwrap();
        session.input(input("Hello")).await.unwrap();
        let seen = finished(&mut events).await;
        assert_eq!(seen.iter().filter(|e| matches!(&e.payload, EventPayload::Warning { message } if message.contains("workspace"))).count(), usize::from(work));
        let snapshot = session.snapshot().await.session;
        assert_eq!(snapshot.turns[0].status, TurnStatus::Completed);
        assert!(changes(&snapshot.turns[0]).is_none());
        session.close().await.unwrap();
    }
}
