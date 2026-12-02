//! UI state and event wiring between the Slint window and the job worker.

use crate::pipeline::runner;
use crate::pipeline::{DesktopToolOptions, JobRequest, TrimEnd, UiOptionInput};
use refract_core::error::RefractError;
use refract_core::job::JobState;
use refract_core::tools::ToolId;
use refract_engine::pdf::SecretPassword;
use slint::{ComponentHandle, Model, SharedString, VecModel};
use std::path::Path;
use std::rc::Rc;
use std::sync::{mpsc, Arc, Mutex};

use crate::jobs::worker::{
    cancel_all, cancel_job, clear_jobs_guarded, move_job_if_idle, remove_job_guarded, Command,
    Shared,
};
use crate::jobs::{awaiting_member, current_keys, enqueue_files, prepare_retry, JobRecord};
use crate::settings::{load_settings, save_settings};
use crate::{slint_generatedMainWindow, MainWindow};

pub(crate) fn format_size(bytes: u64) -> String {
    if bytes == 0 {
        return "0 KB".to_string();
    }
    if bytes < 1024 * 1024 {
        format!("{} KB", (bytes as f64 / 1024.0).max(1.0).round() as u64)
    } else {
        format!("{:.1} MB", bytes as f64 / (1024.0 * 1024.0))
    }
}

pub(crate) fn set_combo_model(window: &MainWindow, items: &[&str], selected: &str) {
    let model = Rc::new(VecModel::from(
        items
            .iter()
            .map(|s| SharedString::from(*s))
            .collect::<Vec<_>>(),
    ));
    window.set_opt_combo_1_model(model.into());
    window.set_opt_combo_1(selected.into());
}

pub(crate) fn apply_tool_selection(
    window: &MainWindow,
    tool_specs: &[slint_generatedMainWindow::ToolSpec],
    tool_id_str: &str,
) {
    let spec = tool_specs
        .iter()
        .find(|s| s.id == tool_id_str)
        .or_else(|| tool_specs.first());

    let Some(spec) = spec else {
        return;
    };

    window.set_selected_tool_id(spec.id.clone());
    window.set_current_tool_title(spec.title.clone());
    window.set_current_tool_tagline(spec.tagline.clone());
    window.set_current_tool_description(spec.description.clone());
    window.set_current_tool_domain(spec.domain.clone());
    window.set_current_tool_extensions(spec.extensions.clone());
    window.set_current_tool_extensions_joined(
        spec.extensions
            .iter()
            .map(|s| s.to_string())
            .collect::<Vec<String>>()
            .join(", ")
            .into(),
    );
    window.set_current_tool_batch(spec.batch);

    // Populate defaults and dropdown models from the canonical manifest
    if let Some(tool_id) = ToolId::from_id_str(spec.id.as_str()) {
        if let Ok(defaults) = DesktopToolOptions::default_for(tool_id) {
            match defaults {
                DesktopToolOptions::ConvertImage { target, quality } => {
                    set_combo_model(window, &["jpg", "png", "webp"], target.primary_extension());
                    window.set_opt_int_1(i32::from(quality));
                }
                DesktopToolOptions::CompressImage { target_kb } => {
                    window.set_opt_int_1(target_kb as i32);
                }
                DesktopToolOptions::ResizeImage { width, height, .. } => {
                    window.set_opt_int_1(width.round() as i32);
                    window.set_opt_int_2(height.round() as i32);
                }
                DesktopToolOptions::ImagesToPdf { dpi, quality } => {
                    window.set_opt_int_1(i32::from(quality));
                    window.set_opt_int_2(dpi.round() as i32);
                    window.set_opt_float_1(dpi as f32);
                }
                DesktopToolOptions::PdfToImages { target, dpi } => {
                    set_combo_model(window, &["png", "jpg"], target.primary_extension());
                    window.set_opt_int_1(dpi as i32);
                    window.set_opt_float_1(dpi as f32);
                }
                DesktopToolOptions::SplitPdf { ranges } => {
                    window.set_opt_string_1(ranges.into());
                }
                DesktopToolOptions::ReorderPdf { order } => {
                    window.set_opt_string_1(order.into());
                }
                DesktopToolOptions::ConvertAudio {
                    target,
                    bitrate_kbps,
                } => {
                    set_combo_model(
                        window,
                        &["mp3", "wav", "m4a", "ogg"],
                        target.primary_extension(),
                    );
                    if let Some(br) = bitrate_kbps {
                        window.set_opt_combo_2(br.to_string().into());
                    }
                }
                DesktopToolOptions::TrimAudio {
                    start_secs, end, ..
                } => {
                    let fmt_num = |v: f64| {
                        if v.fract() == 0.0 {
                            format!("{}", v as u64)
                        } else {
                            format!("{}", v)
                        }
                    };
                    window.set_opt_string_1(fmt_num(start_secs).into());
                    let end_str = match end {
                        TrimEnd::EndOfFile => "0".to_string(),
                        TrimEnd::AtSeconds(secs) => fmt_num(secs),
                    };
                    window.set_opt_string_2(end_str.into());
                }
                DesktopToolOptions::MergePdf | DesktopToolOptions::CompressPdf => {}
            }
        }
    }
}

