//! The single job worker: claims queued jobs, runs them with cancel tokens, cancels and unlocks.

use crate::pipeline::preflight::PdfPasswords;
use crate::pipeline::runner::{self, ActiveRun, RunCtx};
use crate::pipeline::secrets::{self, JobSecretStore};
use crate::pipeline::{
    plan_execution_units, resolve_recorded_batch_indices, JobRequest, PlannedUnit,
};
use refract_core::cancel::CancelToken;
use refract_core::error::{ErrorCode, RefractError};
use refract_core::job::JobState;
use refract_core::tools::ToolId;
use refract_engine::pdf;
use refract_engine::pdf::SecretPassword;
use std::path::PathBuf;
use std::sync::{mpsc, Arc, Mutex};
use std::thread;

use crate::app::{push_ui_event, UiEvent};
use crate::jobs::{
    apply_result_to_jobs, awaiting_member, begin_probing, job_key, move_job_guarded, prune_secrets,
    reject_recorded_batch, set_state, JobKey, JobRecord,
};
use crate::tools::{
    execute_batch_images_to_pdf_in, execute_batch_merge_pdf_in,
    execute_batch_merge_pdf_with_passwords, process_job_in, process_job_with_password_in,
};
use crate::MainWindow;

/// Clear the queue, keeping jobs that are running (cancel them first to remove them).
pub(crate) fn clear_jobs_guarded(shared: &Shared) -> usize {
    let mut store = shared.jobs.lock().unwrap();
    let active = shared.active.lock().unwrap();
    store.retain(|j| !runner::can_remove_or_move(j.status) || active.is_running(j.id));
    drop(active);
    prune_secrets(&store, &shared.secrets);
    store.len()
}

pub(crate) enum PasswordUnlockClaim {
    Single(JobRecord),
    MergeBatch {
        request: JobRequest,
        members: Vec<JobRecord>,
    },
}

impl PasswordUnlockClaim {
    pub(crate) fn ids(&self) -> Vec<i32> {
        match self {
            PasswordUnlockClaim::Single(job) => vec![job.id],
            PasswordUnlockClaim::MergeBatch { members, .. } => {
                members.iter().map(|j| j.id).collect()
            }
        }
    }
}

