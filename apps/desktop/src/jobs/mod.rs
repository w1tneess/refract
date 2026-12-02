//! Job records, the checked 9-state transitions, and the queue operations on them.

pub(crate) mod worker;

use crate::pipeline::runner::{self};
use crate::pipeline::secrets::JobSecretStore;
use crate::pipeline::{select_batch_retry_indices, JobRequest};
use refract_core::error::{ErrorCode, RefractError};
use refract_core::job::JobState;
use refract_engine::pdf;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

#[derive(Clone, Debug)]
pub(crate) struct JobRecord {
    pub(crate) id: i32,
    pub(crate) input_path: PathBuf,
    pub(crate) name: String,
    pub(crate) size_bytes: u64,
    pub(crate) tool_label: String,
    pub(crate) request: JobRequest,
    /// Ids of the batch this job last ran in (merge/images-to-pdf), shared by every member.
    pub(crate) last_batch_member_ids: Arc<[i32]>,
    /// Bumped by every retry: a run planned for an earlier attempt must not claim this one.
    pub(crate) attempt: u32,
    /// This job's own file is the one a merge batch (or single job) is waiting on a password for.
    pub(crate) awaiting_password: bool,
    /// The canonical 9-state job state; change it only through `set_state` / `start_new_attempt`.
    pub(crate) status: JobState,
    pub(crate) error: String,
    pub(crate) output_path: PathBuf,
    pub(crate) progress: f32,
}

/// Move `job` to `next`, enforcing `JobState::can_transition` (the 9-state table shared with Web).
/// An illegal move is a bug: it panics in debug and test builds, and is ignored in release builds.
pub(crate) fn set_state(job: &mut JobRecord, next: JobState) -> bool {
    let legal = job.status.can_transition(next);
    debug_assert!(
        legal,
        "illegal job state transition {:?} -> {:?} (job {})",
        job.status, next, job.id
    );
    if legal {
        job.status = next;
    }
    legal
}

/// Start a fresh attempt (retry or re-run): terminal states have no outgoing transitions, so a new
/// attempt begins again at `Queued` with the same immutable request, like Web's retry.
pub(crate) fn start_new_attempt(job: &mut JobRecord) {
    debug_assert!(
        matches!(job.status, JobState::Failed | JobState::Canceled),
        "only Failed or Canceled jobs start a new attempt (job {} is {:?})",
        job.id,
        job.status
    );
    job.status = JobState::Queued;
    job.attempt = job.attempt.wrapping_add(1);
    job.error.clear();
    job.output_path = PathBuf::new();
    job.awaiting_password = false;
    job.progress = 0.0;
}

/// Final state of a run from the furthest stage it reached and its result, per the state table:
/// errors found while checking inputs reject the job; errors after work began fail it.
pub(crate) fn final_state(reached: JobState, result: &Result<PathBuf, RefractError>) -> JobState {
    match result {
        Ok(_) => JobState::Saved,
        Err(e) if e.code.is_cancellation() => JobState::Canceled,
        Err(e) if reached == JobState::Probing && e.code.is_password_error() => {
            JobState::NeedsPassword
        }
        Err(_) if reached == JobState::Probing => JobState::Rejected,
        Err(_) => JobState::Failed,
    }
}

pub(crate) fn enqueue_files(
    store: &mut Vec<JobRecord>,
    next_id: &mut i32,
    files: Vec<PathBuf>,
    request: &JobRequest,
) {
    let tool_label = request.tool().label().to_string();
    for path in files {
        let name = path
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_else(|| "Unknown".to_string());
        let size_bytes = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
        let id = *next_id;
        *next_id += 1;

        store.push(JobRecord {
            id,
            input_path: path,
            name,
            size_bytes,
            tool_label: tool_label.clone(),
            request: request.clone(),
            last_batch_member_ids: Arc::from([]),
            attempt: 0,
            awaiting_password: false,
            status: JobState::Queued,
            error: String::new(),
            output_path: PathBuf::new(),
            progress: -1.0,
        });
    }
}

/// The recorded batch of `target_id` can't run (a member is missing, moved on or incompatible).
/// Waiting members are rejected through the legal path (`Probing -> Rejected`); members that
/// already ended keep their state and just show the reason.
pub(crate) fn reject_recorded_batch(
    store: &mut [JobRecord],
    target_id: i32,
    recorded_ids: &[i32],
    err: &RefractError,
) {
    for j in store.iter_mut() {
        let belongs_to_same_recorded_batch = !recorded_ids.is_empty()
            && recorded_ids.contains(&j.id)
            && *j.last_batch_member_ids == *recorded_ids;
        if j.id != target_id && !belongs_to_same_recorded_batch {
            continue;
        }
        if matches!(j.status, JobState::Queued | JobState::NeedsPassword) {
            set_state(j, JobState::Probing);
            set_state(j, JobState::Rejected);
        }
        if !j.status.is_active() && j.status != JobState::Saved {
            j.error = err.to_string();
            j.awaiting_password = false;
            j.progress = -1.0;
        }
    }
}

/// Mark `ids` as starting a run: `Queued`/`NeedsPassword` -> `Probing`.
pub(crate) fn begin_probing(store: &mut [JobRecord], ids: &[i32]) {
    let can_start = |j: &JobRecord| matches!(j.status, JobState::Queued | JobState::NeedsPassword);
    for j in store
        .iter_mut()
        .filter(|j| ids.contains(&j.id) && can_start(j))
    {
        set_state(j, JobState::Probing);
        j.progress = 0.0;
        j.error.clear();
    }
}

