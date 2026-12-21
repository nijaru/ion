use std::{future::Future, path::PathBuf};

use super::{SkillCommand, TuiApp, TuiHost, commands::SKILL, turns::Delivery};

#[derive(Clone, Copy)]
struct Request {
    id: u64,
    rev: u64,
    delivery: Delivery,
}

#[derive(Default)]
pub(super) struct Submit {
    id: u64,
    pending: Option<Request>,
}

impl Submit {
    pub(super) fn start(&mut self, rev: u64, delivery: Delivery) {
        self.id += 1;
        self.pending = Some(Request {
            id: self.id,
            rev,
            delivery,
        });
    }

    pub(super) fn clear(&mut self) {
        self.pending = None;
    }

    pub(super) fn dependent(&self, rev: u64) -> bool {
        self.current(rev)
            .is_some_and(|r| r.delivery != Delivery::Start)
    }

    pub(super) fn withdraw(&mut self, rev: u64) -> bool {
        let pending = self.dependent(rev);
        if pending {
            self.clear();
        }
        pending
    }

    fn current(&self, rev: u64) -> Option<Request> {
        self.pending.filter(|req| req.rev == rev)
    }
}

impl TuiApp {
    pub(super) fn cancel_skill(&mut self) -> bool {
        if self.skill_submit.current(self.composer.rev()).is_none() {
            return false;
        }
        self.skill_submit.clear();
        self.status = Some("Skill invocation cancelled".into());
        self.dismiss_complete();
        true
    }

    fn skill_args(&self) -> Option<Result<(SkillCommand, String), String>> {
        let cmd = self.composer.text().trim_start().strip_prefix(SKILL)?;
        let (name, args) = cmd.split_once(char::is_whitespace).unwrap_or((cmd, ""));
        Some(match self.complete.skill(name)? {
            Ok(Some(skill)) => Ok((skill, args.trim().into())),
            Ok(None) if name.is_empty() => Err("Choose a skill with Tab".into()),
            Ok(None) => Err(format!("Unknown skill {name:?}")),
            Err(err) => Err(format!("Could not list skills: {err}")),
        })
    }

    fn skill_finished(&mut self, req: Request, res: Result<String, String>) {
        self.skill_submit.clear();
        match res {
            Ok(text) if self.can_submit_prompt(req.delivery == Delivery::FollowUp) => {
                let invocation = self.composer.take();
                self.status = None;
                self.queue_input(text, req.delivery, Some(invocation));
                self.update_complete();
            }
            Ok(_) => {}
            Err(err) => self.status = Some(err),
        }
        self.scheduler.immediate();
    }
}

type Rows = Result<Vec<SkillCommand>, String>;
type Read = Result<String, String>;
use super::terminal::{Job, recv};

pub(super) struct Jobs<L, R> {
    load: Option<Job<L>>,
    read: Option<Job<R>>,
    ready: Option<(u64, Read)>,
}

impl<L, R> Jobs<L, R>
where
    L: Future<Output = Rows>,
    R: Future<Output = Read>,
{
    pub(super) fn new() -> Self {
        Self {
            load: None,
            read: None,
            ready: None,
        }
    }

    pub(super) fn sync(
        &mut self,
        app: &mut TuiApp,
        input_empty: bool,
        load: impl FnOnce(PathBuf) -> L,
        read: impl FnOnce(SkillCommand, String) -> R,
    ) {
        let req = app.skill_submit.current(app.composer.rev());
        let scan = app.complete.skill_scan(req.is_some());
        if self.load.as_ref().map(|(id, _)| *id) != scan.map(|(id, _)| id) {
            self.load = scan.map(|(id, cwd)| (id, Box::pin(load(cwd.into()))));
        }
        let id = req.map(|req| req.id);
        if self.read.as_ref().is_some_and(|(i, _)| Some(*i) != id) {
            self.read = None;
        }
        if self.ready.as_ref().is_some_and(|(i, _)| Some(*i) != id) {
            self.ready = None;
        }
        // A ready expansion must yield to edits already queued for the composer.
        if let Some(req) = req.filter(|_| input_empty) {
            if let Some((_, res)) = self.ready.take() {
                app.skill_finished(req, res);
            } else if self.read.is_none()
                && let Some(args) = app.skill_args()
            {
                match args {
                    Ok((skill, args)) => self.read = Some((req.id, Box::pin(read(skill, args)))),
                    Err(err) => app.skill_finished(req, Err(err)),
                }
            }
        }
    }

    pub(super) async fn wait(&mut self) -> Option<(u64, Rows)> {
        tokio::select! {
            rows = recv(&mut self.load) => {
                Some(rows)
            }
            res = recv(&mut self.read) => {
                self.ready = Some(res);
                None
            }
        }
    }
}

pub(super) async fn expand(host: &impl TuiHost, skill: SkillCommand, args: String) -> Read {
    let name = skill.name.clone();
    host.expand_skill(skill, args)
        .await
        .map_err(|err| format!("Could not load skill {name}: {err}"))
}

#[cfg(test)]
mod tests;
