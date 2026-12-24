//! The calls the window makes to the panel's core, as data: a [`Job`] names one call with its
//! arguments, [`run`] makes it (blocking: always on a thread of its own, never on the window's)
//! and gives back a [`Reply`] or the core's error.
//!
//! A job that changes something that cannot simply be undone goes through the core's `_planned`
//! call and carries `plan`. Sent without one, the core does nothing and answers
//! `ErrorKind::Confirm` with the question, its warnings and the plan's token; the window asks it
//! in a dialog and, on yes, sends [`Job::confirmed`], the same job with the token. If what the
//! question described changed meanwhile, the core asks again ("It changed since you were asked;
//! look again.") with a fresh token, and the dialog shows that.

use model_gateway::panel::{
    AccessChanged, AccessView, Error, Firewall, Gateway, KeyChange, KeyEdit, KeyList, LimitChange, LimitsView, List,
    LogLines, MadeKey, NewKey, PublicChange, Recent, Status, Usage,
};

use crate::setup::{Check, Probe};

/// One call to the core.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Job {
    Status,
    Discovery {
        action: &'static str,
        provider: String,
        model: String,
        plan: Option<String>,
    },
    Setup(Probe),
    Keys,
    Usage(u64),
    Recent,
    Firewall,
    Access,
    /// The log after this line number (0: its last lines).
    Log(u64),
    Limits,
    /// One live limit; `save`: the live limits also written to the gateway's config file.
    SetLimit {
        name: String,
        value: String,
        save: bool,
        plan: Option<String>,
    },
    SaveLimits {
        plan: Option<String>,
    },
    /// A key's own limits.
    UpdateKey {
        edit: KeyEdit,
        plan: Option<String>,
    },
    CancelRun {
        id: String,
        plan: Option<String>,
    },
    /// One waiting or idle run, or all of them.
    EndWaiting {
        id: Option<String>,
        plan: Option<String>,
    },
    Drain {
        on: bool,
        plan: Option<String>,
    },
    CreateKey(NewKey),
    RevokeKey {
        name: String,
        plan: Option<String>,
    },
    RotateKey {
        name: String,
        days: Option<u64>,
        plan: Option<String>,
    },
    PruneKeys {
        plan: Option<String>,
    },
    SetPublic {
        on: bool,
        cancel: bool,
        plan: Option<String>,
    },
    ChangeList {
        list: List,
        address: String,
        add: bool,
        overwrite: bool,
        plan: Option<String>,
    },
    SetAccess {
        app: String,
        policies: Vec<String>,
        plan: Option<String>,
    },
}

/// What a call gave back.
#[derive(Debug, Clone)]
pub enum Reply {
    Status(Box<Status>),
    Setup(String),
    Keys(KeyList),
    Usage(Box<Usage>),
    Recent(Recent),
    Firewall(Box<Firewall>),
    Access(AccessView),
    Log(LogLines),
    Limits(Box<LimitsView>),
    LimitChange(LimitChange),
    Done,
    /// Runs ended.
    Ended(u64),
    /// Whether the gateway drains now.
    Draining(bool),
    Made(MadeKey),
    KeyChange(KeyChange),
    Public(PublicChange),
    AccessChanged(Box<AccessChanged>),
}

impl Job {
    /// The same job, asked and answered yes: with the token of the plan it was asked about.
    pub fn confirmed(&self, token: Option<String>) -> Job {
        let mut job = self.clone();
        if let Some(plan) = job.plan_mut() {
            *plan = token;
        }
        job
    }

    /// The same job with no plan: as it is first sent, to ask.
    pub fn unplanned(&self) -> Job {
        self.confirmed(None)
    }

    fn plan_mut(&mut self) -> Option<&mut Option<String>> {
        match self {
            Job::CancelRun { plan, .. }
            | Job::Discovery { plan, .. }
            | Job::EndWaiting { plan, .. }
            | Job::Drain { plan, .. }
            | Job::RevokeKey { plan, .. }
            | Job::RotateKey { plan, .. }
            | Job::PruneKeys { plan }
            | Job::SetPublic { plan, .. }
            | Job::ChangeList { plan, .. }
            | Job::SetAccess { plan, .. }
            | Job::SetLimit { plan, .. }
            | Job::SaveLimits { plan }
            | Job::UpdateKey { plan, .. } => Some(plan),
            _ => None,
        }
    }

    /// A job that only reads: it may be made again at any time, and two of the same kind at once
    /// are one too many.
    pub fn is_read(&self) -> bool {
        matches!(
            self,
            Job::Status
                | Job::Setup(_)
                | Job::Keys
                | Job::Usage(_)
                | Job::Recent
                | Job::Firewall
                | Job::Access
                | Job::Log(_)
                | Job::Limits
        )
    }

