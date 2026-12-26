// SPDX-License-Identifier: MIT OR Apache-2.0
// Copyright (c) 2026 Abhiruk Perera

//! The steps of a task: claim, promote, approve, demote, and who may take them.

use super::*;

/// What an agent takes a task as.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum Seat {
    Worker,
    Reviewer,
}

impl Seat {
    pub fn as_str(self) -> &'static str {
        match self {
            Seat::Worker => "worker",
            Seat::Reviewer => "reviewer",
        }
    }

    fn holder(self, ws: &mut Workspace) -> &mut Option<String> {
        match self {
            Seat::Worker => &mut ws.owner,
            Seat::Reviewer => &mut ws.reviewer,
        }
    }

    /// Whether `agent` may take this seat of `ws` now.
    fn is_open(self, ws: &Workspace, agent: &str) -> bool {
        ws.status == WorkspaceStatus::Active
            && ws.review_of.is_none()
            && match self {
                Seat::Worker => ws.state == Some(TaskState::Working) && ws.owner.is_none(),
                Seat::Reviewer => {
                    ws.state == Some(TaskState::Review)
                        && ws.reviewer.is_none()
                        && !same(ws.owner.as_deref(), agent)
                        && !ws.approvals.iter().any(|a| a.eq_ignore_ascii_case(agent))
                        && validate_workspace_name(&review_copy_name(&ws.name, agent)).is_ok()
                }
            }
    }
}

impl Engine {
    /// A task with a leader is in that leader's hands: only it, or the chief, may act on it.
    pub fn check_lead(&self, ws: &Workspace) -> Result<()> {
        // A person at the terminal acts as the chief.
        if let (Some(lead), Some(agent)) = (ws.leader.as_deref(), self.actor()) {
            anyhow::ensure!(
                self.chief || same(Some(lead), agent),
                "'{}' is led by '{lead}'; only {lead} or the chief (--chief) can do that",
                ws.name
            );
        }
        Ok(())
    }

    /// `check_lead`, but the task's owner (its worker) may also act on its own task.
    pub fn check_lead_or_owner(&self, ws: &Workspace) -> Result<()> {
        match self.actor() {
            Some(agent) if same(ws.owner.as_deref(), agent) => Ok(()),
            _ => self.check_lead(ws),
        }
    }

    /// Only the owner of a task may act on it, when it has one.
    pub(super) fn check_owner(&self, ws: &Workspace) -> Result<()> {
        match ws.owner.as_deref() {
            Some(owner) if !self.actor().is_some_and(|a| same(Some(owner), a)) => {
                anyhow::bail!(
                    "'{}' is owned by '{owner}'; act as it with --agent {owner}",
                    ws.name
                )
            }
            _ => Ok(()),
        }
    }

    /// A checkpoint is restored by the owner, reviewer or leader, the chief, or a person.
    pub(super) fn check_restore(&self, ws: &Workspace) -> Result<()> {
        if self.actor.is_none() || self.chief {
            return Ok(());
        }
        anyhow::ensure!(
            self.may_use(ws, &self.list()?),
            "'{}' is the review copy of another agent",
            ws.name
        );
        match ws.leader {
            Some(_) => self.check_lead_or_owner(ws),
            None => self.check_owner(ws),
        }
    }

    /// Give the acting agent the oldest task with that seat open; a reviewer also gets a
    /// copy to test in. `only` limits it to one workspace.
    pub fn claim(
        &self,
        seat: Seat,
        tags: &[String],
        only: Option<Uuid>,
    ) -> Result<Option<Workspace>> {
        let agent = self
            .actor()
            .context("claim needs --agent <name> (or SHADOW_AGENT)")?;
        if seat == Seat::Reviewer {
            // Fails before the task is claimed if the name cannot make a copy.
            validate_workspace_name(&review_copy_name("x", agent))?;
        }
        let take = |ws: &Workspace| {
            let wanted = only.is_none_or(|id| ws.id == id)
                && tags.iter().all(|t| ws.tags.contains(t))
                && seat.is_open(ws, agent);
            wanted.then(|| {
                let mut ws = ws.clone();
                *seat.holder(&mut ws) = Some(agent.to_string());
                ws.log(Some(agent), "claim", seat.as_str());
                ws
            })
        };
        let event = ("claimed", Some(agent), seat.as_str());
        let Some(ws) = self.db.claim_workspace(take, event)? else {
            return Ok(None);
        };
        if seat == Seat::Reviewer {
            let copy = review_copy_name(&ws.name, agent);
            let details = Details {
                review_of: Some(ws.id),
                ..Details::default()
            };
            if let Err(e) = self.create_with(&copy, Some(&ws.name), &details, |_| Ok(())) {
                self.edit(&ws, |w| {
                    w.reviewer = None;
                    Ok(())
                })?;
                return Err(e);
            }
        }
        Ok(Some(self.locate(ws)))
    }

