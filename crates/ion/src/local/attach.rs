use ion_proto::{
    attach::{Attachment, Update},
    framing, stdio,
};
use tokio::io::AsyncWriteExt;
use uuid::Uuid;

use crate::{Result, terminal_text::Filter};

pub async fn follow(id: Uuid, json: bool) -> Result<()> {
    let mut out = stdio::stdout()?;
    let (mut view, hello) = Attachment::open(id).await?;
    let stream = async {
        let mut next = Some(hello);
        let mut activity = None;
        while let Some(update) = next {
            if json {
                framing::write_json_line(&mut out, &update).await?;
            } else {
                let line = match update {
                    Update::Attached { session, after, .. } => format!(
                        "Watching {session} after #{} · read only · Ctrl+C detaches",
                        after.0
                    ),
                    Update::Committed { seq, summary } => {
                        activity = None;
                        format!("#{} {summary}", seq.0)
                    }
                    Update::Live { rev, tools, text } => {
                        // Interactive streams send replacement snapshots. Don't
                        // fill scrollback with repeated provisional paragraphs.
                        let state = (rev, tools, text.is_empty());
                        if activity.replace(state) == Some(state) {
                            next = view.next().await?;
                            continue;
                        }
                        if tools > 0 {
                            format!("… {tools} active tools")
                        } else if !text.is_empty() {
                            "… drafting response".into()
                        } else {
                            "… working".into()
                        }
                    }
                };
                let line = Filter::default().strip(&line);
                out.write_all(line.as_bytes()).await?;
                out.write_all(b"\n").await?;
                out.flush().await?;
            }
            next = view.next().await?;
        }
        Ok(())
    };
    tokio::select! {
        () = stdio::shutdown()? => Ok(()),
        result = stream => result,
    }
}
