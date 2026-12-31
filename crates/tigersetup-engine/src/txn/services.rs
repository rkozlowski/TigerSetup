//! The service operations of a transaction (`TigerSetup-Design.md` §5.16):
//! hold, set, release, delete.
//!
//! A service is **held** from the first operation of the transaction to the
//! one that releases it. The hold's undo record is the service's whole
//! configuration and whether it ran, so a crash at any later point — a
//! power cut included — knows what the service has to come back to. While
//! it is held Windows does not start it at boot; an action of the package
//! may start it, so the walk stops every held service again before the
//! first operation that touches the product's files, and disables it until
//! those are in place: that alone also stops a restart Windows had already
//! queued. A rollback does the same before it puts anything back.

use crate::report::Finding;
use crate::resource::service::{
    Before, Resolved, Spec, VALUE_KIND, counts_as_running, held, merged,
};
use crate::state::installation;
use crate::state::journal::{self, Applied, OpKind, OpState, OperationRow, Undo};
use crate::txn::executor::Executor;
use crate::win::service::{Config, Extras, Password, StartType, needs_logon_right, same_account};
use crate::{Error, Result};

/// `value_name` of a hold whose service has to run afterwards although it
/// does not run now: a rollback that came before could not start it again.
pub const SHOULD_RUN: &str = "should_run";

fn no_record(op: &OperationRow, what: &str) -> Error {
    Error::new(
        "journal_inconsistent",
        format!("operation {} has no {what}", op.sequence),
    )
}

fn before_of(op: &OperationRow) -> Result<Option<Before>> {
    match (op.previous_existed, op.previous_data.as_deref()) {
        (Some(true), Some(text)) => Before::deserialize(text).map(Some),
        (Some(true), None) => Err(no_record(op, "service state")),
        _ => Ok(None),
    }
}

fn previous_config(op: &OperationRow) -> Result<Option<Config>> {
    match (op.previous_existed, op.previous_data.as_deref()) {
        (Some(true), Some(text)) => Config::deserialize(text).map(Some),
        (Some(true), None) => Err(no_record(op, "service configuration")),
        _ => Ok(None),
    }
}

fn grants_logon(op: &OperationRow) -> bool {
    op.restore_data
        .as_deref()
        .and_then(|text| Resolved::deserialize(text).ok())
        .is_some_and(|resolved| resolved.grants_logon)
}

fn target_of(op: &OperationRow) -> Result<Config> {
    let text = op
        .restore_data
        .as_deref()
        .ok_or_else(|| no_record(op, "resolved service configuration"))?;
    // An engine before 0.19 recorded the configuration alone.
    Resolved::deserialize(text)
        .map(|resolved| resolved.config)
        .or_else(|_| Config::deserialize(text))
}

impl Executor<'_, '_> {
    /// The service an operation is about. A row whose program lies outside
    /// the installation is refused before anything is asked of Windows.
    fn spec_of(&self, op: &OperationRow) -> Result<Spec> {
        let spec = Spec::deserialize(
            op.value_data
                .as_deref()
                .ok_or_else(|| no_record(op, "service"))?,
        )?;
        spec.confine(&self.install_root)?;
        Ok(spec)
    }

    /// This transaction's operation of `kind` on the service.
    fn service_operation(&self, kind: OpKind, name: &str) -> Result<Option<OperationRow>> {
        Ok(journal::operations(self.db, &self.txn.id)?
            .into_iter()
            .find(|op| op.kind == kind && op.target.eq_ignore_ascii_case(name)))
    }

    /// What the hold recorded: the service before the transaction, and
    /// whether it has to run after it. `None` for one that was not there.
    fn held_service(&self, name: &str) -> Result<Option<(Before, bool)>> {
        let Some(op) = self.service_operation(OpKind::HoldService, name)? else {
            return Ok(None);
        };
        let wanted = op.value_name.as_deref() == Some(SHOULD_RUN);
        Ok(before_of(&op)?.map(|before| {
            let runs = before.running || wanted;
            (before, runs)
        }))
    }

