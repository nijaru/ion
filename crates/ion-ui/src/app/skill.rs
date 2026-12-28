use super::terminal::{Job, Work};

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

    pub(super) fn defer_steer(&mut self) {
        if let Some(req) = &mut self.pending
            && req.delivery == Delivery::Steer
        {
            req.delivery = Delivery::FollowUp;
        }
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
        if self
            .session
            .pending
            .skill
            .current(self.ui.composer.rev())
            .is_none()
        {
            return false;
        }
        self.session.pending.skill.clear();
        self.ui.status = Some("Skill invocation cancelled".into());
        self.dismiss_complete();
        true
    }

    fn skill_args(&self) -> Option<Result<(SkillCommand, String), String>> {
        let cmd = self.ui.composer.text().trim_start().strip_prefix(SKILL)?;
        let (name, args) = cmd.split_once(char::is_whitespace).unwrap_or((cmd, ""));
        Some(match self.session.complete.skill(name)? {
            Ok(Some(skill)) => Ok((skill, args.trim().into())),
            Ok(None) if name.is_empty() => Err("Choose a skill with Tab".into()),
            Ok(None) => Err(format!("Unknown skill {name:?}")),
            Err(err) => Err(format!("Could not list skills: {err}")),
        })
    }

    fn skill_finished(&mut self, req: Request, res: Result<String, String>) {
        self.session.pending.skill.clear();
        match res {
            Ok(text) if self.can_submit_prompt(req.delivery == Delivery::FollowUp) => {
                let invocation = self.ui.composer.take();
                self.ui.status = None;
                self.queue_input(text, req.delivery, Some(invocation));
                self.update_complete();
            }
            Ok(_) => {}
            Err(err) => self.ui.status = Some(err),
        }
        self.session.scheduler.immediate();
    }
}

type Rows = Result<Vec<SkillCommand>, String>;
type Read = Result<String, String>;

// A finished read still belongs to its invocation until queued edits drain.
enum Expansion<'a> {
    Reading(Work<'a, Read>),
    Ready(Read),
}

#[derive(Default)]
pub(super) struct Jobs<'a> {
    load: Job<'a, Rows>,
    expansion: Option<(u64, Expansion<'a>)>,
}

impl<'a> Jobs<'a> {
    pub(super) fn sync(&mut self, app: &mut TuiApp, input_empty: bool, host: &'a impl TuiHost) {
        let req = app.session.pending.skill.current(app.ui.composer.rev());
        self.load
            .sync_with(app.session.complete.skill_scan(req.is_some()), |cwd| {
                host.discover_skills(cwd.into())
            });
        if self.expansion.as_ref().map(|(id, _)| *id) != req.map(|r| r.id) {
            self.expansion = None;
        }
        let Some(req) = req.filter(|_| input_empty) else {
            return;
        };
        match self.expansion.take() {
            Some((_, Expansion::Ready(res))) => app.skill_finished(req, res),
            reading @ Some(_) => self.expansion = reading,
            None => match app.skill_args() {
                Some(Ok((skill, args))) => {
                    let work = Box::pin(expand(host, skill, args));
                    self.expansion = Some((req.id, Expansion::Reading(work)));
                }
                Some(Err(err)) => app.skill_finished(req, Err(err)),
                None => {}
            },
        }
    }

    pub(super) async fn wait(&mut self) -> Option<(u64, Rows)> {
        let Some((id, Expansion::Reading(work))) = &mut self.expansion else {
            return Some(self.load.wait().await);
        };
        tokio::select! {
            rows = self.load.wait() => Some(rows),
            res = work => {
                self.expansion = Some((*id, Expansion::Ready(res)));
                None
            }
        }
    }
}

async fn expand(host: &impl TuiHost, skill: SkillCommand, args: String) -> Read {
    let name = skill.name.clone();
    host.expand_skill(skill, args)
        .await
        .map_err(|err| format!("Could not load skill {name}: {err}"))
}

#[cfg(test)]
mod tests;