    /// The dialog's title and its Yes button, for the question of this job.
    pub fn question_words(&self) -> (&'static str, &'static str) {
        match self {
            Job::CancelRun { .. } => ("Cancel the run?", "Cancel the run"),
            Job::EndWaiting { id: Some(_), .. } => ("End this run?", "End it"),
            Job::EndWaiting { id: None, .. } => ("End every waiting and idle run?", "End them"),
            Job::Drain { .. } => ("Drain the gateway?", "Drain"),
            Job::RevokeKey { .. } => ("Revoke the key?", "Revoke the key"),
            Job::RotateKey { .. } => ("Rotate the key?", "Rotate the key"),
            Job::PruneKeys { .. } => ("Remove the revoked keys?", "Remove them"),
            Job::SetPublic { on: true, .. } => ("Switch public access on?", "Switch on"),
            Job::SetPublic { .. } => ("Switch public access off?", "Switch off"),
            Job::ChangeList { overwrite: true, .. } => ("Replace the rule?", "Replace it"),
            Job::ChangeList { .. } => ("Change Cloudflare?", "Yes, change it"),
            Job::SetAccess { .. } => ("Change Cloudflare Access?", "Save"),
            Job::SetLimit { .. } => ("Change the limit?", "Change it"),
            Job::SaveLimits { .. } => ("Save the limits?", "Save"),
            Job::Discovery { action: "approve", .. } => ("Approve this model?", "Approve"),
            Job::Discovery { .. } => ("Change model discovery?", "Apply"),
            Job::UpdateKey { .. } => ("Change the key's limits?", "Change them"),
            _ => ("Are you sure?", "Yes, do it"),
        }
    }
}

/// Makes the call. Blocks until it is done.
pub fn run(gw: &Gateway, job: &Job) -> Result<Reply, Error> {
    Ok(match job {
        Job::Status => Reply::Status(Box::new(gw.status())),
        Job::Discovery { action, provider, model, plan } => {
            gw.discovery_planned(action, provider, model, plan.as_deref())?;
            Reply::Done
        }
        Job::Setup(probe) => return probe.run(gw),
        Job::Keys => Reply::Keys(gw.keys()?),
        Job::Usage(days) => Reply::Usage(Box::new(gw.usage(*days)?)),
        Job::Recent => Reply::Recent(gw.recent()?),
        Job::Firewall => Reply::Firewall(Box::new(gw.firewall()?)),
        Job::Access => Reply::Access(gw.access()?),
        Job::Log(after) => Reply::Log(gw.log(*after)?),
        Job::Limits => Reply::Limits(Box::new(gw.limits()?)),
        Job::SetLimit { name, value, save, plan } => {
            Reply::LimitChange(gw.set_limit_planned(name, value, *save, plan.as_deref())?)
        }
        Job::SaveLimits { plan } => Reply::LimitChange(gw.save_limits_planned(plan.as_deref())?),
        Job::UpdateKey { edit, plan } => Reply::KeyChange(gw.update_key_planned(edit, plan.as_deref())?),
        Job::CancelRun { id, plan } => {
            gw.cancel_run_planned(id, plan.as_deref())?;
            Reply::Done
        }
        Job::EndWaiting { id, plan } => Reply::Ended(gw.end_waiting_planned(id.as_deref(), plan.as_deref())?),
        Job::Drain { on, plan } => Reply::Draining(gw.drain_planned(*on, plan.as_deref())?),
        Job::CreateKey(new) => Reply::Made(gw.create_key(new)?),
        Job::RevokeKey { name, plan } => Reply::KeyChange(gw.revoke_key_planned(name, plan.as_deref())?),
        Job::RotateKey { name, days, plan } => {
            Reply::Made(crate::local::rotate_gateway_key(gw, name, *days, plan.as_deref())?)
        }
        Job::PruneKeys { plan } => Reply::KeyChange(gw.prune_keys_planned(plan.as_deref())?),
        Job::SetPublic { on, cancel, plan } => Reply::Public(gw.set_public_planned(*on, *cancel, plan.as_deref())?),
        Job::ChangeList { list, address, add, overwrite, plan } => {
            Reply::Firewall(Box::new(gw.change_list_planned(*list, address, *add, *overwrite, plan.as_deref())?))
        }
        // The application is always named: the core will not pick one that covers other hosts.
        Job::SetAccess { app, policies, plan } => {
            Reply::AccessChanged(Box::new(gw.set_access_policies_planned(Some(app), policies, plan.as_deref())?))
        }
    })
}

/// Which gateway a job went to: the one of the saved settings, or one made from the Settings
/// page's values for a test.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Origin {
    Main,
    /// "Test connection": which test.
    Test(Test),
    Setup {
        check: Check,
        revision: u64,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Test {
    Ssh,
    Cloudflare,
    Access,
}

impl Test {
    pub fn job(self) -> Job {
        match self {
            Test::Ssh => Job::Status,
            Test::Cloudflare => Job::Firewall,
            Test::Access => Job::Access,
        }
    }
}

/// A job's answer as it comes back to the window. `gen` is the generation of the settings it was
/// made with: an answer from before a change of settings is dropped.
#[derive(Debug, Clone)]
pub struct Done {
    pub gen: u64,
    pub origin: Origin,
    pub job: Job,
    pub result: Result<Reply, Error>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_confirmed_job_is_the_same_job_with_the_plans_token() {
        let job = Job::RotateKey { name: "phone".into(), days: Some(30), plan: None };
        let yes = job.confirmed(Some("0123abcd0123abcd".into()));
        assert_eq!(yes, Job::RotateKey { name: "phone".into(), days: Some(30), plan: Some("0123abcd0123abcd".into()) });
        assert_eq!(yes.unplanned(), job);
        assert_eq!(Job::Keys.confirmed(Some("x".into())), Job::Keys);
        let job = Job::ChangeList {
            list: List::Block,
            address: "203.0.113.9".into(),
            add: true,
            overwrite: false,
            plan: None,
        };
        assert!(matches!(job.confirmed(Some("t".into())), Job::ChangeList { plan: Some(_), .. }));
    }

    #[test]
    fn reads_are_told_from_changes() {
        assert!(Job::Status.is_read() && Job::Log(3).is_read());
        assert!(!Job::PruneKeys { plan: None }.is_read());
        assert!(!Job::CreateKey(NewKey::default()).is_read());
    }
}