#[allow(dead_code)]
pub(crate) enum UiEvent {
    JobsUpdated(Vec<JobRecord>),
    StatusUpdate(String, f32),
    PasswordNeeded(i32, String),
    EngineAvailability(bool, bool),
}

pub(crate) fn job_record_to_entry(job: &JobRecord) -> slint_generatedMainWindow::JobEntry {
    slint_generatedMainWindow::JobEntry {
        id: job.id,
        name: job.name.clone().into(),
        size_text: format_size(job.size_bytes).into(),
        tool_label: job.tool_label.clone().into(),
        status: job.status.label().into(),
        error: job.error.clone().into(),
        output_path: job.output_path.to_string_lossy().to_string().into(),
        progress: job.progress,
        tone: state_tone(job.status).into(),
        can_retry: runner::can_retry(job.status),
        can_cancel: runner::can_cancel(job.status),
        can_unlock: job.status == JobState::NeedsPassword,
        can_remove: runner::can_remove_or_move(job.status),
        can_open: job.status == JobState::Saved && !job.output_path.as_os_str().is_empty(),
    }
}

/// Colour group for a job's status badge.
pub(crate) fn state_tone(state: JobState) -> &'static str {
    match state {
        JobState::Saved => "success",
        JobState::Failed | JobState::Rejected => "error",
        JobState::NeedsPassword => "warning",
        JobState::Probing | JobState::Running | JobState::Verifying => "active",
        JobState::Queued => "idle",
        JobState::Canceled => "muted",
    }
}

pub(crate) fn handle_ui_event(ui: &MainWindow, event: UiEvent) {
    match event {
        UiEvent::JobsUpdated(jobs) => {
            let entries: Vec<slint_generatedMainWindow::JobEntry> =
                jobs.iter().map(job_record_to_entry).collect();
            ui.set_jobs(Rc::new(VecModel::from(entries)).into());
            ui.set_jobs_count_str(jobs.len().to_string().into());
        }
        UiEvent::StatusUpdate(text, progress) => {
            ui.set_status_text(text.into());
            ui.set_overall_progress(progress);
        }
        UiEvent::PasswordNeeded(job_id, prompt) => {
            ui.set_password_job_id(job_id);
            ui.set_password_prompt(prompt.into());
            ui.set_show_password_dialog(true);
        }
        UiEvent::EngineAvailability(ffmpeg, pdf_renderer) => {
            ui.set_ffmpeg_available(ffmpeg);
            ui.set_pdf_renderer_available(pdf_renderer);
        }
    }
}

pub(crate) fn push_ui_event(tx: &mpsc::Sender<UiEvent>, event: UiEvent) {
    tx.send(event).ok();
}

/// Capture and validate an immutable [`JobRequest`] from current UI controls at enqueue time.
pub(crate) fn capture_job_request(window: &MainWindow) -> Result<JobRequest, RefractError> {
    let tool_id = window.get_selected_tool_id().to_string();
    let string_1 = window.get_opt_string_1().to_string();
    let string_2 = window.get_opt_string_2().to_string();
    let combo_1 = window.get_opt_combo_1().to_string();
    let combo_2 = window.get_opt_combo_2().to_string();
    let output_folder = window.get_output_folder().to_string();

    let raw = UiOptionInput {
        string_1: &string_1,
        string_2: &string_2,
        int_1: window.get_opt_int_1(),
        int_2: window.get_opt_int_2(),
        combo_1: &combo_1,
        combo_2: &combo_2,
        resize_unit: None,
        resize_dpi: None,
        resize_target: None,
        trim_bitrate: None,
    };

    JobRequest::from_ui(
        &tool_id,
        &raw,
        window.get_output_next_to_source(),
        &output_folder,
    )
}