    /// Whether the service the machine holds is the one the transaction
    /// holds: decided once, while the product's files were still there to
    /// resolve a path against.
    fn is_held(&self, name: &str, config: &Config) -> Result<bool> {
        Ok(self
            .held_service(name)?
            .is_some_and(|(before, _)| before.config.command_line == config.command_line))
    }

    /// The services this transaction deletes.
    fn services_going(&self) -> Result<Vec<String>> {
        Ok(journal::operations(self.db, &self.txn.id)?
            .into_iter()
            .filter(|op| op.kind == OpKind::DeleteService)
            .map(|op| op.target)
            .collect())
    }

    /// The service of an earlier installer that a new one continues. Only a
    /// service this transaction registers does: one the installation owned
    /// and somebody deleted since has nothing to do with it.
    fn taken_over(&self, op: &OperationRow) -> Result<Option<Before>> {
        if installation::owned_service(self.db, &op.target)?.is_some() {
            return Ok(None);
        }
        installation::legacy_service(self.db, &op.target)
    }

    pub(crate) fn prepare_service(&mut self, op: &mut OperationRow) -> Result<Undo> {
        let spec = self.spec_of(op)?;
        let current = self.services.config(&op.target)?;
        let record = |data: String| Undo {
            existed: true,
            previous_kind: Some(VALUE_KIND.to_string()),
            previous_data: Some(data),
            ..Undo::default()
        };
        Ok(match op.kind {
            OpKind::HoldService => match current {
                Some(config) if spec.is_ours(&config) => {
                    // A service on its way up or down is let arrive first:
                    // where it is going is what has to be recorded.
                    let state = self.services.settle(&op.target, spec.stop_timeout())?;
                    record(
                        Before {
                            config,
                            running: state.is_some_and(counts_as_running),
                            extras: Extras::default(),
                        }
                        .serialize(),
                    )
                }
                _ => Undo::default(),
            },
            OpKind::SetService => {
                let last = installation::owned_service(self.db, &op.target)?
                    .map(|record| Spec::deserialize(&record.declared))
                    .transpose()?;
                if let Some(config) = &current
                    && !spec.is_ours(config)
                    && !last.as_ref().is_some_and(|last| last.is_ours(config))
                {
                    return Err(Spec::name_in_use(config));
                }
                // The start type and the recovery the hold took away are still
                // the service's own; everything else is what it has now, an action's
                // changes included.
                let chosen = match (&current, self.held_service(&op.target)?) {
                    (Some(config), Some((before, _))) => Some(Config {
                        start: before.config.start,
                        recovery: before.config.recovery,
                        ..config.clone()
                    }),
                    _ => match &current {
                        Some(config) => Some(config.clone()),
                        None => self.taken_over(op)?.map(|before| before.config),
                    },
                };
                let going = self.services_going()?;
                let gone = |name: &str| {
                    going.iter().any(|other| other.eq_ignore_ascii_case(name))
                        || self.services.is_missing(name)
                };
                let merge = merged(&spec, last.as_ref(), chosen.as_ref(), &gone);
                for (code, settings) in [
                    ("service_setting_preserved", &merge.preserved),
                    ("service_setting_reset", &merge.reset),
                ] {
                    for setting in settings {
                        self.reporter
                            .event(code, format!("{} {}", op.target, setting.as_str()));
                        self.findings.push(Finding {
                            code,
                            path: Some(op.target.clone()),
                            detail: Some(setting.as_str().to_string()),
                        });
                    }
                }
                op.restore_kind = Some(VALUE_KIND.to_string());
                let mut resolved = merge.resolved;
                let account = &resolved.config.account;
                let new_account = current
                    .as_ref()
                    .is_none_or(|current| !same_account(&current.account, account));
                resolved.grants_logon = new_account
                    && needs_logon_right(account)
                    && !self.services.has_logon_right(account)?;
                op.restore_data = Some(resolved.serialize());
                Undo {
                    restore_kind: op.restore_kind.clone(),
                    restore_data: op.restore_data.clone(),
                    ..current
                        .map(|config| record(config.serialize()))
                        .unwrap_or_default()
                }
            }
            _ => match current {
                Some(config) if spec.is_ours(&config) || self.is_held(&op.target, &config)? => {
                    record(match op.kind {
                        // Registering it again would lose the rest.
                        OpKind::DeleteService => Before {
                            running: false,
                            extras: self.services.extras(&op.target)?,
                            config,
                        }
                        .serialize(),
                        _ => config.serialize(),
                    })
                }
                _ => Undo::default(),
            },
        })
    }