    /// Give back a task the acting agent owns, or the review it holds, to the queue.
    pub fn release(&self, ws: &Workspace, text: &str) -> Result<Workspace> {
        let agent = self.actor().context("release needs --agent <name>")?;
        check_line("note", text)?;
        let seat = match same(ws.reviewer.as_deref(), agent) {
            true => Seat::Reviewer,
            false => Seat::Worker,
        };
        anyhow::ensure!(
            seat == Seat::Reviewer || same(ws.owner.as_deref(), agent),
            "'{}' is not held by '{agent}'",
            ws.name
        );
        check_not_copy(ws)?;
        anyhow::ensure!(
            seat == Seat::Reviewer || ws.state == Some(TaskState::Working),
            "'{}' is under review; only its reviewer can release it",
            ws.name
        );
        let done = self.edit_logged(ws, "released", Some(agent), text, |w| {
            *seat.holder(w) = None;
            w.log(Some(agent), "release", text);
            Ok(())
        })?;
        if seat == Seat::Reviewer {
            self.drop_review_copy(ws);
        }
        Ok(done)
    }

    /// Hand a working task to review. Only its owner may, when it has one.
    pub fn promote(&self, ws: &Workspace, text: &str) -> Result<Workspace> {
        let agent = self.actor();
        check_line("summary", text)?;
        check_not_copy(ws)?;
        self.check_owner(ws)?;
        anyhow::ensure!(
            ws.state == Some(TaskState::Working),
            "'{}' is not a working task; only one can be promoted",
            ws.name
        );
        self.check_idle(ws)?;
        // Catch up first, so the reviewed hash pins what the project will merge.
        if ws.parent_id.is_none()
            && let crate::merger::conflicts::CleanSync::Conflicts(paths) =
                crate::merger::conflicts::sync_clean(self, &ws.name)?
        {
            anyhow::bail!(
                "'{}' is behind the project and conflicts in {}: run `shadow sync {}`, fix them, then promote",
                ws.name,
                paths.join(", "),
                ws.name
            );
        }
        let fresh = self.find(&ws.name)?;
        let ws = &fresh;
        let hash = self.reviewed_hash_of(ws)?;
        self.edit_logged(ws, "promoted", agent, text, |w| {
            w.approvals.clear();
            w.reviewed_hash = Some(hash);
            // Whoever promotes owns the work, so it cannot also approve it.
            if w.owner.is_none() {
                w.owner = agent.map(str::to_string);
            }
            w.move_to(TaskState::Review, agent, "promote", text);
            Ok(())
        })
    }

    /// The hash of the task's files as they are now, to pin what reviewers look at.
    fn reviewed_hash_of(&self, ws: &Workspace) -> Result<String> {
        let manifest = self.workspace_manifest(ws)?;
        Ok(snapshot::sha256(&serde_json::to_vec(&manifest)?))
    }

    /// Whether the files of a promoted task changed after `promote` pinned them.
    pub fn changed_since_review(&self, ws: &Workspace) -> Result<bool> {
        Ok(match &ws.reviewed_hash {
            Some(hash) => self.reviewed_hash_of(ws)? != *hash,
            None => false,
        })
    }

    /// Approve a promoted task; its owner may not. Enough approvals approve it.
    pub fn approve(&self, ws: &Workspace, text: &str) -> Result<Workspace> {
        check_line("summary", text)?;
        let agent = self.actor().context("approve needs --agent <name>")?;
        anyhow::ensure!(
            !same(ws.owner.as_deref(), agent),
            "'{}' is owned by '{agent}'; an owner cannot approve its own work",
            ws.name
        );
        anyhow::ensure!(
            ws.state == Some(TaskState::Review),
            "'{}' is not in review; only a promoted task can be approved",
            ws.name
        );
        anyhow::ensure!(
            !ws.approvals.iter().any(|a| a.eq_ignore_ascii_case(agent)),
            "'{agent}' has already approved '{}'",
            ws.name
        );
        anyhow::ensure!(
            ws.reviewer
                .as_deref()
                .is_none_or(|r| r.eq_ignore_ascii_case(agent)),
            "'{}' is reserved for reviewer '{}'",
            ws.name,
            ws.reviewer.as_deref().unwrap_or_default()
        );
        check_not_copy(ws)?;
        self.check_idle(ws)?;
        anyhow::ensure!(
            !self.changed_since_review(ws)?,
            "'{}' changed after it was promoted; it must be demoted and promoted again",
            ws.name
        );
        let done = self.edit_logged(ws, "approved", Some(agent), text, |w| {
            w.approvals.push(agent.to_string());
            w.reviewer = None;
            w.log(Some(agent), "approve", text);
            if w.approvals.len() >= w.reviews_needed() as usize {
                w.state = Some(TaskState::Approved);
                w.state_at = Some(Utc::now());
            }
            Ok(())
        })?;
        self.drop_review_copy(ws);
        Ok(done)
    }