pub(crate) fn setup_pick_files(
    window: &MainWindow,
    jobs_store: &Arc<Mutex<Vec<JobRecord>>>,
    next_id: &Arc<Mutex<i32>>,
    ui_tx: &mpsc::Sender<UiEvent>,
) {
    let window_weak = window.as_weak();
    let jobs_store = Arc::clone(jobs_store);
    let next_id = Arc::clone(next_id);
    let ui_tx = ui_tx.clone();

    window.on_pick_files(move || {
        let Some(window) = window_weak.upgrade() else {
            return;
        };

        let request = match capture_job_request(&window) {
            Ok(req) => req,
            Err(err) => {
                push_ui_event(&ui_tx, UiEvent::StatusUpdate(err.to_string(), -1.0));
                return;
            }
        };

        let tool_id = request.tool().id_str();
        let spec_opt = window.get_tool_specs().iter().find(|s| s.id == tool_id);
        let extensions: Vec<String> = spec_opt
            .as_ref()
            .map(|s| s.extensions.iter().map(|e| e.to_string()).collect())
            .unwrap_or_default();

        let mut dialog = rfd::FileDialog::new();
        if !extensions.is_empty() {
            dialog = dialog.add_filter("Supported files", &extensions);
        }
        dialog = dialog.add_filter("All files", &["*"]);

        if let Some(files) = dialog.pick_files() {
            let mut store = jobs_store.lock().unwrap();
            let mut id_lock = next_id.lock().unwrap();
            enqueue_files(&mut store, &mut id_lock, files, &request);
            push_ui_event(&ui_tx, UiEvent::JobsUpdated(store.clone()));
            push_ui_event(&ui_tx, UiEvent::StatusUpdate("Ready".into(), -1.0));
        }
    });
}

pub(crate) fn setup_pick_output_folder(window: &MainWindow, ui_tx: &mpsc::Sender<UiEvent>) {
    let window_weak = window.as_weak();
    let ui_tx = ui_tx.clone();
    window.on_pick_output_folder(move || {
        let Some(window) = window_weak.upgrade() else {
            return;
        };
        if let Some(folder) = rfd::FileDialog::new().pick_folder() {
            let folder_str = folder.to_string_lossy().to_string();
            window.set_output_folder(folder_str.clone().into());
            window.set_output_next_to_source(false);
            let mut settings = load_settings();
            settings.output_folder = folder_str;
            settings.output_next_to_source = false;
            save_settings(&settings);
            push_ui_event(
                &ui_tx,
                UiEvent::StatusUpdate(format!("Output folder: {}", folder.display()), -1.0),
            );
        }
    });
}

pub(crate) fn setup_clear_jobs(
    window: &MainWindow,
    shared: &Shared,
    ui_tx: &mpsc::Sender<UiEvent>,
) {
    let shared = shared.clone();
    let ui_tx = ui_tx.clone();
    window.on_clear_jobs(move || {
        let kept = clear_jobs_guarded(&shared);
        push_ui_event(
            &ui_tx,
            UiEvent::JobsUpdated(shared.jobs.lock().unwrap().clone()),
        );
        let text = if kept == 0 {
            "Ready".to_string()
        } else {
            format!("Kept {kept} running job(s); cancel them to remove them.")
        };
        push_ui_event(&ui_tx, UiEvent::StatusUpdate(text, -1.0));
    });
}

pub(crate) fn setup_open_output_folder(window: &MainWindow) {
    window.on_open_output_folder(move |path_str| {
        let p = Path::new(path_str.as_str());
        let to_open = if p.is_file() {
            p.parent().unwrap_or(p)
        } else {
            p
        };
        let _ = open::that_detached(to_open);
    });
}

pub(crate) fn setup_toggle_theme(window: &MainWindow) {
    let window_weak = window.as_weak();

    window.on_toggle_theme(move || {
        let Some(window) = window_weak.upgrade() else {
            return;
        };
        let new_mode = !window.get_is_dark_mode();
        window.set_is_dark_mode(new_mode);
        let mut settings = load_settings();
        settings.is_dark_mode = new_mode;
        save_settings(&settings);
    });
}

