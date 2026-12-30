use std::os::unix::fs::{PermissionsExt, symlink};

use super::*;
use crate::actor::Command;
use tokio::sync::mpsc;

fn directory() -> (tempfile::TempDir, Directory) {
    let temp = tempfile::Builder::new()
        .prefix("ion-")
        .tempdir_in("/tmp")
        .unwrap();
    let path = temp.path().to_owned();
    (
        temp,
        Directory {
            name: "fixture".into(),
            path,
        },
    )
}

fn route(tx: &mpsc::Sender<Command>) -> Route {
    Route {
        peer: Peer {
            run: Uuid::now_v7(),
            session: ion_session::SessionId("test".into()),
            workspace: "/work".into(),
            parent: None,
            label: Some("private task".into()),
        },
        tx: tx.downgrade(),
        closed: CancellationToken::new(),
        blocking: false,
    }
}

#[test]
fn only_private_real_directories_and_unambiguous_names() {
    let (tmp, _) = directory();
    let dir = tmp.path().join("private");
    private(&dir).unwrap();
    let alias = tmp.path().join("alias");
    symlink(&dir, &alias).unwrap();
    assert!(private(&alias).is_err());
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o750)).unwrap();
    assert!(private(&dir).is_err());
    for name in [
        "",
        ".",
        "../alias",
        "a/b",
        "Case",
        "012345678901234567890123456789012",
    ] {
        assert!(Directory::open(name).is_err());
    }
}

#[tokio::test]
async fn discovery_ignores_dead_or_mismatched_endpoints_and_cleanup_preserves_replacements() {
    let (_tmp, dir) = directory();
    let (tx, _rx) = mpsc::channel(1);
    let target = route(&tx);
    let stale = socket(&dir.path, Uuid::now_v7());
    drop(UnixListener::bind(&stale).unwrap());
    let wrong = socket(&dir.path, Uuid::now_v7());
    let listener = UnixListener::bind(&wrong).unwrap();
    let peer = target.peer.clone();
    let serve = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        write(&mut stream, &(Uuid::now_v7(), peer)).await.unwrap();
    });
    let endpoint = dir.publish(target.clone());
    let mut peers = BTreeMap::new();
    dir.discover(Uuid::now_v7(), &mut peers).await.unwrap();
    serve.await.unwrap();
    assert_eq!(peers.keys().copied().collect::<Vec<_>>(), [target.peer.run]);
    assert!(peers[&target.peer.run].label.is_none());
    assert!(stale.exists());
    let path = socket(&dir.path, target.peer.run);
    fs::remove_file(&path).unwrap();
    fs::write(&path, "replacement").unwrap();
    target.closed.cancel();
    drop(endpoint);
    assert_eq!(fs::read_to_string(path).unwrap(), "replacement");
}

#[tokio::test]
async fn interrupted_delivery_is_not_a_negative_receipt() {
    let (_tmp, dir) = directory();
    let (tx, mut rx) = mpsc::channel(1);
    let from = route(&tx);
    let to = route(&tx);
    let _a = dir.publish(from.clone());
    let _b = dir.publish(to.clone());
    let mail = Mail {
        id: Uuid::now_v7().to_string(),
        from: from.peer.run.to_string(),
        to: to.peer.run.to_string(),
        kind: MailKind::Question,
    };
    let cancel = CancellationToken::new();
    let conn = dir.target(to.peer.run).await.unwrap();
    let send = conn.send(mail.clone(), "why?".into(), &cancel);
    let observe = async {
        let Some(Command::Message {
            mail: arrived, tx, ..
        }) = rx.recv().await
        else {
            panic!()
        };
        assert_eq!(arrived, mail);
        drop(tx);
    };
    let (result, ()) = timeout(DELIVERY, async { tokio::join!(send, observe) })
        .await
        .unwrap();
    assert!(matches!(result,Err(ToolError::Unknown(e)) if e.contains(&mail.id)));
    let mut conn = dir.connect(to.peer.run).await.unwrap();
    write(
        &mut conn.stream,
        &Offer {
            from: from.peer.run,
            id: Uuid::now_v7(),
            kind: MailKind::Question,
            text: "new".into(),
        },
    )
    .await
    .unwrap();
    let Some(Command::Message {
        cancel: admission,
        tx,
        ..
    }) = rx.recv().await
    else {
        panic!()
    };
    drop(conn);
    timeout(HELLO, admission.cancelled()).await.unwrap();
    drop(tx);
    assert!(rx.try_recv().is_err());
    from.closed.cancel();
    to.closed.cancel();
}

#[tokio::test]
async fn stop_revokes_queued_offer_and_reactivation_rejects_old_destination() {
    let (_tmp, dir) = directory();
    let (tx, mut rx) = mpsc::channel(1);
    let from = route(&tx);
    let to = route(&tx);
    let _a = dir.publish(from.clone());
    let b = dir.publish(to.clone());
    let mail = Mail {
        id: Uuid::now_v7().to_string(),
        from: from.peer.run.to_string(),
        to: to.peer.run.to_string(),
        kind: MailKind::Question,
    };
    let cancel = CancellationToken::new();
    let dest = dir.target(to.peer.run).await.unwrap();
    let send = dest.send(mail.clone(), "why?".into(), &cancel);
    let stop = async {
        let Some(Command::Message {
            cancel: admission,
            tx,
            ..
        }) = rx.recv().await
        else {
            panic!()
        };
        cancel.cancel();
        admission.cancelled().await;
        drop(tx);
    };
    let (out, ()) = timeout(HELLO, async { tokio::join!(send, stop) })
        .await
        .unwrap();
    assert!(matches!(out, Err(ToolError::Unknown(_))));
    let old = dir.target(to.peer.run).await.unwrap();
    to.closed.cancel();
    drop(b);
    let new = Route {
        closed: CancellationToken::new(),
        ..to
    };
    let _new = dir.publish(new.clone());
    assert!(matches!(
        old.send(mail, "stale".into(), &CancellationToken::new())
            .await,
        Err(ToolError::InvalidArgs(_))
    ));
    assert!(rx.try_recv().is_err());
    new.closed.cancel();
    from.closed.cancel();
}

#[tokio::test]
async fn missing_sender_oversized_frame_and_pre_dispatch_stop_never_reach_actor() {
    let (_tmp, dir) = directory();
    let (tx, mut rx) = mpsc::channel(1);
    let to = route(&tx);
    let _b = dir.publish(to.clone());
    let mut conn = dir.connect(to.peer.run).await.unwrap();
    write(
        &mut conn.stream,
        &Offer {
            from: Uuid::now_v7(),
            id: Uuid::now_v7(),
            kind: MailKind::Question,
            text: "why?".into(),
        },
    )
    .await
    .unwrap();
    assert!(matches!(
        read::<Ack>(&mut conn.stream).await,
        Ok(Ack::Refused)
    ));
    let mut conn = dir.connect(to.peer.run).await.unwrap();
    conn.stream.write_u32(u32::MAX).await.unwrap();
    assert!(read::<Ack>(&mut conn.stream).await.is_err());
    let conn = dir.connect(to.peer.run).await.unwrap();
    let cancel = CancellationToken::new();
    cancel.cancel();
    let mail = Mail {
        id: Uuid::now_v7().to_string(),
        from: Uuid::now_v7().to_string(),
        to: to.peer.run.to_string(),
        kind: MailKind::Question,
    };
    assert!(matches!(
        conn.send(mail, "why?".into(), &cancel).await,
        Err(ToolError::Cancelled)
    ));
    assert!(rx.try_recv().is_err());
    to.closed.cancel();
}