    /// Send a promoted task back to work with the reviewer's findings.
    pub fn demote(&self, ws: &Workspace, text: &str) -> Result<Workspace> {
        self.send_back(ws, self.actor(), text, "demoted")
    }

    /// Demote a promoted task, writing the event `kind` (the merge queue writes `sent_back` only).
    pub fn send_back(
        &self,
        ws: &Workspace,
        agent: Option<&str>,
        text: &str,
        kind: &str,
    ) -> Result<Workspace> {
        check_line("summary", text)?;
        anyhow::ensure!(
            ws.in_review(),
            "'{}' is not in review; only a promoted task can be demoted",
            ws.name
        );
        anyhow::ensure!(
            agent.is_none_or(|a| !same(ws.owner.as_deref(), a)),
            "'{}' is owned by '{}'; an owner cannot demote its own work",
            ws.name,
            agent.unwrap_or_default()
        );
        check_not_copy(ws)?;
        let done = self.edit_logged(ws, kind, agent, text, |w| {
            w.approvals.clear();
            w.reviewer = None;
            w.reviewed_hash = None;
            w.move_to(TaskState::Working, agent, "demote", text);
            Ok(())
        })?;
        self.drop_review_copy(ws);
        Ok(done)
    }

    /// Give up on a task. Only its owner may, when it has one.
    pub fn fail(&self, ws: &Workspace, text: &str) -> Result<Workspace> {
        let agent = self.actor();
        check_line("summary", text)?;
        check_not_copy(ws)?;
        self.check_owner(ws)?;
        anyhow::ensure!(
            ws.state == Some(TaskState::Working),
            "'{}' is not a working task",
            ws.name
        );
        let done = self.edit_logged(ws, "failed", agent, text, |w| {
            w.reviewer = None;
            w.reviewed_hash = None;
            w.move_to(TaskState::Failed, agent, "fail", text);
            Ok(())
        })?;
        self.drop_review_copy(ws);
        Ok(done)
    }

    /// The newest merged record of the workspace called `name`.
    pub fn merged_record(&self, name: &str) -> Result<Option<Workspace>> {
        Ok(self
            .list()?
            .into_iter()
            .filter(|w| w.name == name && w.status == WorkspaceStatus::Merged)
            .max_by_key(|w| w.created_at))
    }

    /// Note in the merged record of `name` who merged it.
    pub fn note_merged(&self, name: &str) -> Result<()> {
        if let Some(ws) = self.merged_record(name)? {
            self.edit(&ws, |w| {
                w.log(self.actor(), "merge", "merged into the project");
                Ok(())
            })?;
        }
        Ok(())
    }

    /// Tag a workspace: `add` is checked, the result is capped at [`MAX_TAGS`].
    pub fn tag(&self, ws: &Workspace, add: &[String], remove: &[String]) -> Result<Workspace> {
        check_not_copy(ws)?;
        let add: Vec<String> = add.iter().map(|t| validate_tag(t)).collect::<Result<_>>()?;
        let remove: Vec<String> = remove.iter().map(|t| t.to_ascii_lowercase()).collect();
        let mut tags: Vec<String> = ws
            .tags
            .iter()
            .filter(|t| !remove.contains(t))
            .cloned()
            .collect();
        for t in add {
            if !tags.contains(&t) {
                tags.push(t);
            }
        }
        anyhow::ensure!(
            tags.len() <= MAX_TAGS,
            "'{}' can have at most {MAX_TAGS} tags",
            ws.name
        );
        let text = tags.join(" ");
        self.edit_logged(ws, "tagged", self.actor(), &text, |w| {
            w.tags = tags;
            Ok(())
        })
    }

    /// Give the task to `agent`, which takes over as its owner; `lead` hands it to another leader.
    pub fn reassign(&self, ws: &Workspace, agent: &str, lead: Option<&str>) -> Result<Workspace> {
        let agent = agent_name(agent)?;
        let lead = lead.map(agent_name).transpose()?;
        check_not_copy(ws)?;
        anyhow::ensure!(ws.state.is_some(), "'{}' is not a task", ws.name);
        let text = match &lead {
            Some(lead) => format!("owner is now {agent}, led by {lead}"),
            None => format!("owner is now {agent}"),
        };
        self.edit_logged(ws, "reassigned", self.actor(), &text, |w| {
            w.owner = Some(agent.clone());
            if let Some(lead) = &lead {
                w.leader = Some(lead.clone());
            }
            w.log(self.actor(), "reassign", &text);
            Ok(())
        })
    }