pub(crate) fn setup_tool_changed(
    window: &MainWindow,
    tool_specs: &[slint_generatedMainWindow::ToolSpec],
) {
    let window_weak = window.as_weak();
    let tool_specs = tool_specs.to_vec();

    window.on_tool_changed(move |tool_id: SharedString| {
        let Some(window) = window_weak.upgrade() else {
            return;
        };
        let tool_id_str = tool_id.to_string();
        apply_tool_selection(&window, &tool_specs, &tool_id_str);

        let mut settings = load_settings();
        settings.last_tool_id = tool_id_str;
        save_settings(&settings);
    });
}

pub(crate) fn setup_run_controls(
    window: &MainWindow,
    shared: &Shared,
    worker: &mpsc::Sender<Command>,
    ui_tx: &mpsc::Sender<UiEvent>,
) {
    let tx = worker.clone();
    window.on_start_processing(move || {
        tx.send(Command::ProcessAll).ok();
    });

    let tx = worker.clone();
    let retry_shared = shared.clone();
    let retry_ui = ui_tx.clone();
    window.on_retry_job(move |job_id| {
        let mut store = retry_shared.jobs.lock().unwrap();
        match prepare_retry(&mut store, job_id) {
            Ok(ids) => {
                push_ui_event(&retry_ui, UiEvent::JobsUpdated(store.clone()));
                tx.send(Command::Retry(current_keys(&store, &ids))).ok();
            }
            Err(err) => {
                push_ui_event(&retry_ui, UiEvent::JobsUpdated(store.clone()));
                push_ui_event(&retry_ui, UiEvent::StatusUpdate(err.to_string(), -1.0));
            }
        }
    });

    let cancel_shared = shared.clone();
    let cancel_ui = ui_tx.clone();
    window.on_cancel_job(move |job_id| cancel_job(&cancel_shared, job_id, Some(&cancel_ui)));

    let cancel_all_shared = shared.clone();
    let cancel_all_ui = ui_tx.clone();
    window.on_cancel_all(move || cancel_all(&cancel_all_shared, Some(&cancel_all_ui)));
}

pub(crate) fn setup_password_handlers(
    window: &MainWindow,
    shared: &Shared,
    worker: &mpsc::Sender<Command>,
) {
    let window_weak_show = window.as_weak();
    window.on_show_password_dialog_cb(move |job_id, prompt| {
        if let Some(window) = window_weak_show.upgrade() {
            window.set_password_job_id(job_id);
            window.set_password_prompt(prompt);
            window.set_password_input("".into());
            window.set_show_password_dialog(true);
        }
    });

    let tx = worker.clone();
    let unlock_shared = shared.clone();
    window.on_password_entered(move |job_id, password| {
        // Copy out of the UI string at once; from here on it is only a zeroed-on-drop secret.
        // The UI toolkit's own copy of the typed text is outside Refract's control.
        let password_secret = SecretPassword::new(password.as_str());
        drop(password);
        let for_member = awaiting_member(&unlock_shared.jobs.lock().unwrap(), job_id);
        tx.send(Command::Unlock {
            job_id,
            for_member,
            password: password_secret,
        })
        .ok();
    });
}

pub(crate) fn setup_remove_job(
    window: &MainWindow,
    shared: &Shared,
    ui_tx: &mpsc::Sender<UiEvent>,
) {
    let shared = shared.clone();
    let ui_tx = ui_tx.clone();
    window.on_remove_job(move |job_id| {
        if !remove_job_guarded(&shared, job_id) {
            push_ui_event(
                &ui_tx,
                UiEvent::StatusUpdate("Cancel this job before removing it.".into(), -1.0),
            );
            return;
        }
        push_ui_event(
            &ui_tx,
            UiEvent::JobsUpdated(shared.jobs.lock().unwrap().clone()),
        );
    });
}

pub(crate) fn setup_move_job(window: &MainWindow, shared: &Shared, ui_tx: &mpsc::Sender<UiEvent>) {
    for up in [true, false] {
        let shared = shared.clone();
        let ui_tx = ui_tx.clone();
        let handler = move |job_id: i32| {
            if !move_job_if_idle(&shared, job_id, up) {
                push_ui_event(
                    &ui_tx,
                    UiEvent::StatusUpdate(
                        "Reorder the queue after processing finishes.".into(),
                        -1.0,
                    ),
                );
            }
            push_ui_event(
                &ui_tx,
                UiEvent::JobsUpdated(shared.jobs.lock().unwrap().clone()),
            );
        };
        if up {
            window.on_move_job_up(handler);
        } else {
            window.on_move_job_down(handler);
        }
    }
}
