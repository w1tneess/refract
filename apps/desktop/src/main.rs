slint::include_modules!();

mod app;
mod jobs;
mod pipeline;
mod settings;
mod tools;

#[cfg(test)]
mod tests;

use crate::pipeline::runner::ActiveRun;
use crate::pipeline::secrets::JobSecretStore;
use refract_engine::{audio, render};
use slint::{ComponentHandle, SharedString, VecModel};
use std::rc::Rc;
use std::sync::{mpsc, Arc, Mutex};

use crate::app::{
    apply_tool_selection, handle_ui_event, setup_clear_jobs, setup_move_job,
    setup_open_output_folder, setup_password_handlers, setup_pick_files, setup_pick_output_folder,
    setup_remove_job, setup_run_controls, setup_toggle_theme, setup_tool_changed, UiEvent,
};
use crate::jobs::worker::{spawn_worker, Shared};
use crate::jobs::JobRecord;
use crate::settings::load_settings;

fn main() -> Result<(), slint::PlatformError> {
    let settings = load_settings();

    let main_window = MainWindow::new()?;

    // Initialize tool specs from Rust
    let tool_specs: Vec<_> = refract_core::tools::ToolId::ALL
        .iter()
        .map(|t| {
            let spec = t.spec();
            let input_formats_model = Rc::new(VecModel::from(
                spec.input_formats
                    .iter()
                    .map(|s| (*s).into())
                    .collect::<Vec<SharedString>>(),
            ));
            let extensions_model = Rc::new(VecModel::from(
                spec.extensions
                    .iter()
                    .map(|s| (*s).into())
                    .collect::<Vec<SharedString>>(),
            ));
            slint_generatedMainWindow::ToolSpec {
                id: spec.id.id_str().to_string().into(),
                title: spec.title.to_string().into(),
                tagline: spec.tagline.to_string().into(),
                description: spec.description.to_string().into(),
                domain: spec.domain.to_string().into(),
                input_formats: input_formats_model.into(),
                output_capability: spec.output_capability.into(),
                engine: spec.engine as i32,
                batch: spec.batch,
                min_files: spec.min_files as i32,
                max_files: spec.max_files.unwrap_or(0) as i32,
                extensions: extensions_model.into(),
            }
        })
        .collect();

    // Group tools by domain
    let mut groups = Vec::new();
    for kind in [
        refract_core::format::Kind::Image,
        refract_core::format::Kind::Pdf,
        refract_core::format::Kind::Audio,
    ] {
        let kind_str: SharedString = kind.to_string().into();
        let group_tools: Vec<_> = tool_specs
            .iter()
            .filter(|t| t.domain == kind_str)
            .cloned()
            .collect();
        if !group_tools.is_empty() {
            groups.push(slint_generatedMainWindow::ToolGroup {
                domain_label: kind_str,
                tools: Rc::new(VecModel::from(group_tools)).into(),
            });
        }
    }

    main_window.set_tool_specs(Rc::new(VecModel::from(tool_specs.clone())).into());
    main_window.set_tool_groups(Rc::new(VecModel::from(groups)).into());

    // Apply saved settings
    main_window.set_is_dark_mode(settings.is_dark_mode);
    main_window.set_output_folder(settings.output_folder.clone().into());
    main_window.set_output_next_to_source(settings.output_next_to_source);

    let initial_tool = if !settings.last_tool_id.is_empty() {
        settings.last_tool_id.clone()
    } else {
        tool_specs
            .first()
            .map(|t| t.id.to_string())
            .unwrap_or_default()
    };
    apply_tool_selection(&main_window, &tool_specs, &initial_tool);

    // Engine availability
    // Audio tools need both ffmpeg and ffprobe.
    main_window.set_ffmpeg_available(audio::is_audio_toolchain_available());
    main_window.set_pdf_renderer_available(render::has_renderer());

    // Shared state
    let jobs_store: Arc<Mutex<Vec<JobRecord>>> = Arc::new(Mutex::new(Vec::new()));
    // Passwords for locked PDFs live here, never in `JobRecord` (which is cloned into UI updates).
    let secret_store = Arc::new(Mutex::new(JobSecretStore::new()));
    let next_id = Arc::new(Mutex::new(1i32));
    let (ui_tx, ui_rx) = mpsc::channel::<UiEvent>();
    let shared = Shared {
        jobs: Arc::clone(&jobs_store),
        secrets: Arc::clone(&secret_store),
        active: Arc::new(Mutex::new(ActiveRun::default())),
    };

    // UI event loop to handle progress updates from worker thread
    let ui_weak = main_window.as_weak();
    slint::invoke_from_event_loop({
        let ui_weak = ui_weak.clone();
        move || {
            let ui_weak = ui_weak.clone();
            std::thread::spawn(move || {
                while let Ok(event) = ui_rx.recv() {
                    let _ = slint::invoke_from_event_loop({
                        let ui_weak = ui_weak.clone();
                        move || {
                            if let Some(ui) = ui_weak.upgrade() {
                                handle_ui_event(&ui, event);
                            }
                        }
                    });
                }
            });
        }
    })
    .map_err(|e| slint::PlatformError::from(e.to_string()))?;

    // Callbacks
    setup_pick_files(&main_window, &jobs_store, &next_id, &ui_tx);
    setup_pick_output_folder(&main_window, &ui_tx);
    // One worker runs every job command (Process all, retry, unlock) in order.
    let worker = spawn_worker(shared.clone(), main_window.as_weak(), ui_tx.clone());
    setup_clear_jobs(&main_window, &shared, &ui_tx);
    setup_open_output_folder(&main_window);
    setup_run_controls(&main_window, &shared, &worker, &ui_tx);
    setup_remove_job(&main_window, &shared, &ui_tx);
    setup_move_job(&main_window, &shared, &ui_tx);
    setup_toggle_theme(&main_window);
    setup_tool_changed(&main_window, &tool_specs);
    setup_password_handlers(&main_window, &shared, &worker);

    main_window.run()
}