/// A job's id and the attempt a run was planned for.
pub(crate) type JobKey = (i32, u32);

pub(crate) fn job_key(job: &JobRecord) -> JobKey {
    (job.id, job.attempt)
}

/// Keys for `ids` as they are now (used when a retry is prepared).
pub(crate) fn current_keys(store: &[JobRecord], ids: &[i32]) -> Vec<JobKey> {
    ids.iter()
        .filter_map(|id| store.iter().find(|j| j.id == *id).map(job_key))
        .collect()
}

/// Prepare a retry on the UI thread: the job (and, for merge/images-to-pdf, its recorded batch)
/// starts a fresh `Queued` attempt with its original immutable request. Only `Failed` and
/// `Canceled` jobs can be retried (`can_retry`); returns the ids for `Command::Retry`.
pub(crate) fn prepare_retry(
    store: &mut [JobRecord],
    job_id: i32,
) -> Result<Vec<i32>, RefractError> {
    let target = store
        .iter()
        .find(|j| j.id == job_id)
        .cloned()
        .ok_or_else(|| RefractError::new(ErrorCode::InvalidOption, "That job no longer exists."))?;
    if !runner::can_retry(target.status) {
        return Err(RefractError::new(
            ErrorCode::InvalidOption,
            format!(
                "'{}' can't be retried ({}).",
                target.name,
                target.status.label()
            ),
        ));
    }
    let recorded_ids: Vec<i32> = target.last_batch_member_ids.to_vec();
    // Without a recorded batch, only peers that also have none may join; files that ran in
    // another batch keep their own recorded membership.
    let no_history = recorded_ids.is_empty();
    let indices = match select_batch_retry_indices(
        store,
        job_id,
        &recorded_ids,
        |j| j.id,
        |j| &j.request,
        |j| runner::can_retry(j.status) && (!no_history || j.last_batch_member_ids.is_empty()),
    ) {
        Ok(indices) => indices,
        Err(err) => {
            reject_recorded_batch(store, job_id, &recorded_ids, &err);
            return Err(err);
        }
    };
    let ids: Vec<i32> = indices.iter().map(|&i| store[i].id).collect();
    let batch = target.request.tool().spec().batch;
    let shared_ids: Arc<[i32]> = ids.clone().into();
    for &i in &indices {
        start_new_attempt(&mut store[i]);
        if batch {
            store[i].last_batch_member_ids = Arc::clone(&shared_ids);
        }
    }
    Ok(ids)
}

/// The file a password prompt for `job_id` is currently asking about: for a merge batch, the
/// member marked `awaiting_password`; otherwise the job itself.
pub(crate) fn awaiting_member(store: &[JobRecord], job_id: i32) -> i32 {
    let Some(job) = store.iter().find(|j| j.id == job_id) else {
        return job_id;
    };
    if job.awaiting_password || job.last_batch_member_ids.is_empty() {
        return job_id;
    }
    store
        .iter()
        .find(|j| j.awaiting_password && j.last_batch_member_ids == job.last_batch_member_ids)
        .map_or(job_id, |j| j.id)
}

/// Record a run's result on the jobs it covered. The final state comes from the furthest stage
/// each job reached plus the result (`final_state`), through the checked `set_state`.
/// `ids` are in input order, so a password error's `input_index` names the member whose file is
/// locked: every member then waits for a password with the same prompt (naming that file), and
/// only that member is marked `awaiting_password`. This is the only place results are applied.
pub(crate) fn apply_result_to_jobs(
    store: &mut [JobRecord],
    ids: &[i32],
    result: &Result<PathBuf, RefractError>,
) {
    let locked_id = match result {
        Err(e) if e.code.is_password_error() => {
            let index = pdf::input_index_of(e).unwrap_or(0);
            ids.get(index).or(ids.first()).copied()
        }
        _ => None,
    };
    for j in store.iter_mut().filter(|j| ids.contains(&j.id)) {
        let next = final_state(j.status, result);
        set_state(j, next);
        j.awaiting_password = false;
        match result {
            Ok(path) => {
                j.output_path = path.clone();
                j.error.clear();
            }
            Err(e) if next == JobState::NeedsPassword => {
                j.error = e.message.clone();
                j.awaiting_password = Some(j.id) == locked_id;
            }
            Err(e) => j.error = e.to_string(),
        }
        j.progress = -1.0;
    }
}

/// The secret store's lifetime rule: keep a password only while its job still awaits one.
pub(crate) fn prune_secrets(store: &[JobRecord], secrets: &Mutex<JobSecretStore>) {
    secrets.lock().unwrap().retain_jobs(|id| {
        store
            .iter()
            .any(|j| j.id == id && j.status == JobState::NeedsPassword)
    });
}

/// Move a job one place up or down, unless it or its neighbour is running.
pub(crate) fn move_job_guarded(store: &mut [JobRecord], job_id: i32, up: bool) -> bool {
    let Some(idx) = store.iter().position(|j| j.id == job_id) else {
        return false;
    };
    let other = if up {
        idx.checked_sub(1)
    } else {
        Some(idx + 1).filter(|&o| o < store.len())
    };
    match other {
        Some(o)
            if runner::can_remove_or_move(store[idx].status)
                && runner::can_remove_or_move(store[o].status) =>
        {
            store.swap(idx, o);
            true
        }
        _ => false,
    }
}