    pub(crate) fn mutate_service(&mut self, op: &OperationRow) -> Result<Applied> {
        let spec = self.spec_of(op)?;
        let name = op.target.as_str();
        match op.kind {
            OpKind::HoldService => {
                if let Some(before) = before_of(op)? {
                    self.services
                        .update(&held(&before.config, before.running), None)?;
                    self.stop_service(name, &spec)?;
                    // One that was stopped already may have stopped only now.
                    spec.wait_for_program();
                }
                Ok(Applied::none())
            }
            OpKind::SetService => {
                let target = target_of(op)?;
                if grants_logon(op) {
                    self.services.set_logon_right(&target.account, true)?;
                    self.reporter
                        .event("service_logon_right_granted", target.account.clone());
                }
                let password = self
                    .choices
                    .get(&name.to_ascii_lowercase())
                    .and_then(|choice| choice.password.clone());
                // Only the run that was given the password has it, not one
                // that finishes its work.
                if password.is_none() && spec.run.as_ref().is_some_and(|run| run.password) {
                    return Err(Error::new(
                        "service_password_required",
                        format!("the new password of service {name} is not at hand"),
                    ));
                }
                let runs = self.held_service(name)?.is_some_and(|(_, runs)| runs);
                let target = held(&target, runs);
                if self.services.config(name)?.is_some() {
                    // An action may have started it: a configuration counts
                    // from the next start.
                    self.stop_service(name, &spec)?;
                    self.services.update(&target, password.as_ref())?;
                } else {
                    self.create_service(&target, password.as_ref())?;
                    if let Some(before) = self.taken_over(op)? {
                        self.services.restore_extras(name, &before.extras)?;
                    }
                }
                Ok(Applied::none())
            }
            OpKind::ReleaseService => {
                let set = self
                    .service_operation(OpKind::SetService, name)?
                    .ok_or_else(|| no_record(op, "configuration to release"))?;
                let target = target_of(&set)?;
                let chosen = spec.run.as_ref().and_then(|run| run.start);
                let start = match self.held_service(name)? {
                    // Switched off by this very run.
                    Some(_) if chosen == Some(StartType::Disabled) => false,
                    Some((_, runs)) => runs,
                    None => {
                        let wanted = match self.taken_over(op)? {
                            Some(before) => before.running,
                            // Somebody who asks for a service started by
                            // hand starts it by hand.
                            None => spec.start_on_install && chosen != Some(StartType::Manual),
                        };
                        set.previous_existed != Some(true)
                            && wanted
                            && target.start != StartType::Disabled
                    }
                };
                if start {
                    let cancel = self.cancel_flag();
                    let started = std::time::Instant::now();
                    self.services
                        .start(name, spec.start_timeout(), &|| cancel.is_set())?;
                    self.reporter.event(
                        "service_started",
                        format!("{name} ms={}", started.elapsed().as_millis()),
                    );
                }
                // Only now may Windows start it by itself, and only what
                // the hold took away is given: an action may have changed
                // the rest in the meantime.
                if let Some(current) = self.services.config(name)? {
                    self.services.update(
                        &Config {
                            start: target.start,
                            recovery: target.recovery,
                            ..current
                        },
                        None,
                    )?;
                }
                Ok(Applied::none())
            }
            OpKind::DeleteService => match self.services.config(name)? {
                None => Ok(Applied::none()),
                Some(config) if !spec.is_ours(&config) && !self.is_held(name, &config)? => {
                    self.note_named("service_changed_preserved", name.to_string());
                    Ok(Applied::with_code(Some("service_changed_preserved")))
                }
                Some(_) => {
                    self.stop_service(name, &spec)?;
                    Ok(Applied::with_code(self.delete_service(name)?))
                }
            },
            _ => Err(no_record(op, "service operation")),
        }
    }