    /// The copy that `agent` reviews `task` in.
    pub fn review_copy(&self, task: &Workspace, agent: &str) -> Result<Option<Workspace>> {
        let mut all = self.list()?.into_iter();
        Ok(all.find(|w| w.status == WorkspaceStatus::Active && is_review_copy(w, task, agent)))
    }

    /// Remove the review copy of `task`. A failure is only a warning: the task has
    /// already moved on.
    pub fn drop_review_copy(&self, task: &Workspace) {
        let Some(reviewer) = &task.reviewer else {
            return;
        };
        let Ok(Some(copy)) = self.review_copy(task, reviewer) else {
            return;
        };
        if let Err(e) = self.discard(&copy) {
            eprintln!(
                "warning: could not remove review copy '{}': {e:#}",
                copy.name
            );
        }
    }

    /// A merged task has no reviewer any more: clear it and remove its review copy.
    pub fn end_review(&self, ws: &Workspace) -> Result<()> {
        if ws.reviewer.is_none() {
            return Ok(());
        }
        if let Some(mut current) = self.by_id(ws.id)? {
            current.reviewer = None;
            self.db.put_workspace(&current)?;
        }
        self.drop_review_copy(ws);
        Ok(())
    }
}

/// Owner, description and summary are one line of visible text.
pub fn check_line(what: &str, text: &str) -> Result<()> {
    // Invisible and direction-changing characters could make `status` lie.
    if text.trim().is_empty() || text.chars().count() > 200 || text.chars().any(hidden_char) {
        anyhow::bail!("{what} must be one line of at most 200 visible characters");
    }
    Ok(())
}

/// Control and invisible or direction-changing characters, which `check_line` refuses.
pub fn hidden_char(c: char) -> bool {
    c.is_control()
        || matches!(c, '\u{200B}'..='\u{200F}' | '\u{2028}'..='\u{202E}'
            | '\u{2060}'..='\u{206F}' | '\u{FEFF}')
}

/// Agent names compare without case: records from before names were lowercased.
pub fn same(name: Option<&str>, agent: &str) -> bool {
    name.is_some_and(|n| n.eq_ignore_ascii_case(agent))
}

/// A task under review is frozen: its files are what the reviewers look at.
pub fn check_unfrozen(ws: &Workspace) -> Result<()> {
    anyhow::ensure!(
        !ws.in_review(),
        "'{}' is in review; it was promoted, wait for approve or demote",
        ws.name
    );
    Ok(())
}

/// A review copy is for testing a task; it is not a task itself.
pub fn check_not_copy(ws: &Workspace) -> Result<()> {
    anyhow::ensure!(
        ws.review_of.is_none(),
        "'{}' is a review copy, not a task",
        ws.name
    );
    Ok(())
}

/// Whether `copy` is the one `agent` reviews `task` in. The name alone does not tell:
/// `t.review-a.review-b` is agent `a.review-b` on `t`, or agent `b` on `t.review-a`.
pub fn is_review_copy(copy: &Workspace, task: &Workspace, agent: &str) -> bool {
    copy.review_of == Some(task.id)
        && copy
            .name
            .eq_ignore_ascii_case(&review_copy_name(&task.name, agent))
}

/// The workspace a reviewer `agent` works in on the task `ws`.
pub fn review_copy_name(ws: &str, agent: &str) -> String {
    format!("{ws}.review-{agent}")
}

/// Agent names are stored lowercase, so `Bob` and `bob` are the same agent.
pub fn agent_name(name: &str) -> Result<String> {
    let ok = (1..=64).contains(&name.len())
        && name.starts_with(|c: char| c.is_ascii_alphanumeric())
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'));
    anyhow::ensure!(
        ok,
        "agent names are letters, digits, '.', '-' and '_' (up to 64)"
    );
    Ok(name.to_ascii_lowercase())
}

/// Most tags a workspace can carry.
pub const MAX_TAGS: usize = 10;

/// A tag is a label of letters, digits, `-` and `_` (up to 30); it is stored lowercased.
pub fn validate_tag(tag: &str) -> Result<String> {
    let ok = (1..=30).contains(&tag.len())
        && tag
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'));
    anyhow::ensure!(
        ok,
        "tags are letters, digits, '-' and '_' (up to 30 characters): '{tag}'"
    );
    Ok(tag.to_ascii_lowercase())
}