/// Run one unit of work for `ids` (already in `Probing`). Stages reported by the work (`Running`,
/// `Verifying`) are applied to the jobs as they happen; the final state comes from the furthest
/// stage reached plus the result (see `final_state`).
pub(crate) fn run_unit(
    jobs_store: &Arc<Mutex<Vec<JobRecord>>>,
    ids: &[i32],
    cancel: &CancelToken,
    ui_tx: Option<&mpsc::Sender<UiEvent>>,
    work: impl FnOnce(&RunCtx<'_>) -> Result<PathBuf, RefractError>,
) -> Result<PathBuf, RefractError> {
    let on_stage = |stage: JobState| {
        let mut store = jobs_store.lock().unwrap();
        for j in store.iter_mut().filter(|j| ids.contains(&j.id)) {
            set_state(j, stage);
        }
        if let Some(tx) = ui_tx {
            push_ui_event(tx, UiEvent::JobsUpdated(store.clone()));
        }
    };
    let ctx = RunCtx::new(cancel, &on_stage);
    let result = work(&ctx);
    let mut store = jobs_store.lock().unwrap();
    apply_result_to_jobs(&mut store, ids, &result);
    if let Some(tx) = ui_tx {
        push_ui_event(tx, UiEvent::JobsUpdated(store.clone()));
    }
    result
}

/// Claim a password-waiting job (or its whole recorded merge batch) for an unlock attempt,
/// moving it to `Probing`. Runs on the single worker, so two unlocks of the same job can't race:
/// the second finds the job no longer in `NeedsPassword` and is refused.
pub(crate) fn try_claim_password_unlock(
    jobs_store: &Arc<Mutex<Vec<JobRecord>>>,
    job_id: i32,
    ui_tx: Option<&mpsc::Sender<UiEvent>>,
) -> Option<Result<PasswordUnlockClaim, RefractError>> {
    let outcome = {
        let mut store = jobs_store.lock().unwrap();
        let target_idx = store.iter().position(|j| j.id == job_id)?;
        let target = store[target_idx].clone();

        if target.status != JobState::NeedsPassword {
            return Some(Err(RefractError::new(
                ErrorCode::InvalidOption,
                format!(
                    "Job {} is not awaiting a password (current status: {:?}).",
                    job_id, target.status
                ),
            )));
        }

        if target.request.tool() == ToolId::MergePdf {
            match resolve_recorded_batch_indices(
                &store,
                job_id,
                &target.last_batch_member_ids,
                |j| j.id,
                |j| &j.request,
                |j| j.status == JobState::NeedsPassword,
            ) {
                Ok(indices) => {
                    let mut members = Vec::with_capacity(indices.len());
                    for idx in indices {
                        let id = store[idx].id;
                        begin_probing(&mut store, &[id]);
                        members.push(store[idx].clone());
                    }
                    if let Some(tx) = ui_tx {
                        push_ui_event(tx, UiEvent::JobsUpdated(store.clone()));
                    }
                    Ok(PasswordUnlockClaim::MergeBatch {
                        request: target.request,
                        members,
                    })
                }
                Err(err) => {
                    reject_recorded_batch(&mut store, job_id, &target.last_batch_member_ids, &err);
                    if let Some(tx) = ui_tx {
                        push_ui_event(tx, UiEvent::JobsUpdated(store.clone()));
                    }
                    Err(err)
                }
            }
        } else {
            begin_probing(&mut store, &[job_id]);
            let claimed = store[target_idx].clone();
            if let Some(tx) = ui_tx {
                push_ui_event(tx, UiEvent::JobsUpdated(store.clone()));
            }
            Ok(PasswordUnlockClaim::Single(claimed))
        }
    };

    Some(outcome)
}

/// Run an unlock with the password the user just entered.
///
/// Single jobs use the password once and drop it (zeroing it). For merge-pdf, the password is
/// stored for the member whose file is awaiting one, then every stored password for the batch is
/// taken out of the store for the attempt (no lock is held while the engine runs). Each member
/// uses its own password; files without one try the others, newest first. Afterwards a password
/// is put back only if its job still awaits one (a wrong one is dropped), via `prune_secrets`.
pub(crate) fn complete_password_unlock_claim(
    jobs_store: &Arc<Mutex<Vec<JobRecord>>>,
    secret_store: &Mutex<JobSecretStore>,
    claim: PasswordUnlockClaim,
    entered: SecretPassword,
    cancel: &CancelToken,
    ui_tx: Option<&mpsc::Sender<UiEvent>>,
) -> Result<PathBuf, RefractError> {
    let (ids, result, taken) = match claim {
        PasswordUnlockClaim::MergeBatch { request, members } => {
            let ids: Vec<i32> = members.iter().map(|j| j.id).collect();
            let key = members
                .iter()
                .find(|j| j.awaiting_password)
                .unwrap_or(&members[0])
                .id;
            let taken = {
                let mut secrets = secret_store.lock().unwrap();
                secrets.insert(key, entered);
                secrets.take(&ids)
            };
            let per_input: Vec<Option<&str>> = taken
                .iter()
                .map(|e| e.as_ref().map(|(_, pw)| pw.as_str()))
                .collect();
            let guesses: Vec<&str> = secrets::newest_first(&taken)
                .into_iter()
                .filter_map(|i| per_input[i])
                .collect();
            let passwords = PdfPasswords {
                all: None,
                per_input: &per_input,
                guesses: &guesses,
            };
            let res = run_unit(jobs_store, &ids, cancel, ui_tx, |ctx| {
                execute_batch_merge_pdf_with_passwords(&members, &request, passwords, ctx)
            });
            drop(guesses);
            drop(per_input);
            (ids, res, taken)
        }
        PasswordUnlockClaim::Single(job) => {
            let ids = vec![job.id];
            let res = run_unit(jobs_store, &ids, cancel, ui_tx, |ctx| {
                process_job_with_password_in(&job, &entered, ctx)
            });
            drop(entered);
            (ids, res, Vec::new())
        }
    };

    let store = jobs_store.lock().unwrap();
    {
        // Lock order everywhere: jobs, then secrets.
        let wrong_index = match &result {
            Err(e) if e.code == ErrorCode::WrongPassword => pdf::input_index_of(e),
            _ => None,
        };
        let mut secrets = secret_store.lock().unwrap();
        for (i, (id, entry)) in ids.iter().zip(taken).enumerate() {
            if let Some(entry) = entry {
                if Some(i) != wrong_index {
                    secrets.restore(*id, entry);
                }
            }
        }
    }
    prune_secrets(&store, secret_store);

    if let Some(tx) = ui_tx {
        push_ui_event(tx, UiEvent::JobsUpdated(store.clone()));
    }
    result
}

/// Work for the single job worker, run one command at a time.
pub(crate) enum Command {
    /// "Process all": every waiting job, in queue order, grouped where the tool combines files.
    ProcessAll,
    /// A retry prepared on the UI thread: these jobs were moved to a fresh `Queued` attempt.
    Retry(Vec<JobKey>),
    /// The password the user entered for a job (zeroed when the command is dropped).
    /// `for_member` is the file the dialog was asking about; a submission for a prompt that has
    /// since moved on (e.g. a merge advanced to its next locked file) is discarded.
    Unlock {
        job_id: i32,
        for_member: i32,
        password: SecretPassword,
    },
}

/// State shared by the UI handlers and the worker.
#[derive(Clone)]
pub(crate) struct Shared {
    pub(crate) jobs: Arc<Mutex<Vec<JobRecord>>>,
    pub(crate) secrets: Arc<Mutex<JobSecretStore>>,
    pub(crate) active: Arc<Mutex<ActiveRun>>,
}

impl Shared {
    #[cfg(test)]
    pub(crate) fn for_store(jobs: &Arc<Mutex<Vec<JobRecord>>>) -> Self {
        Self {
            jobs: Arc::clone(jobs),
            secrets: Arc::new(Mutex::new(JobSecretStore::new())),
            active: Arc::new(Mutex::new(ActiveRun::default())),
        }
    }
}

pub(crate) fn set_running(window: &slint::Weak<MainWindow>, running: bool) {
    let window = window.clone();
    let _ = slint::invoke_from_event_loop(move || {
        if let Some(w) = window.upgrade() {
            w.set_is_running(running);
        }
    });
}

/// Start the single worker thread. Every run (Process all, retry, unlock) goes through it, so runs
/// never overlap, and each unit's cancel token is registered before its jobs start.
pub(crate) fn spawn_worker(
    shared: Shared,
    window: slint::Weak<MainWindow>,
    ui_tx: mpsc::Sender<UiEvent>,
) -> mpsc::Sender<Command> {
    let (tx, rx) = mpsc::channel::<Command>();
    thread::spawn(move || {
        while let Ok(command) = rx.recv() {
            set_running(&window, true);
            shared.active.lock().unwrap().set_busy(true);
            execute_command(&shared, command, Some(&ui_tx));
            shared.active.lock().unwrap().set_busy(false);
            set_running(&window, false);
        }
    });
    tx
}

pub(crate) fn execute_command(
    shared: &Shared,
    command: Command,
    ui_tx: Option<&mpsc::Sender<UiEvent>>,
) {
    match command {
        Command::ProcessAll => run_all_waiting(shared, ui_tx),
        Command::Retry(keys) => run_retry(shared, &keys, ui_tx),
        Command::Unlock {
            job_id,
            for_member,
            password,
        } => run_unlock(shared, job_id, for_member, password, ui_tx),
    }
}

pub(crate) fn status(
    ui_tx: Option<&mpsc::Sender<UiEvent>>,
    text: impl Into<String>,
    progress: f32,
) {
    if let Some(tx) = ui_tx {
        push_ui_event(tx, UiEvent::StatusUpdate(text.into(), progress));
    }
}

/// Register `ids` as the running unit, run `work` with its cancel token, then unregister.
pub(crate) fn run_registered(shared: &Shared, ids: &[i32], work: impl FnOnce(&CancelToken)) {
    let token = shared.active.lock().unwrap().start(ids);
    work(&token);
    shared.active.lock().unwrap().finish(ids);
}

/// Take the jobs among `ids` that still exist and are still `Queued`: move them to `Probing`
/// (recording them as one batch when `record_batch`) and return fresh copies in `ids` order.
/// The check and the move happen under one lock, so a cancel or remove can never slip in between
/// (a job canceled or removed after planning is simply not claimed). Register the unit right
/// after; a cancel landing in that instant is kept by `ActiveRun` and applied when it starts.
pub(crate) fn claim_queued(
    shared: &Shared,
    keys: &[JobKey],
    record_batch: bool,
    ui_tx: Option<&mpsc::Sender<UiEvent>>,
) -> Vec<JobRecord> {
    let mut store = shared.jobs.lock().unwrap();
    // A job is claimed only for the attempt the run was planned for: if it was canceled and
    // retried meanwhile, the retry's own command owns the new attempt.
    let claimed_ids: Vec<i32> = keys
        .iter()
        .filter(|(id, attempt)| {
            store
                .iter()
                .any(|j| j.id == *id && j.attempt == *attempt && j.status == JobState::Queued)
        })
        .map(|(id, _)| *id)
        .collect();
    if claimed_ids.is_empty() {
        return Vec::new();
    }
    if record_batch {
        let shared_ids: Arc<[i32]> = claimed_ids.clone().into();
        for j in store.iter_mut().filter(|j| claimed_ids.contains(&j.id)) {
            j.last_batch_member_ids = Arc::clone(&shared_ids);
        }
    }
    begin_probing(&mut store, &claimed_ids);
    if let Some(tx) = ui_tx {
        push_ui_event(tx, UiEvent::JobsUpdated(store.clone()));
    }
    claimed_ids
        .iter()
        .filter_map(|id| store.iter().find(|j| j.id == *id).cloned())
        .collect()
}

pub(crate) fn run_all_waiting(shared: &Shared, ui_tx: Option<&mpsc::Sender<UiEvent>>) {
    let waiting: Vec<JobRecord> = {
        let store = shared.jobs.lock().unwrap();
        store
            .iter()
            .filter(|j| j.status == JobState::Queued)
            .cloned()
            .collect()
    };
    if waiting.is_empty() {
        status(ui_tx, "No pending jobs", -1.0);
        return;
    }
    status(ui_tx, "Starting…", 0.0);

    let planned_units = plan_execution_units(waiting, |j| &j.request);
    let total_units = planned_units.len();

    for (completed, unit) in planned_units.into_iter().enumerate() {
        let progress = completed as f32 / total_units as f32;
        match unit {
            PlannedUnit::Batch {
                tool: tool @ (ToolId::MergePdf | ToolId::ImagesToPdf),
                request,
                items,
            } => {
                let keys: Vec<JobKey> = items.iter().map(job_key).collect();
                let members = claim_queued(shared, &keys, true, ui_tx);
                if members.is_empty() {
                    continue;
                }
                let ids: Vec<i32> = members.iter().map(|j| j.id).collect();
                let message = if tool == ToolId::MergePdf {
                    format!("Merging {} PDFs…", members.len())
                } else {
                    format!("Compiling {} images into PDF…", members.len())
                };
                run_registered(shared, &ids, |cancel| {
                    status(ui_tx, message, progress);
                    let _ = run_unit(&shared.jobs, &ids, cancel, ui_tx, |ctx| {
                        if tool == ToolId::MergePdf {
                            execute_batch_merge_pdf_in(&members, &request, ctx)
                        } else {
                            execute_batch_images_to_pdf_in(&members, &request, ctx)
                        }
                    });
                });
            }
            PlannedUnit::Batch { items, .. } => {
                for job in items {
                    run_single(shared, job_key(&job), completed, total_units, ui_tx);
                }
            }
            PlannedUnit::Single(job) => {
                run_single(shared, job_key(&job), completed, total_units, ui_tx)
            }
        }
        status(
            ui_tx,
            format!("Completed {} of {}", completed + 1, total_units),
            (completed + 1) as f32 / total_units as f32,
        );
    }
    status(ui_tx, "All done", 1.0);
}

pub(crate) fn run_single(
    shared: &Shared,
    key: JobKey,
    completed: usize,
    total_units: usize,
    ui_tx: Option<&mpsc::Sender<UiEvent>>,
) {
    let Some(job) = claim_queued(shared, &[key], false, ui_tx).pop() else {
        return;
    };
    run_registered(shared, &[key.0], |cancel| {
        run_single_job_in_store(&shared.jobs, &job, completed, total_units, cancel, ui_tx);
    });
}

pub(crate) fn run_single_job_in_store(
    jobs_store: &Arc<Mutex<Vec<JobRecord>>>,
    job: &JobRecord,
    completed: usize,
    total_units: usize,
    cancel: &CancelToken,
    ui_tx: Option<&mpsc::Sender<UiEvent>>,
) {
    // `job` was already claimed (moved to Probing) by `claim_queued`.
    status(
        ui_tx,
        format!(
            "Processing {} of {}: {}",
            completed + 1,
            total_units,
            job.name
        ),
        completed as f32 / total_units as f32,
    );
    let _ = run_unit(jobs_store, &[job.id], cancel, ui_tx, |ctx| {
        process_job_in(job, ctx)
    });
}

pub(crate) fn run_retry(shared: &Shared, keys: &[JobKey], ui_tx: Option<&mpsc::Sender<UiEvent>>) {
    // Recorded batch ids were set by `prepare_retry`; claim only this retry's attempts.
    let members = claim_queued(shared, keys, false, ui_tx);
    let Some(primary) = members.first().cloned() else {
        return;
    };
    let request = primary.request.clone();
    let member_ids: Vec<i32> = members.iter().map(|j| j.id).collect();

    // A merge/images-to-pdf retry runs exactly its recorded files or not at all.
    if request.tool().spec().batch && member_ids.len() != keys.len() {
        let err = RefractError::new(
            ErrorCode::InvalidOption,
            "Some files of this batch were canceled or removed before it could run.",
        );
        // The claimed members are already Probing, so this ends them Rejected (a legal move).
        let mut store = shared.jobs.lock().unwrap();
        apply_result_to_jobs(&mut store, &member_ids, &Err(err));
        if let Some(tx) = ui_tx {
            push_ui_event(tx, UiEvent::JobsUpdated(store.clone()));
        }
        return;
    }

    run_registered(shared, &member_ids, |cancel| {
        status(ui_tx, format!("Retrying: {}", primary.name), 0.0);
        let _ = run_unit(
            &shared.jobs,
            &member_ids,
            cancel,
            ui_tx,
            |ctx| match request.tool() {
                ToolId::MergePdf => execute_batch_merge_pdf_in(&members, &request, ctx),
                ToolId::ImagesToPdf => execute_batch_images_to_pdf_in(&members, &request, ctx),
                _ => process_job_in(&primary, ctx),
            },
        );
    });
    status(ui_tx, "Ready", -1.0);
}

/// Test helper: prepare and run a retry in one step, as clicking Retry then the worker would.
#[cfg(test)]
pub(crate) fn execute_retry_in_store(jobs_store: &Arc<Mutex<Vec<JobRecord>>>, job_id: i32) {
    let shared = Shared::for_store(jobs_store);
    let prepared = {
        let mut store = jobs_store.lock().unwrap();
        crate::jobs::prepare_retry(&mut store, job_id)
            .map(|ids| crate::jobs::current_keys(&store, &ids))
    };
    if let Ok(keys) = prepared {
        execute_command(&shared, Command::Retry(keys), None);
    }
}

pub(crate) fn run_unlock(
    shared: &Shared,
    job_id: i32,
    for_member: i32,
    password: SecretPassword,
    ui_tx: Option<&mpsc::Sender<UiEvent>>,
) {
    // Discard a submission for a prompt that has moved on (its password belongs to another file).
    let current = awaiting_member(&shared.jobs.lock().unwrap(), job_id);
    if current != for_member {
        drop(password);
        status(
            ui_tx,
            "That password was for an earlier prompt; enter the password for the file shown now.",
            -1.0,
        );
        return;
    }
    let claim = match try_claim_password_unlock(&shared.jobs, job_id, ui_tx) {
        Some(Ok(claim)) => claim,
        Some(Err(err)) => {
            let store = shared.jobs.lock().unwrap();
            prune_secrets(&store, &shared.secrets);
            status(ui_tx, err.to_string(), -1.0);
            return;
        }
        None => return,
    };
    let ids = claim.ids();
    status(ui_tx, "Unlocking PDF…", 0.0);
    // The claim already moved the jobs to Probing; a cancel in that moment is kept by
    // `ActiveRun` and applied as soon as the unit registers here.
    run_registered(shared, &ids, |cancel| {
        // Uses the job's original immutable `JobRequest` (and recorded batch members for
        // `merge-pdf`) — never recaptures UI options.
        let _ = complete_password_unlock_claim(
            &shared.jobs,
            &shared.secrets,
            claim,
            password,
            cancel,
            ui_tx,
        );
    });
    status(ui_tx, "Ready", -1.0);
}

/// Cancel a job. Waiting and password-waiting jobs (with their recorded batch) end `Canceled` at
/// once; a running job's unit is stopped through its cancel token and ends `Canceled`, leaving no
/// output. Passwords of canceled jobs are dropped.
pub(crate) fn cancel_job(shared: &Shared, job_id: i32, ui_tx: Option<&mpsc::Sender<UiEvent>>) {
    let mut store = shared.jobs.lock().unwrap();
    let Some(job) = store.iter().find(|j| j.id == job_id).cloned() else {
        return;
    };
    if !runner::can_cancel(job.status) {
        return;
    }
    match job.status {
        JobState::Queued | JobState::NeedsPassword => {
            let recorded = &job.last_batch_member_ids;
            let in_same_batch = |j: &JobRecord| {
                j.id == job_id
                    || (job.request.tool().spec().batch
                        && !recorded.is_empty()
                        && j.last_batch_member_ids == *recorded
                        && matches!(j.status, JobState::Queued | JobState::NeedsPassword))
            };
            for j in store.iter_mut().filter(|j| in_same_batch(j)) {
                set_state(j, JobState::Canceled);
                j.error = "Canceled.".into();
                j.awaiting_password = false;
                j.progress = -1.0;
            }
            prune_secrets(&store, &shared.secrets);
        }
        _ => shared.active.lock().unwrap().cancel(job_id),
    }
    if let Some(tx) = ui_tx {
        push_ui_event(tx, UiEvent::JobsUpdated(store.clone()));
    }
}

/// Stop the running unit and cancel every waiting job. Password-waiting jobs are left alone.
pub(crate) fn cancel_all(shared: &Shared, ui_tx: Option<&mpsc::Sender<UiEvent>>) {
    let mut store = shared.jobs.lock().unwrap();
    for j in store.iter_mut().filter(|j| j.status == JobState::Queued) {
        set_state(j, JobState::Canceled);
        j.error = "Canceled.".into();
        j.progress = -1.0;
    }
    // Active jobs go through ActiveRun like a row Cancel: this also reaches a unit that was
    // claimed (Probing) but has not registered its token yet.
    let mut active = shared.active.lock().unwrap();
    active.cancel_current();
    for j in store.iter().filter(|j| j.status.is_active()) {
        active.cancel(j.id);
    }
    drop(active);
    if let Some(tx) = ui_tx {
        push_ui_event(tx, UiEvent::JobsUpdated(store.clone()));
    }
}

/// Remove a job unless it is running. Returns false (and changes nothing) for a running job.
pub(crate) fn remove_job_guarded(shared: &Shared, job_id: i32) -> bool {
    let mut store = shared.jobs.lock().unwrap();
    let running = store
        .iter()
        .any(|j| j.id == job_id && !runner::can_remove_or_move(j.status))
        || shared.active.lock().unwrap().is_running(job_id);
    if running {
        return false;
    }
    store.retain(|j| j.id != job_id);
    prune_secrets(&store, &shared.secrets);
    true
}

/// Move a job unless the worker is running a command: a running Process all keeps the order it
/// planned, so a reorder then would show one order and produce another.
pub(crate) fn move_job_if_idle(shared: &Shared, job_id: i32, up: bool) -> bool {
    let mut store = shared.jobs.lock().unwrap();
    if shared.active.lock().unwrap().is_busy() {
        return false;
    }
    move_job_guarded(&mut store, job_id, up)
}