    fn create_service(&mut self, config: &Config, password: Option<&Password>) -> Result<()> {
        if self.services.is_going(&config.name) {
            self.reporter
                .event("service_waited_for", config.name.clone());
        }
        self.services.create(config, password)
    }

    fn delete_service(&mut self, name: &str) -> Result<Option<&'static str>> {
        if self.services.delete(name)? {
            return Ok(None);
        }
        self.note_named("service_delete_pending", name.to_string());
        Ok(Some("service_delete_pending"))
    }

    fn stop_service(&mut self, name: &str, spec: &Spec) -> Result<()> {
        let Some(status) = self.services.status(name)? else {
            return Ok(());
        };
        if status.state == crate::win::service::State::Stopped {
            return Ok(());
        }
        let started = std::time::Instant::now();
        self.services.stop(name, spec.stop_timeout())?;
        spec.wait_for_program();
        self.reporter.event(
            "service_stopped",
            format!("{name} ms={}", started.elapsed().as_millis()),
        );
        Ok(())
    }

    fn disable(&self, current: &Config) -> Result<()> {
        self.services.update(
            &Config {
                start: StartType::Disabled,
                ..current.clone()
            },
            None,
        )
    }

    /// Stops again whatever an action started, before the walk touches the
    /// product's files, and disables every held service: a restart Windows
    /// has already queued after a failure cannot be cancelled, and only a
    /// disabled service is not restarted. One that has its new
    /// configuration already — in a walk that a restart resumes — stays
    /// startable, because it is started next.
    pub(crate) fn stop_held_services(&mut self) -> Result<()> {
        let operations = journal::operations(self.db, &self.txn.id)?;
        for op in &operations {
            if op.kind != OpKind::HoldService || before_of(op)?.is_none() {
                continue;
            }
            let spec = self.spec_of(op)?;
            let is_set = operations.iter().any(|set| {
                set.kind == OpKind::SetService
                    && set.target.eq_ignore_ascii_case(&op.target)
                    && set.state == OpState::Applied
            });
            if !is_set && let Some(current) = self.services.config(&op.target)? {
                self.disable(&current)?;
            }
            self.stop_service(&op.target, &spec)?;
        }
        Ok(())
    }

    /// Stops every service the transaction got to, before a rollback puts
    /// anything back. One that will not stop is no reason not to try: only
    /// the undo that needs its files fails then, and is retried.
    pub(crate) fn stop_services_for_rollback(&mut self, operations: &[OperationRow]) -> Result<()> {
        for op in operations.iter().filter(|op| {
            op.kind.is_service()
                && !op.kind.is_keep()
                && !matches!(op.state, OpState::Planned | OpState::RolledBack)
        }) {
            let spec = self.spec_of(op)?;
            let holds = op.kind == OpKind::HoldService && before_of(op)?.is_some();
            let stopped = match self.services.config(&op.target) {
                Ok(Some(config)) if spec.is_ours(&config) => {
                    if holds { self.disable(&config) } else { Ok(()) }
                        .and_then(|()| self.stop_service(&op.target, &spec))
                }
                Ok(_) => Ok(()),
                Err(err) => Err(err),
            };
            if let Err(err) = stopped {
                self.reporter.event("service_not_stopped", err.to_string());
            }
        }
        Ok(())
    }

    pub(crate) fn undo_service(&mut self, op: &OperationRow) -> Result<()> {
        let spec = self.spec_of(op)?;
        let name = op.target.as_str();
        match op.kind {
            OpKind::HoldService => {
                let Some(before) = before_of(op)? else {
                    return Ok(());
                };
                let runs = before.running || op.value_name.as_deref() == Some(SHOULD_RUN);
                if !self.restore_service(&held(&before.config, runs), Some(&before.extras))? {
                    return Ok(());
                }
                if runs && let Err(err) = self.services.start(name, spec.start_timeout(), &|| false)
                {
                    self.reporter
                        .event("service_not_restarted", err.to_string());
                    self.findings.push(Finding {
                        code: "service_not_restarted",
                        path: Some(name.to_string()),
                        detail: Some(err.message),
                    });
                }
                self.services.update(&before.config, None)
            }
            OpKind::SetService => {
                match previous_config(op)? {
                    Some(previous) => {
                        self.restore_service(&previous, None)?;
                    }
                    None => {
                        if let Some(config) = self.services.config(name)?
                            && spec.is_ours(&config)
                        {
                            self.delete_service(name)?;
                        }
                    }
                }
                if grants_logon(op) {
                    // An account that cannot be reached any more is no
                    // reason to leave the product between two versions.
                    let account = target_of(op)?.account;
                    match self.services.set_logon_right(&account, false) {
                        Ok(()) => self
                            .reporter
                            .event("service_logon_right_taken_back", account),
                        Err(err) => {
                            self.reporter
                                .event("service_logon_right_left", err.to_string());
                            self.findings.push(Finding {
                                code: "service_logon_right_left",
                                path: Some(name.to_string()),
                                detail: Some(err.message),
                            });
                        }
                    }
                }
                Ok(())
            }
            OpKind::DeleteService => match (previous_config(op), before_of(op)) {
                (_, Ok(Some(before))) => self
                    .restore_service(&before.config, Some(&before.extras))
                    .map(|_| ()),
                // An engine before 0.19 recorded the configuration alone.
                (previous, _) => match previous? {
                    Some(previous) => self.restore_service(&previous, None).map(|_| ()),
                    None => Ok(()),
                },
            },
            _ => match previous_config(op)? {
                // The product's files are not back yet.
                Some(previous) if self.held_service(name)?.is_some() => self
                    .restore_service(
                        &Config {
                            start: StartType::Disabled,
                            ..previous
                        },
                        None,
                    )
                    .map(|_| ()),
                Some(previous) => self.restore_service(&previous, None).map(|_| ()),
                None => Ok(()),
            },
        }
    }

    /// Gives the service a configuration back, registering it again when it
    /// is gone. `false` when it could not be registered: an account's
    /// password is not something Windows gives out, so a service under a
    /// person's account is theirs to register again.
    fn restore_service(&mut self, config: &Config, extras: Option<&Extras>) -> Result<bool> {
        if let Some(current) = self.services.config(&config.name)? {
            // Somebody changed the account while the run was at work, and
            // the password of the one before is not to be had: everything
            // but the account is put back.
            if config.has_password() && !same_account(&current.account, &config.account) {
                self.services.update(
                    &Config {
                        account: current.account,
                        ..config.clone()
                    },
                    None,
                )?;
                self.findings.push(Finding {
                    code: "service_not_restored",
                    path: Some(config.name.clone()),
                    detail: Some(config.account.clone()),
                });
                return Ok(true);
            }
            self.services.update(config, None)?;
            return Ok(true);
        }
        match self.create_service(config, None) {
            Ok(()) => {
                self.note_named("service_recreated", config.name.clone());
                if let Some(extras) = extras {
                    self.services.restore_extras(&config.name, extras)?;
                }
                Ok(true)
            }
            Err(err) => {
                self.reporter.event("service_not_restored", err.to_string());
                self.findings.push(Finding {
                    code: "service_not_restored",
                    path: Some(config.name.clone()),
                    detail: Some(err.message),
                });
                Ok(false)
            }
        }
    }
}
