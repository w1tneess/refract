//! Desktop pipeline tests (moved verbatim from main.rs).

use crate::pipeline::runner::{ActiveRun, RunCtx};
use crate::pipeline::secrets::JobSecretStore;
use crate::pipeline::verify::Expect;
use crate::pipeline::{
    plan_execution_units, DesktopToolOptions, JobRequest, PlannedUnit, TrimEnd, UiOptionInput,
};
use refract_core::cancel::CancelToken;
use refract_core::error::{ErrorCode, RefractError};
use refract_core::format::Format;
use refract_core::job::JobState;
use refract_core::tools::ToolId;
use refract_engine::pdf::SecretPassword;
use refract_engine::{image, pdf};
use std::path::{Path, PathBuf};
use std::sync::{mpsc, Arc, Mutex};

use crate::app::*;
use crate::jobs::worker::*;
use crate::jobs::*;
use crate::pipeline::options::{parse_format_strict, OutputDestination};
use crate::tools::*;

fn fixture_path(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../fixtures")
        .join(name)
}

#[test]
fn test_format_size() {
    assert_eq!(format_size(0), "0 KB");
    assert_eq!(format_size(500), "1 KB");
    assert_eq!(format_size(1024), "1 KB");
    assert_eq!(format_size(1536), "2 KB");
    assert_eq!(format_size(1024 * 1024), "1.0 MB");
    assert_eq!(format_size(1536 * 1024), "1.5 MB");
}

#[test]
fn test_parse_format_strict() {
    assert_eq!(parse_format_strict("mp3").unwrap(), Format::Mp3);
    assert_eq!(parse_format_strict("wav").unwrap(), Format::Wav);
    assert_eq!(parse_format_strict("webp").unwrap(), Format::Webp);
    assert_eq!(parse_format_strict("png").unwrap(), Format::Png);
    assert_eq!(parse_format_strict("jpg").unwrap(), Format::Jpeg);
    assert_eq!(
        parse_format_strict("unknown").unwrap_err().code,
        ErrorCode::InvalidOption
    );
}

fn record_for(
    input_path: PathBuf,
    tool: ToolId,
    options: DesktopToolOptions,
    destination: OutputDestination,
) -> JobRecord {
    let name = input_path
        .file_name()
        .unwrap()
        .to_string_lossy()
        .into_owned();
    JobRecord {
        id: 1,
        input_path,
        name,
        size_bytes: 1000,
        tool_label: String::new(),
        request: JobRequest::new(tool, options, destination).unwrap(),
        last_batch_member_ids: Arc::from([]),
        attempt: 0,
        awaiting_password: false,
        status: JobState::Queued,
        error: String::new(),
        output_path: PathBuf::new(),
        progress: 0.0,
    }
}

#[test]
fn output_file_names_follow_manifest_templates() {
    let input = PathBuf::from("/home/user/photo.jpg");
    let cases = [
        (
            ToolId::ConvertImage,
            DesktopToolOptions::ConvertImage {
                target: Format::Png,
                quality: 90,
            },
            "png",
            "photo (converted).png",
        ),
        (
            ToolId::CompressImage,
            DesktopToolOptions::CompressImage { target_kb: 200 },
            "jpg",
            "photo_compressed.jpg",
        ),
        (
            ToolId::MergePdf,
            DesktopToolOptions::MergePdf,
            "pdf",
            "photo_merged.pdf",
        ),
    ];
    for (tool, options, ext, expected) in cases {
        let job = record_for(
            input.clone(),
            tool,
            options,
            OutputDestination::NextToSource,
        );
        assert_eq!(output_file_name(&job, ext), expected);
    }
}

#[test]
fn process_job_never_overwrites_existing_output() {
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("plain.png");
    std::fs::copy(fixture_path("plain.png"), &input).unwrap();
    let existing = dir.path().join("plain (converted).webp");
    std::fs::write(&existing, b"user file").unwrap();

    let job = record_for(
        input,
        ToolId::ConvertImage,
        DesktopToolOptions::ConvertImage {
            target: Format::Webp,
            quality: 80,
        },
        OutputDestination::NextToSource,
    );
    let out = process_job(&job).unwrap();
    assert_eq!(out, dir.path().join("plain (converted) (2).webp"));
    assert_eq!(std::fs::read(&existing).unwrap(), b"user file");
    assert_eq!(
        refract_core::detect(&std::fs::read(&out).unwrap()),
        Some(Format::Webp)
    );
    let leftover_temps = std::fs::read_dir(dir.path())
        .unwrap()
        .filter(|e| {
            e.as_ref()
                .unwrap()
                .file_name()
                .to_string_lossy()
                .starts_with(".refract-")
        })
        .count();
    assert_eq!(leftover_temps, 0);
}

#[test]
fn split_pdf_numbers_taken_part_names_and_keeps_existing_file() {
    let src = tempfile::tempdir().unwrap();
    let out_dir = tempfile::tempdir().unwrap();
    let input = src.path().join("plain.pdf");
    std::fs::copy(fixture_path("plain.pdf"), &input).unwrap();
    let existing = out_dir.path().join("plain-p1-2.pdf");
    std::fs::write(&existing, b"user file").unwrap();

    let job = record_for(
        input,
        ToolId::SplitPdf,
        DesktopToolOptions::SplitPdf {
            ranges: "1-2, 3".into(),
        },
        OutputDestination::Directory(out_dir.path().to_path_buf()),
    );
    process_job(&job).unwrap();
    assert_eq!(std::fs::read(&existing).unwrap(), b"user file");
    let renamed = std::fs::read(out_dir.path().join("plain-p1-2 (2).pdf")).unwrap();
    assert_eq!(pdf::probe_pdf(&renamed).unwrap().page_count, 2);
    assert!(out_dir.path().join("plain-p3.pdf").exists());
}

fn dir_names(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

fn pdf_job_in(dir: &Path) -> JobRecord {
    record_for(
        dir.join("doc.pdf"),
        ToolId::SplitPdf,
        DesktopToolOptions::SplitPdf {
            ranges: String::new(),
        },
        OutputDestination::Directory(dir.to_path_buf()),
    )
}

#[test]
fn job_rows_show_the_right_label_tone_and_buttons_for_every_state() {
    let dir = tempfile::tempdir().unwrap();
    let mut job = convert_job_in(dir.path(), 1);
    for &state in JobState::ALL {
        job.status = state;
        job.output_path = if state == JobState::Saved {
            PathBuf::from("out.webp")
        } else {
            PathBuf::new()
        };
        let row = job_record_to_entry(&job);
        assert_eq!(row.status.as_str(), state.label());
        assert_eq!(row.tone.as_str(), state_tone(state));
        assert_eq!(
            row.can_retry,
            matches!(state, JobState::Failed | JobState::Canceled),
            "{state:?}"
        );
        assert_eq!(row.can_unlock, state == JobState::NeedsPassword);
        assert_eq!(row.can_open, state == JobState::Saved);
        assert_eq!(row.can_remove, !state.is_active());
        // A running row offers Cancel, never Remove; finished rows never offer Cancel.
        if state.is_active() {
            assert!(row.can_cancel && !row.can_remove);
        }
        if state.is_terminal() {
            assert!(!row.can_cancel);
        }
    }
}

#[test]
fn final_state_follows_the_state_table() {
    let ok: Result<PathBuf, RefractError> = Ok(PathBuf::from("out.png"));
    let err = |code| -> Result<PathBuf, RefractError> { Err(RefractError::new(code, "x")) };
    assert_eq!(final_state(JobState::Verifying, &ok), JobState::Saved);
    for reached in [JobState::Probing, JobState::Running, JobState::Verifying] {
        assert_eq!(
            final_state(reached, &err(ErrorCode::Canceled)),
            JobState::Canceled
        );
    }
    assert_eq!(
        final_state(JobState::Probing, &err(ErrorCode::NeedsPassword)),
        JobState::NeedsPassword
    );
    assert_eq!(
        final_state(JobState::Probing, &err(ErrorCode::LimitExceeded)),
        JobState::Rejected
    );
    assert_eq!(
        final_state(JobState::Running, &err(ErrorCode::EngineFailed)),
        JobState::Failed
    );
    assert_eq!(
        final_state(JobState::Verifying, &err(ErrorCode::VerificationFailed)),
        JobState::Failed
    );
    // Every result is reachable through a legal transition from the stage it comes from.
    for (reached, result) in [
        (JobState::Verifying, ok.clone()),
        (JobState::Probing, err(ErrorCode::WrongPassword)),
        (JobState::Probing, err(ErrorCode::DamagedFile)),
        (JobState::Running, err(ErrorCode::Canceled)),
        (JobState::Running, err(ErrorCode::LimitExceeded)),
    ] {
        assert!(reached.can_transition(final_state(reached, &result)));
    }
}

#[test]
fn cancel_at_running_or_verifying_ends_canceled_with_no_output() {
    for cancel_at in [JobState::Running, JobState::Verifying] {
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("plain.png");
        std::fs::copy(fixture_path("plain.png"), &input).unwrap();
        let job = record_for(
            input,
            ToolId::ConvertImage,
            DesktopToolOptions::ConvertImage {
                target: Format::Webp,
                quality: 80,
            },
            OutputDestination::NextToSource,
        );
        let store = Arc::new(Mutex::new(vec![job.clone()]));
        begin_probing(&mut store.lock().unwrap(), &[job.id]);

        let cancel = CancelToken::new();
        let seen = std::cell::RefCell::new(Vec::new());
        let res = {
            let on_stage = |s: JobState| {
                seen.borrow_mut().push(s);
                // The user presses Cancel the moment the run reaches this stage.
                if s == cancel_at {
                    cancel.cancel();
                }
            };
            let ctx = RunCtx::new(&cancel, &on_stage);
            process_job_in(&job, &ctx)
        };
        assert_eq!(res.as_ref().unwrap_err().code, ErrorCode::Canceled);
        {
            let mut guard = store.lock().unwrap();
            // Apply as the runner does, from the stage the run reached.
            let reached = *seen.borrow().last().unwrap();
            set_state(&mut guard[0], JobState::Running);
            if reached == JobState::Verifying {
                set_state(&mut guard[0], JobState::Verifying);
            }
            apply_result_to_jobs(&mut guard, &[job.id], &res);
            assert_eq!(guard[0].status, JobState::Canceled);
        }
        assert_eq!(dir_names(dir.path()), vec!["plain.png"], "{:?}", cancel_at);
    }
}

#[test]
fn rejected_output_is_never_saved() {
    let dir = tempfile::tempdir().unwrap();
    let job = pdf_job_in(dir.path());
    let cancel = CancelToken::none();
    let err = save_single_output(
        &job,
        "pdf",
        b"%PDF-1.7 truncated",
        Expect::format(Format::Pdf),
        &RunCtx::new(&cancel, &|_| {}),
    )
    .unwrap_err();
    assert_eq!(err.code, ErrorCode::VerificationFailed);
    assert!(dir_names(dir.path()).is_empty());
}

#[test]
fn one_bad_output_in_a_set_saves_none_of_them() {
    let dir = tempfile::tempdir().unwrap();
    let job = pdf_job_in(dir.path());
    let good = std::fs::read(fixture_path("plain.pdf")).unwrap();
    let outputs = [
        ("a.pdf".to_string(), good.as_slice()),
        ("b.pdf".to_string(), b"not a pdf".as_slice()),
        ("c.pdf".to_string(), good.as_slice()),
    ];
    let err = save_checked_outputs(
        &job,
        &outputs,
        &[Expect::format(Format::Pdf); 3],
        &RunCtx::new(&CancelToken::none(), &|_| {}),
    )
    .unwrap_err();
    assert_eq!(err.code, ErrorCode::VerificationFailed);
    assert_eq!(
        err.details.as_deref(),
        Some("file 2 of 3: it is not a known file type")
    );
    assert!(dir_names(dir.path()).is_empty());
}

#[test]
fn rotated_photo_converts_and_resizes_with_upright_size() {
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("rotated.jpg");
    std::fs::copy(fixture_path("rotated.jpg"), &input).unwrap();

    let convert = record_for(
        input.clone(),
        ToolId::ConvertImage,
        DesktopToolOptions::ConvertImage {
            target: Format::Png,
            quality: 90,
        },
        OutputDestination::NextToSource,
    );
    let out = process_job(&convert).unwrap();
    assert_eq!(
        image::probe_dimensions(&std::fs::read(&out).unwrap()).unwrap(),
        (300, 400)
    );

    let resize = record_for(
        input,
        ToolId::ResizeImage,
        DesktopToolOptions::ResizeImage {
            unit: image::ResizeUnit::Px,
            width: 150.0,
            height: 0.0,
            dpi: 96.0,
            target_format: None,
            quality: 85,
        },
        OutputDestination::NextToSource,
    );
    let out = process_job(&resize).unwrap();
    let bytes = std::fs::read(&out).unwrap();
    assert_eq!(image::probe_dimensions(&bytes).unwrap(), (150, 200));
    assert!(!image::jpeg_has_exif(&bytes));
}

#[test]
#[ignore = "requires ffmpeg and ffprobe on PATH"]
fn live_audio_outputs_pass_verification() {
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("sound.m4a");
    std::fs::copy(fixture_path("sound.m4a"), &input).unwrap();

    for target in [Format::Mp3, Format::Wav, Format::M4a, Format::Ogg] {
        let job = record_for(
            input.clone(),
            ToolId::ConvertAudio,
            DesktopToolOptions::ConvertAudio {
                target,
                bitrate_kbps: (target != Format::Wav).then_some(192),
            },
            OutputDestination::NextToSource,
        );
        let out = process_job(&job).unwrap();
        assert_eq!(
            refract_core::detect(&std::fs::read(&out).unwrap()),
            Some(target)
        );
    }
    for end in [TrimEnd::AtSeconds(1.5), TrimEnd::EndOfFile] {
        let job = record_for(
            input.clone(),
            ToolId::TrimAudio,
            DesktopToolOptions::TrimAudio {
                start_secs: 0.5,
                end,
                bitrate_kbps: 192,
            },
            OutputDestination::NextToSource,
        );
        process_job(&job).unwrap();
    }
    assert!(!dir_names(dir.path())
        .iter()
        .any(|n| n.starts_with(".refract-")));
}

#[test]
fn enqueue_captures_immutable_request_unaffected_by_later_ui_changes() {
    let out_dir_a = tempfile::tempdir().unwrap();
    let out_dir_b = tempfile::tempdir().unwrap();
    let mut store = Vec::new();
    let mut next_id = 1;

    // Enqueue PNG->WebP into out_dir_a
    let req_a = JobRequest::from_ui(
        "convert-image",
        &UiOptionInput {
            combo_1: "webp",
            int_1: 80,
            ..Default::default()
        },
        false,
        out_dir_a.path().to_str().unwrap(),
    )
    .unwrap();
    enqueue_files(
        &mut store,
        &mut next_id,
        vec![fixture_path("plain.png")],
        &req_a,
    );

    // Simulate user changing UI to JPEG + out_dir_b and enqueuing another file
    let req_b = JobRequest::from_ui(
        "convert-image",
        &UiOptionInput {
            combo_1: "jpg",
            int_1: 60,
            ..Default::default()
        },
        false,
        out_dir_b.path().to_str().unwrap(),
    )
    .unwrap();
    enqueue_files(
        &mut store,
        &mut next_id,
        vec![fixture_path("plain.png")],
        &req_b,
    );

    // First job still retains its original WebP + out_dir_a snapshot
    assert_eq!(store[0].request, req_a);
    let out_a = process_job(&store[0]).unwrap();
    assert_eq!(out_a.parent(), Some(out_dir_a.path()));
    assert_eq!(
        refract_core::detect(&std::fs::read(&out_a).unwrap()),
        Some(Format::Webp)
    );

    let out_b = process_job(&store[1]).unwrap();
    assert_eq!(out_b.parent(), Some(out_dir_b.path()));
    assert_eq!(
        refract_core::detect(&std::fs::read(&out_b).unwrap()),
        Some(Format::Jpeg)
    );
}

#[test]
fn mixed_tool_queue_preserves_and_executes_distinct_requests() {
    let out_dir = tempfile::tempdir().unwrap();
    let mut store = Vec::new();
    let mut next_id = 1;

    // 1. resize-image with cm + 300 DPI + explicit WebP target
    let resize_req = JobRequest::from_ui(
        "resize-image",
        &UiOptionInput {
            int_1: 2,
            int_2: 0,
            resize_unit: Some("cm"),
            resize_dpi: Some(254.0), // 2 cm @ 254 DPI = 200 px -> 200x150
            resize_target: Some("webp"),
            ..Default::default()
        },
        false,
        out_dir.path().to_str().unwrap(),
    )
    .unwrap();
    enqueue_files(
        &mut store,
        &mut next_id,
        vec![fixture_path("plain.png")],
        &resize_req,
    );

    // 2. split-pdf with canonical empty ranges "" (splits every page of 3-page plain.pdf)
    let split_req = JobRequest::from_ui(
        "split-pdf",
        &UiOptionInput {
            string_1: "",
            ..Default::default()
        },
        false,
        out_dir.path().to_str().unwrap(),
    )
    .unwrap();
    enqueue_files(
        &mut store,
        &mut next_id,
        vec![fixture_path("plain.pdf")],
        &split_req,
    );

    // 3. reorder-pdf with explicit order
    let reorder_req = JobRequest::from_ui(
        "reorder-pdf",
        &UiOptionInput {
            string_1: "3, 1, 2",
            ..Default::default()
        },
        false,
        out_dir.path().to_str().unwrap(),
    )
    .unwrap();
    enqueue_files(
        &mut store,
        &mut next_id,
        vec![fixture_path("plain.pdf")],
        &reorder_req,
    );

    let planned = plan_execution_units(store, |j| &j.request);
    assert_eq!(planned.len(), 3);

    let PlannedUnit::Single(resize_job) = &planned[0] else {
        panic!("expected single resize job");
    };
    let resized_path = process_job(resize_job).unwrap();
    let resized_bytes = std::fs::read(&resized_path).unwrap();
    assert_eq!(refract_core::detect(&resized_bytes), Some(Format::Webp));
    assert_eq!(image::probe_dimensions(&resized_bytes).unwrap(), (200, 150));

    let PlannedUnit::Single(split_job) = &planned[1] else {
        panic!("expected single split job");
    };
    let last_split = process_job(split_job).unwrap();
    assert!(last_split.exists());
    assert!(out_dir.path().join("plain-p1.pdf").exists());
    assert!(out_dir.path().join("plain-p2.pdf").exists());
    assert!(out_dir.path().join("plain-p3.pdf").exists());

    let PlannedUnit::Single(reorder_job) = &planned[2] else {
        panic!("expected single reorder job");
    };
    let reordered_path = process_job(reorder_job).unwrap();
    assert_eq!(
        pdf::probe_pdf(&std::fs::read(&reordered_path).unwrap())
            .unwrap()
            .page_count,
        3
    );
}

#[test]
fn retry_uses_original_request_for_single_and_batch_jobs() {
    let out_dir = tempfile::tempdir().unwrap();
    let store = Arc::new(Mutex::new(Vec::new()));
    let mut next_id = 1;

    // 1. Single failed convert-image job targeting WebP in out_dir
    let req_single = JobRequest::new(
        ToolId::ConvertImage,
        DesktopToolOptions::ConvertImage {
            target: Format::Webp,
            quality: 85,
        },
        OutputDestination::Directory(out_dir.path().to_path_buf()),
    )
    .unwrap();
    {
        let mut guard = store.lock().unwrap();
        enqueue_files(
            &mut guard,
            &mut next_id,
            vec![fixture_path("plain.png")],
            &req_single,
        );
        guard[0].status = JobState::Failed;
        guard[0].error = "simulated transient failure".into();
    }

    execute_retry_in_store(&store, 1);
    {
        let guard = store.lock().unwrap();
        assert_eq!(guard[0].status, JobState::Saved);
        assert_eq!(guard[0].output_path.parent(), Some(out_dir.path()));
        assert_eq!(
            refract_core::detect(&std::fs::read(&guard[0].output_path).unwrap()),
            Some(Format::Webp)
        );
    }

    // 2. Failed merge-pdf batch (2 compatible files) retries the full compatible batch
    let req_merge = JobRequest::new(
        ToolId::MergePdf,
        DesktopToolOptions::MergePdf,
        OutputDestination::Directory(out_dir.path().to_path_buf()),
    )
    .unwrap();
    {
        let mut guard = store.lock().unwrap();
        enqueue_files(
            &mut guard,
            &mut next_id,
            vec![fixture_path("plain.pdf"), fixture_path("5pages.pdf")],
            &req_merge,
        );
        guard[1].status = JobState::Failed;
        guard[2].status = JobState::Failed;
        guard[1].last_batch_member_ids = vec![2, 3].into();
        guard[2].last_batch_member_ids = vec![2, 3].into();
    }

    execute_retry_in_store(&store, 2);
    {
        let guard = store.lock().unwrap();
        assert_eq!(guard[1].status, JobState::Saved);
        assert_eq!(guard[2].status, JobState::Saved);
        assert_eq!(guard[1].output_path, guard[2].output_path);
        let merged_bytes = std::fs::read(&guard[1].output_path).unwrap();
        assert_eq!(pdf::probe_pdf(&merged_bytes).unwrap().page_count, 8);
    }

    // 3. Failed images-to-pdf batch retries all compatible members with original DPI/quality
    let req_imgs = JobRequest::new(
        ToolId::ImagesToPdf,
        DesktopToolOptions::ImagesToPdf {
            dpi: 200.0,
            quality: 92,
        },
        OutputDestination::Directory(out_dir.path().to_path_buf()),
    )
    .unwrap();
    {
        let mut guard = store.lock().unwrap();
        enqueue_files(
            &mut guard,
            &mut next_id,
            vec![fixture_path("plain.png"), fixture_path("plain.jpg")],
            &req_imgs,
        );
        guard[3].status = JobState::Failed;
        guard[4].status = JobState::Failed;
        guard[3].last_batch_member_ids = vec![4, 5].into();
        guard[4].last_batch_member_ids = vec![4, 5].into();
    }

    execute_retry_in_store(&store, 4);
    {
        let guard = store.lock().unwrap();
        assert_eq!(guard[3].status, JobState::Saved);
        assert_eq!(guard[4].status, JobState::Saved);
        assert_eq!(guard[3].output_path, guard[4].output_path);
        let pdf_bytes = std::fs::read(&guard[3].output_path).unwrap();
        assert_eq!(pdf::probe_pdf(&pdf_bytes).unwrap().page_count, 2);
    }
}

#[test]
fn password_unlock_preserves_original_request_for_compress_split_reorder_and_pdf_to_images() {
    let out_dir = tempfile::tempdir().unwrap();
    let locked_pdf = fixture_path("locked.pdf");

    // 1. compress-pdf unlock honors custom output directory from original request
    let compress_req = JobRequest::new(
        ToolId::CompressPdf,
        DesktopToolOptions::CompressPdf,
        OutputDestination::Directory(out_dir.path().to_path_buf()),
    )
    .unwrap();
    let mut store = Vec::new();
    let mut next_id = 1;
    enqueue_files(
        &mut store,
        &mut next_id,
        vec![locked_pdf.clone()],
        &compress_req,
    );

    assert_eq!(
        process_job(&store[0]).unwrap_err().code,
        ErrorCode::NeedsPassword
    );
    assert_eq!(
        process_job_with_password(&store[0], &SecretPassword::new("wrong-pw"))
            .unwrap_err()
            .code,
        ErrorCode::WrongPassword
    );
    let compressed_out =
        process_job_with_password(&store[0], &SecretPassword::new("user-pw-123")).unwrap();
    assert_eq!(compressed_out.parent(), Some(out_dir.path()));
    assert_eq!(
        refract_core::detect(&std::fs::read(&compressed_out).unwrap()),
        Some(Format::Pdf)
    );

    // 2. split-pdf unlock preserves requested ranges and destination
    let split_req = JobRequest::new(
        ToolId::SplitPdf,
        DesktopToolOptions::SplitPdf {
            ranges: "1-2, 3".into(),
        },
        OutputDestination::Directory(out_dir.path().to_path_buf()),
    )
    .unwrap();
    enqueue_files(
        &mut store,
        &mut next_id,
        vec![locked_pdf.clone()],
        &split_req,
    );
    let split_out =
        process_job_with_password(&store[1], &SecretPassword::new("user-pw-123")).unwrap();
    assert_eq!(split_out.parent(), Some(out_dir.path()));
    assert!(out_dir.path().join("locked-p1-2.pdf").exists());
    assert!(out_dir.path().join("locked-p3.pdf").exists());

    // 3. reorder-pdf unlock preserves requested page order and destination
    let reorder_req = JobRequest::new(
        ToolId::ReorderPdf,
        DesktopToolOptions::ReorderPdf {
            order: "3, 1, 2".into(),
        },
        OutputDestination::Directory(out_dir.path().to_path_buf()),
    )
    .unwrap();
    enqueue_files(
        &mut store,
        &mut next_id,
        vec![locked_pdf.clone()],
        &reorder_req,
    );
    let reorder_out =
        process_job_with_password(&store[2], &SecretPassword::new("user-pw-123")).unwrap();
    assert_eq!(reorder_out.parent(), Some(out_dir.path()));
    assert_eq!(
        pdf::probe_pdf(&std::fs::read(&reorder_out).unwrap())
            .unwrap()
            .page_count,
        3
    );

    // 4. pdf-to-images unlock preserves non-default target format (JPEG) and DPI (240)
    //    rather than hardcoding 150 DPI / PNG; verify unlock + WrongPassword behavior even
    //    on hosts without an external PDF rasterizer.
    let render_req = JobRequest::new(
        ToolId::PdfToImages,
        DesktopToolOptions::PdfToImages {
            target: Format::Jpeg,
            dpi: 240,
        },
        OutputDestination::Directory(out_dir.path().to_path_buf()),
    )
    .unwrap();
    enqueue_files(&mut store, &mut next_id, vec![locked_pdf], &render_req);
    assert_eq!(
        store[3].request.options(),
        &DesktopToolOptions::PdfToImages {
            target: Format::Jpeg,
            dpi: 240,
        }
    );
    assert_eq!(
        process_job_with_password(&store[3], &SecretPassword::new("wrong-pw"))
            .unwrap_err()
            .code,
        ErrorCode::WrongPassword
    );
    match process_job_with_password(&store[3], &SecretPassword::new("user-pw-123")) {
        Ok(first_page) => {
            assert_eq!(first_page.parent(), Some(out_dir.path()));
            assert_eq!(first_page.extension().and_then(|e| e.to_str()), Some("jpg"));
        }
        Err(err) => {
            // On hosts without a PDF rasterizer (`mutool`/`pdftoppm`/`pdftocairo`/`gs`),
            // `locked.pdf` has no embedded raster images so MissingDependency is expected —
            // never WrongPassword or NeedsPassword.
            assert_eq!(err.code, ErrorCode::MissingDependency);
        }
    }
}

#[test]
fn batch_execution_rejects_incompatible_requests_and_separates_them_deterministically() {
    let dir_a = tempfile::tempdir().unwrap();
    let dir_b = tempfile::tempdir().unwrap();
    let mut store = Vec::new();
    let mut next_id = 1;

    // Incompatible merge-pdf jobs (different destinations) must NOT be combined
    let merge_a = JobRequest::new(
        ToolId::MergePdf,
        DesktopToolOptions::MergePdf,
        OutputDestination::Directory(dir_a.path().to_path_buf()),
    )
    .unwrap();
    let merge_b = JobRequest::new(
        ToolId::MergePdf,
        DesktopToolOptions::MergePdf,
        OutputDestination::Directory(dir_b.path().to_path_buf()),
    )
    .unwrap();
    enqueue_files(
        &mut store,
        &mut next_id,
        vec![fixture_path("plain.pdf")],
        &merge_a,
    );
    enqueue_files(
        &mut store,
        &mut next_id,
        vec![fixture_path("5pages.pdf")],
        &merge_b,
    );

    // Direct batch execution rejects mixed requests
    assert_eq!(
        execute_batch_merge_pdf(&store, &merge_a).unwrap_err().code,
        ErrorCode::InvalidOption
    );

    // Planner separates them into 2 single-file merge units, each rejected cleanly (< 2 files)
    let planned = plan_execution_units(store, |j| &j.request);
    assert_eq!(planned.len(), 2);
    for unit in planned {
        let PlannedUnit::Batch { request, items, .. } = unit else {
            panic!("expected batch unit");
        };
        assert_eq!(items.len(), 1);
        assert_eq!(
            execute_batch_merge_pdf(&items, &request).unwrap_err().code,
            ErrorCode::InvalidOption
        );
    }

    // Contiguous compatible images-to-pdf jobs combine in order, while incompatible jobs flush and stay separate
    let mut img_store = Vec::new();
    let img_a = JobRequest::new(
        ToolId::ImagesToPdf,
        DesktopToolOptions::ImagesToPdf {
            dpi: 150.0,
            quality: 80,
        },
        OutputDestination::Directory(dir_a.path().to_path_buf()),
    )
    .unwrap();
    let img_b = JobRequest::new(
        ToolId::ImagesToPdf,
        DesktopToolOptions::ImagesToPdf {
            dpi: 300.0,
            quality: 95,
        },
        OutputDestination::Directory(dir_b.path().to_path_buf()),
    )
    .unwrap();
    // Queue: [img_a(png), img_a(webp), img_b(jpg), img_a(png)] -> 3 contiguous units: [2, 1, 1]
    enqueue_files(
        &mut img_store,
        &mut next_id,
        vec![fixture_path("plain.png"), fixture_path("plain.webp")],
        &img_a,
    );
    enqueue_files(
        &mut img_store,
        &mut next_id,
        vec![fixture_path("plain.jpg")],
        &img_b,
    );
    enqueue_files(
        &mut img_store,
        &mut next_id,
        vec![fixture_path("plain.png")],
        &img_a,
    );

    // Direct call rejects mixed batch
    assert_eq!(
        execute_batch_images_to_pdf(&img_store, &img_a)
            .unwrap_err()
            .code,
        ErrorCode::InvalidOption
    );

    let img_units = plan_execution_units(img_store, |j| &j.request);
    assert_eq!(img_units.len(), 3);
    let PlannedUnit::Batch {
        request: req0,
        items: items0,
        ..
    } = &img_units[0]
    else {
        panic!("expected first batch");
    };
    assert_eq!(items0.len(), 2); // contiguous plain.png + plain.webp in original order
    let pdf_a = execute_batch_images_to_pdf(items0, req0).unwrap();
    assert_eq!(pdf_a.parent(), Some(dir_a.path()));
    assert_eq!(
        pdf::probe_pdf(&std::fs::read(&pdf_a).unwrap())
            .unwrap()
            .page_count,
        2
    );

    let PlannedUnit::Batch {
        request: req1,
        items: items1,
        ..
    } = &img_units[1]
    else {
        panic!("expected second batch");
    };
    assert_eq!(items1.len(), 1); // plain.jpg alone at 300 DPI / q95
    let pdf_b = execute_batch_images_to_pdf(items1, req1).unwrap();
    assert_eq!(pdf_b.parent(), Some(dir_b.path()));
    assert_eq!(
        pdf::probe_pdf(&std::fs::read(&pdf_b).unwrap())
            .unwrap()
            .page_count,
        1
    );

    let PlannedUnit::Batch {
        request: req2,
        items: items2,
        ..
    } = &img_units[2]
    else {
        panic!("expected third batch after intervening incompatible job");
    };
    assert_eq!(*req2, img_a);
    assert_eq!(items2.len(), 1); // trailing img_a was NOT hoisted ahead of img_b
    let pdf_c = execute_batch_images_to_pdf(items2, req2).unwrap();
    assert_eq!(pdf_c.parent(), Some(dir_a.path()));
    assert_eq!(
        pdf::probe_pdf(&std::fs::read(&pdf_c).unwrap())
            .unwrap()
            .page_count,
        1
    );
}

fn write_marker_pdf(dir: &Path, name: &str, width: u32, height: u32) -> PathBuf {
    let plain_png = std::fs::read(fixture_path("plain.png")).unwrap();
    let resized = image::resize_image(&plain_png, width, height).unwrap();
    let pdf_bytes = pdf::images_to_pdf(&[resized], 150.0, 90).unwrap();
    let path = dir.join(name);
    std::fs::write(&path, pdf_bytes).unwrap();
    path
}

fn page_embedded_image_dims(pdf_bytes: &[u8], page: u32) -> (u32, u32) {
    let parts = pdf::split_pdf(pdf_bytes, &page.to_string()).unwrap();
    assert_eq!(parts.len(), 1);
    let embedded = pdf::extract_embedded_images(&parts[0].1).unwrap();
    assert!(
        !embedded.is_empty(),
        "expected embedded marker image on page {}",
        page
    );
    image::probe_dimensions(&embedded[0].bytes).unwrap()
}

#[test]
fn password_unlock_claim_prevents_concurrent_unlock_races() {
    let store = Arc::new(Mutex::new(Vec::new()));
    let req = JobRequest::new(
        ToolId::CompressPdf,
        DesktopToolOptions::CompressPdf,
        OutputDestination::NextToSource,
    )
    .unwrap();
    let mut next_id = 1;
    {
        let mut guard = store.lock().unwrap();
        enqueue_files(
            &mut guard,
            &mut next_id,
            vec![fixture_path("locked.pdf")],
            &req,
        );
        guard[0].status = JobState::NeedsPassword;
    }

    // Unknown job: nothing to claim.
    assert!(try_claim_password_unlock(&store, 999, None).is_none());

    // First unlock claims the job (now Probing) and preserves the immutable request.
    let claimed = try_claim_password_unlock(&store, 1, None).unwrap().unwrap();
    match claimed {
        PasswordUnlockClaim::Single(job) => assert_eq!(job.request, req),
        PasswordUnlockClaim::MergeBatch { .. } => panic!("expected Single claim"),
    }
    assert_eq!(store.lock().unwrap()[0].status, JobState::Probing);

    // A second unlock of the same job (commands run one at a time on the worker) is refused
    // because the job is no longer waiting for a password, and the job is left as it was.
    let second = try_claim_password_unlock(&store, 1, None).unwrap();
    assert_eq!(second.err().unwrap().code, ErrorCode::InvalidOption);
    assert_eq!(store.lock().unwrap()[0].status, JobState::Probing);
}

fn convert_job_in(dir: &Path, id: i32) -> JobRecord {
    let input = dir.join(format!("plain-{id}.png"));
    std::fs::copy(fixture_path("plain.png"), &input).unwrap();
    let mut job = record_for(
        input,
        ToolId::ConvertImage,
        DesktopToolOptions::ConvertImage {
            target: Format::Webp,
            quality: 80,
        },
        OutputDestination::NextToSource,
    );
    job.id = id;
    job
}

#[test]
fn an_old_plan_never_claims_a_job_that_was_canceled_and_retried_meanwhile() {
    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(Mutex::new(vec![
        convert_job_in(dir.path(), 1),
        convert_job_in(dir.path(), 2),
    ]));
    let shared = Shared::for_store(&store);
    // Process all planned both jobs at attempt 0.
    let planned = current_keys(&store.lock().unwrap(), &[1, 2]);
    // Meanwhile job 1 is canceled and retried: a fresh attempt owned by the retry.
    cancel_job(&shared, 1, None);
    let retry_ids = prepare_retry(&mut store.lock().unwrap(), 1).unwrap();
    let retry_keys = current_keys(&store.lock().unwrap(), &retry_ids);
    assert_eq!(retry_keys, vec![(1, 1)]);

    let claimed = claim_queued(&shared, &planned, false, None);
    assert_eq!(claimed.iter().map(|j| j.id).collect::<Vec<_>>(), vec![2]);
    assert_eq!(store.lock().unwrap()[0].status, JobState::Queued);
    assert_eq!(claim_queued(&shared, &retry_keys, false, None).len(), 1);
}

#[test]
fn cancel_all_reaches_a_unit_claimed_but_not_yet_registered() {
    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(Mutex::new(vec![convert_job_in(dir.path(), 1)]));
    let shared = Shared::for_store(&store);
    let claimed = claim_queued(&shared, &[(1, 0)], false, None);
    cancel_all(&shared, None);
    run_registered(&shared, &[1], |cancel| {
        assert!(cancel.is_canceled());
        run_single_job_in_store(&shared.jobs, &claimed[0], 0, 1, cancel, None);
    });
    assert_eq!(store.lock().unwrap()[0].status, JobState::Canceled);
    assert!(!dir_names(dir.path())
        .iter()
        .any(|n| n.contains("converted")));
}

#[test]
fn queue_moves_are_refused_while_the_worker_is_busy() {
    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(Mutex::new(vec![
        convert_job_in(dir.path(), 1),
        convert_job_in(dir.path(), 2),
    ]));
    let shared = Shared::for_store(&store);
    shared.active.lock().unwrap().set_busy(true);
    assert!(!move_job_if_idle(&shared, 2, true));
    shared.active.lock().unwrap().set_busy(false);
    assert!(move_job_if_idle(&shared, 2, true));
    assert_eq!(store.lock().unwrap()[0].id, 2);
}

#[test]
fn a_password_submitted_for_an_earlier_prompt_is_discarded() {
    let work = tempfile::tempdir().unwrap();
    let a = write_locked_marker_pdf(work.path(), "a.pdf", 101, 51, "alpha-pw");
    let b = write_locked_marker_pdf(work.path(), "b.pdf", 103, 53, "bravo-pw");
    let (fx, _) = MergeFixture::run(vec![a, b], work);
    let shared = Shared {
        jobs: Arc::clone(&fx.store),
        secrets: Arc::new(Mutex::new(JobSecretStore::new())),
        active: Arc::new(Mutex::new(ActiveRun::default())),
    };
    // The dialog asked for a.pdf; the user submits twice before the worker gets to it.
    let for_member = awaiting_member(&fx.store.lock().unwrap(), 1);
    assert_eq!(for_member, 1);
    for _ in 0..2 {
        execute_command(
            &shared,
            Command::Unlock {
                job_id: 1,
                for_member,
                password: SecretPassword::new("alpha-pw"),
            },
            None,
        );
    }
    // The first unlocked a.pdf and moved the prompt to b.pdf; the second (for a.pdf) was
    // discarded rather than tried on b.pdf, so b.pdf has no stored password.
    assert_eq!(fx.awaiting(), vec![2]);
    assert!(!shared.secrets.lock().unwrap().contains(2));
    assert!(fx
        .store
        .lock()
        .unwrap()
        .iter()
        .all(|j| j.status == JobState::NeedsPassword));
}

#[test]
fn a_cancel_before_preflight_finishes_wins_over_a_password_prompt() {
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("locked.pdf");
    std::fs::copy(fixture_path("locked.pdf"), &input).unwrap();
    let job = record_for(
        input,
        ToolId::CompressPdf,
        DesktopToolOptions::CompressPdf,
        OutputDestination::NextToSource,
    );
    let cancel = CancelToken::new();
    cancel.cancel();
    let err = process_job_in(&job, &RunCtx::new(&cancel, &|_| {})).unwrap_err();
    assert_eq!(err.code, ErrorCode::Canceled);
}

#[test]
fn jobs_canceled_or_removed_after_planning_are_never_claimed_or_run() {
    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(Mutex::new(vec![
        convert_job_in(dir.path(), 1),
        convert_job_in(dir.path(), 2),
        convert_job_in(dir.path(), 3),
    ]));
    let shared = Shared::for_store(&store);
    // "Process all" planned [1, 2, 3]; before its units start, 2 is canceled and 3 removed.
    cancel_job(&shared, 2, None);
    assert!(remove_job_guarded(&shared, 3));

    let claimed = claim_queued(&shared, &[(1, 0), (2, 0), (3, 0)], false, None);
    assert_eq!(claimed.iter().map(|j| j.id).collect::<Vec<_>>(), vec![1]);
    {
        let guard = store.lock().unwrap();
        assert_eq!(guard[0].status, JobState::Probing);
        assert_eq!(guard[1].status, JobState::Canceled);
        assert_eq!(guard.len(), 2);
    }
    // Nothing left to claim twice.
    assert!(claim_queued(&shared, &[(1, 0), (2, 0), (3, 0)], false, None).is_empty());

    run_registered(&shared, &[1], |cancel| {
        run_single_job_in_store(&shared.jobs, &claimed[0], 0, 1, cancel, None);
    });
    assert_eq!(store.lock().unwrap()[0].status, JobState::Saved);
    let outputs: Vec<String> = dir_names(dir.path())
        .into_iter()
        .filter(|n| n.contains("converted"))
        .collect();
    assert_eq!(outputs, vec!["plain-1 (converted).webp"]);
}

#[test]
fn cancel_between_claim_and_registration_still_stops_the_job() {
    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(Mutex::new(vec![convert_job_in(dir.path(), 1)]));
    let shared = Shared::for_store(&store);
    let claimed = claim_queued(&shared, &[(1, 0)], false, None);
    // The user presses Cancel after the claim, before the unit registers.
    cancel_job(&shared, 1, None);
    run_registered(&shared, &[1], |cancel| {
        assert!(cancel.is_canceled());
        run_single_job_in_store(&shared.jobs, &claimed[0], 0, 1, cancel, None);
    });
    assert_eq!(store.lock().unwrap()[0].status, JobState::Canceled);
    assert!(!dir_names(dir.path())
        .iter()
        .any(|n| n.contains("converted")));
}

#[test]
fn canceling_a_waiting_job_means_process_all_skips_it() {
    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(Mutex::new(vec![
        convert_job_in(dir.path(), 1),
        convert_job_in(dir.path(), 2),
    ]));
    let shared = Shared::for_store(&store);
    cancel_job(&shared, 2, None);
    assert_eq!(store.lock().unwrap()[1].status, JobState::Canceled);

    execute_command(&shared, Command::ProcessAll, None);
    let guard = store.lock().unwrap();
    assert_eq!(guard[0].status, JobState::Saved);
    assert_eq!(guard[1].status, JobState::Canceled);
    let outputs: Vec<String> = dir_names(dir.path())
        .into_iter()
        .filter(|n| n.contains("converted"))
        .collect();
    assert_eq!(outputs, vec!["plain-1 (converted).webp"]);
}

#[test]
fn cancel_reaches_a_running_job_through_its_units_token() {
    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(Mutex::new(vec![convert_job_in(dir.path(), 1)]));
    let shared = Shared::for_store(&store);
    // The worker has registered the unit and the job is running.
    let token = shared.active.lock().unwrap().start(&[1]);
    begin_probing(&mut store.lock().unwrap(), &[1]);
    cancel_job(&shared, 1, None);
    assert!(token.is_canceled());
    // Running jobs can't be removed or moved, and clear-all keeps them.
    assert!(!remove_job_guarded(&shared, 1));
    assert_eq!(clear_jobs_guarded(&shared), 1);
    store.lock().unwrap().push(convert_job_in(dir.path(), 2));
    assert!(!move_job_guarded(&mut store.lock().unwrap(), 2, true));
}

#[test]
fn canceling_a_password_waiting_merge_cancels_the_batch_and_drops_passwords() {
    let work = tempfile::tempdir().unwrap();
    let a = write_locked_marker_pdf(work.path(), "a.pdf", 101, 51, "alpha-pw");
    let b = write_locked_marker_pdf(work.path(), "b.pdf", 103, 53, "bravo-pw");
    let (fx, _) = MergeFixture::run(vec![a, b], work);
    fx.unlock(1, "alpha-pw").unwrap_err();
    assert!(fx.secrets.lock().unwrap().contains(1));

    let shared = Shared {
        jobs: Arc::clone(&fx.store),
        secrets: Arc::new(Mutex::new(JobSecretStore::new())),
        active: Arc::new(Mutex::new(ActiveRun::default())),
    };
    // Use the fixture's own secret store so pruning is observable.
    std::mem::swap(
        &mut *shared.secrets.lock().unwrap(),
        &mut *fx.secrets.lock().unwrap(),
    );
    cancel_job(&shared, 2, None);
    assert!(fx
        .store
        .lock()
        .unwrap()
        .iter()
        .all(|j| j.status == JobState::Canceled));
    assert!(shared.secrets.lock().unwrap().is_empty());
    assert!(dir_names(fx.out.path()).is_empty());
}

#[test]
fn only_failed_or_canceled_jobs_can_be_retried_and_retry_is_a_fresh_attempt() {
    let dir = tempfile::tempdir().unwrap();
    let mut rejected = convert_job_in(dir.path(), 1);
    rejected.status = JobState::Rejected;
    rejected.error = "bad input".into();
    let mut canceled = convert_job_in(dir.path(), 2);
    canceled.status = JobState::Canceled;
    canceled.error = "Canceled.".into();
    let store = Arc::new(Mutex::new(vec![rejected, canceled]));

    let err = prepare_retry(&mut store.lock().unwrap(), 1).unwrap_err();
    assert_eq!(err.code, ErrorCode::InvalidOption);
    assert_eq!(store.lock().unwrap()[0].status, JobState::Rejected);

    let ids = prepare_retry(&mut store.lock().unwrap(), 2).unwrap();
    assert_eq!(ids, vec![2]);
    {
        let guard = store.lock().unwrap();
        assert_eq!(guard[1].status, JobState::Queued);
        assert!(guard[1].error.is_empty());
    }
    let keys = current_keys(&store.lock().unwrap(), &ids);
    execute_command(&Shared::for_store(&store), Command::Retry(keys), None);
    assert_eq!(store.lock().unwrap()[1].status, JobState::Saved);
}

#[test]
fn retry_of_a_batch_whose_member_was_canceled_runs_nothing() {
    let work = tempfile::tempdir().unwrap();
    let p1 = write_marker_pdf(work.path(), "one.pdf", 64, 48);
    let p2 = write_marker_pdf(work.path(), "two.pdf", 96, 48);
    let out = tempfile::tempdir().unwrap();
    let request = JobRequest::new(
        ToolId::MergePdf,
        DesktopToolOptions::MergePdf,
        OutputDestination::Directory(out.path().to_path_buf()),
    )
    .unwrap();
    let mut jobs = Vec::new();
    let mut next_id = 1;
    enqueue_files(&mut jobs, &mut next_id, vec![p1, p2], &request);
    for j in jobs.iter_mut() {
        j.status = JobState::Failed;
        j.last_batch_member_ids = vec![1, 2].into();
    }
    let store = Arc::new(Mutex::new(jobs));
    let shared = Shared::for_store(&store);
    let ids = prepare_retry(&mut store.lock().unwrap(), 1).unwrap();
    assert_eq!(ids, vec![1, 2]);
    // Cancel one member after Retry was clicked: the whole recorded batch is canceled.
    let keys = current_keys(&store.lock().unwrap(), &ids);
    cancel_job(&shared, 2, None);
    execute_command(&shared, Command::Retry(keys), None);
    assert!(store
        .lock()
        .unwrap()
        .iter()
        .all(|j| j.status == JobState::Canceled));
    assert!(dir_names(out.path()).is_empty());
}

#[test]
fn unlock_commands_run_one_after_another_on_the_worker() {
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("locked.pdf");
    std::fs::copy(fixture_path("locked.pdf"), &input).unwrap();
    let job = record_for(
        input,
        ToolId::CompressPdf,
        DesktopToolOptions::CompressPdf,
        OutputDestination::NextToSource,
    );
    let store = Arc::new(Mutex::new(vec![job]));
    let shared = Shared::for_store(&store);
    store.lock().unwrap()[0].status = JobState::NeedsPassword;

    // Two unlocks queued back to back: the first succeeds, the second finds nothing to do.
    let (tx, rx) = mpsc::channel::<Command>();
    for _ in 0..2 {
        tx.send(Command::Unlock {
            job_id: 1,
            for_member: 1,
            password: SecretPassword::new("user-pw-123"),
        })
        .unwrap();
    }
    drop(tx);
    while let Ok(command) = rx.recv() {
        execute_command(&shared, command, None);
    }
    let guard = store.lock().unwrap();
    assert_eq!(guard[0].status, JobState::Saved);
    assert_eq!(dir_names(dir.path()).len(), 2, "one output, written once");
}

#[test]
fn retry_merge_pdf_batch_preserves_recorded_input_order_after_ui_reorder() {
    let work_dir = tempfile::tempdir().unwrap();
    let out_dir = tempfile::tempdir().unwrap();
    let pdf_1 = write_marker_pdf(work_dir.path(), "first.pdf", 64, 48);
    let pdf_2 = write_marker_pdf(work_dir.path(), "second.pdf", 96, 48);
    let pdf_3 = write_marker_pdf(work_dir.path(), "third.pdf", 128, 48);

    let merge_req = JobRequest::new(
        ToolId::MergePdf,
        DesktopToolOptions::MergePdf,
        OutputDestination::Directory(out_dir.path().to_path_buf()),
    )
    .unwrap();

    let store = Arc::new(Mutex::new(Vec::new()));
    let mut next_id = 1;
    {
        let mut guard = store.lock().unwrap();
        enqueue_files(
            &mut guard,
            &mut next_id,
            vec![pdf_1, pdf_2, pdf_3],
            &merge_req,
        );
        // Record original batch order [1, 2, 3] and simulate failed batch
        for j in guard.iter_mut() {
            j.status = JobState::Failed;
            j.last_batch_member_ids = vec![1, 2, 3].into();
        }
        // Reorder the job store in UI to [3, 1, 2]
        guard.rotate_right(1);
        assert_eq!(
            guard.iter().map(|j| j.id).collect::<Vec<_>>(),
            vec![3, 1, 2]
        );
    }

    // Retry via job 2 (now last in UI order)
    execute_retry_in_store(&store, 2);

    let guard = store.lock().unwrap();
    assert!(guard.iter().all(|j| j.status == JobState::Saved));
    let out_path = guard[0].output_path.clone();
    assert!(guard.iter().all(|j| j.output_path == out_path));
    assert_eq!(out_path.parent(), Some(out_dir.path()));
    // Output name comes from recorded first input (`first.pdf`), not reordered `third.pdf`
    assert_eq!(out_path.file_name().unwrap(), "first_merged.pdf");

    let merged_bytes = std::fs::read(&out_path).unwrap();
    assert_eq!(pdf::probe_pdf(&merged_bytes).unwrap().page_count, 3);
    assert_eq!(page_embedded_image_dims(&merged_bytes, 1), (64, 48));
    assert_eq!(page_embedded_image_dims(&merged_bytes, 2), (96, 48));
    assert_eq!(page_embedded_image_dims(&merged_bytes, 3), (128, 48));
}

#[test]
fn retry_merge_pdf_batch_fails_explicitly_when_recorded_member_is_missing() {
    let out_dir = tempfile::tempdir().unwrap();
    let merge_req = JobRequest::new(
        ToolId::MergePdf,
        DesktopToolOptions::MergePdf,
        OutputDestination::Directory(out_dir.path().to_path_buf()),
    )
    .unwrap();

    let store = Arc::new(Mutex::new(Vec::new()));
    let mut next_id = 1;
    {
        let mut guard = store.lock().unwrap();
        enqueue_files(
            &mut guard,
            &mut next_id,
            vec![
                fixture_path("plain.pdf"),
                fixture_path("5pages.pdf"),
                fixture_path("plain.pdf"),
            ],
            &merge_req,
        );
        for j in guard.iter_mut() {
            j.status = JobState::Failed;
            j.last_batch_member_ids = vec![1, 2, 3].into();
        }
        // Delete member 2 before retrying
        guard.retain(|j| j.id != 2);
    }

    execute_retry_in_store(&store, 1);

    let guard = store.lock().unwrap();
    assert_eq!(guard.len(), 2);
    for j in guard.iter() {
        assert_eq!(j.status, JobState::Failed);
        assert!(
            j.error.contains("missing") || j.error.contains("removed"),
            "unexpected error: {}",
            j.error
        );
        assert!(j.output_path.as_os_str().is_empty());
    }
    assert!(std::fs::read_dir(out_dir.path()).unwrap().next().is_none());
}

#[test]
fn password_unlock_merge_pdf_batch_handles_same_password_wrong_password_destination_and_order() {
    let work_dir = tempfile::tempdir().unwrap();
    let out_dir = tempfile::tempdir().unwrap();
    let locked_bytes = std::fs::read(fixture_path("locked.pdf")).unwrap();
    let enc_1 = work_dir.path().join("enc_first.pdf");
    let enc_2 = work_dir.path().join("enc_second.pdf");
    std::fs::write(&enc_1, &locked_bytes).unwrap();
    std::fs::write(&enc_2, &locked_bytes).unwrap();

    let merge_req = JobRequest::new(
        ToolId::MergePdf,
        DesktopToolOptions::MergePdf,
        OutputDestination::Directory(out_dir.path().to_path_buf()),
    )
    .unwrap();

    let store = Arc::new(Mutex::new(Vec::new()));
    let mut next_id = 1;
    {
        let mut guard = store.lock().unwrap();
        enqueue_files(&mut guard, &mut next_id, vec![enc_1, enc_2], &merge_req);
        for j in guard.iter_mut() {
            j.last_batch_member_ids = vec![1, 2].into();
        }
    }

    // Initial unauthenticated merge returns NeedsPassword
    {
        let snapshot = store.lock().unwrap().clone();
        let err = execute_batch_merge_pdf(&snapshot, &merge_req).unwrap_err();
        assert_eq!(err.code, ErrorCode::NeedsPassword);
        let mut guard = store.lock().unwrap();
        for j in guard.iter_mut() {
            j.status = JobState::NeedsPassword;
            j.error = err.message.clone();
        }
        // Reorder the UI store to [2, 1] before unlocking
        guard.swap(0, 1);
        assert_eq!(guard.iter().map(|j| j.id).collect::<Vec<_>>(), vec![2, 1]);
    }

    // 1. Incorrect password keeps all members in NeedsPassword and releases busy flag
    let wrong_claim = try_claim_password_unlock(&store, 2, None).unwrap().unwrap();
    let wrong_res = complete_password_unlock_claim(
        &store,
        &Mutex::new(JobSecretStore::new()),
        wrong_claim,
        SecretPassword::new("wrong-pw"),
        &CancelToken::none(),
        None,
    );
    assert_eq!(wrong_res.unwrap_err().code, ErrorCode::WrongPassword);
    {
        let guard = store.lock().unwrap();
        for j in guard.iter() {
            assert_eq!(j.status, JobState::NeedsPassword);
            // The message names the file the wrong password was entered for.
            assert!(
                j.error.contains("did not unlock 'enc_first.pdf'"),
                "{}",
                j.error
            );
            assert!(j.output_path.as_os_str().is_empty());
        }
    }
    assert!(std::fs::read_dir(out_dir.path()).unwrap().next().is_none());

    // 2. Correct password unlocks full batch in recorded order [1, 2] into original destination
    let right_claim = try_claim_password_unlock(&store, 2, None).unwrap().unwrap();
    let out_path = complete_password_unlock_claim(
        &store,
        &Mutex::new(JobSecretStore::new()),
        right_claim,
        SecretPassword::new("user-pw-123"),
        &CancelToken::none(),
        None,
    )
    .unwrap();

    assert_eq!(out_path.parent(), Some(out_dir.path()));
    // Derived from recorded first member `enc_first.pdf`, NOT reordered `enc_second.pdf`
    assert_eq!(out_path.file_name().unwrap(), "enc_first_merged.pdf");
    let merged_bytes = std::fs::read(&out_path).unwrap();
    assert_eq!(pdf::probe_pdf(&merged_bytes).unwrap().page_count, 6);

    let guard = store.lock().unwrap();
    for j in guard.iter() {
        assert_eq!(j.status, JobState::Saved);
        assert_eq!(j.output_path, out_path);
        assert!(j.error.is_empty());
    }
}

#[test]
fn password_unlock_merge_pdf_batch_preserves_exact_page_order_after_ui_reorder() {
    let work_dir = tempfile::tempdir().unwrap();
    let out_dir = tempfile::tempdir().unwrap();
    let locked_bytes = std::fs::read(fixture_path("locked.pdf")).unwrap();
    let enc_1 = work_dir.path().join("enc_a.pdf");
    let enc_2 = work_dir.path().join("enc_b.pdf");
    std::fs::write(&enc_1, &locked_bytes).unwrap();
    std::fs::write(&enc_2, &locked_bytes).unwrap();
    let marker_a = write_marker_pdf(work_dir.path(), "marker_a.pdf", 64, 48);
    let marker_b = write_marker_pdf(work_dir.path(), "marker_b.pdf", 128, 48);

    let merge_req = JobRequest::new(
        ToolId::MergePdf,
        DesktopToolOptions::MergePdf,
        OutputDestination::Directory(out_dir.path().to_path_buf()),
    )
    .unwrap();

    let store = Arc::new(Mutex::new(Vec::new()));
    let mut next_id = 1;
    {
        let mut guard = store.lock().unwrap();
        // Original recorded order: [enc_a (3p), marker_a (1p, 64x48), enc_b (3p), marker_b (1p, 128x48)]
        enqueue_files(
            &mut guard,
            &mut next_id,
            vec![enc_1, marker_a, enc_2, marker_b],
            &merge_req,
        );
        for j in guard.iter_mut() {
            j.status = JobState::NeedsPassword;
            j.last_batch_member_ids = vec![1, 2, 3, 4].into();
        }
        // Reverse UI store to [4, 3, 2, 1]
        guard.reverse();
    }

    let claim = try_claim_password_unlock(&store, 3, None).unwrap().unwrap();
    let out_path = complete_password_unlock_claim(
        &store,
        &Mutex::new(JobSecretStore::new()),
        claim,
        SecretPassword::new("user-pw-123"),
        &CancelToken::none(),
        None,
    )
    .unwrap();

    let merged_bytes = std::fs::read(&out_path).unwrap();
    assert_eq!(pdf::probe_pdf(&merged_bytes).unwrap().page_count, 8);
    // Page 4 must be marker_a (64x48) and page 8 must be marker_b (128x48)
    assert_eq!(page_embedded_image_dims(&merged_bytes, 4), (64, 48));
    assert_eq!(page_embedded_image_dims(&merged_bytes, 8), (128, 48));

    let guard = store.lock().unwrap();
    assert!(guard.iter().all(|j| j.status == JobState::Saved));
    assert!(guard.iter().all(|j| j.output_path == out_path));
}

/// Encrypt `bytes` with user password `user_pw` (RC4-128), like the engine's test helper.
fn encrypt_pdf(bytes: &[u8], user_pw: &str) -> Vec<u8> {
    use lopdf::encryption::{EncryptionState, EncryptionVersion, Permissions};
    use lopdf::{Document, Object, StringFormat};
    let mut doc = Document::load_mem(bytes).unwrap();
    let id = format!("refract-test-id-{user_pw}").into_bytes();
    doc.trailer.set(
        "ID",
        vec![
            Object::String(id.clone(), StringFormat::Hexadecimal),
            Object::String(id, StringFormat::Hexadecimal),
        ],
    );
    let version = EncryptionVersion::V2 {
        document: &doc,
        owner_password: "owner-secret",
        user_password: user_pw,
        key_length: 128,
        permissions: Permissions::all(),
    };
    let state = EncryptionState::try_from(version).unwrap();
    doc.encrypt(&state).unwrap();
    let mut out = Vec::new();
    doc.save_to(&mut out).unwrap();
    out
}

fn write_locked_marker_pdf(dir: &Path, name: &str, w: u32, h: u32, pw: &str) -> PathBuf {
    let plain = write_marker_pdf(dir, &format!("plain-{name}"), w, h);
    let locked = encrypt_pdf(&std::fs::read(&plain).unwrap(), pw);
    std::fs::remove_file(&plain).unwrap();
    let path = dir.join(name);
    std::fs::write(&path, locked).unwrap();
    path
}

struct MergeFixture {
    _work: tempfile::TempDir,
    out: tempfile::TempDir,
    store: Arc<Mutex<Vec<JobRecord>>>,
    secrets: Mutex<JobSecretStore>,
}

impl MergeFixture {
    /// Queue `files` as one merge batch and run it once with no passwords, as "Process all" does.
    fn run(files: Vec<PathBuf>, work: tempfile::TempDir) -> (Self, RefractError) {
        let out = tempfile::tempdir().unwrap();
        let request = JobRequest::new(
            ToolId::MergePdf,
            DesktopToolOptions::MergePdf,
            OutputDestination::Directory(out.path().to_path_buf()),
        )
        .unwrap();
        let mut jobs = Vec::new();
        let mut next_id = 1;
        enqueue_files(&mut jobs, &mut next_id, files, &request);
        let ids: Vec<i32> = jobs.iter().map(|j| j.id).collect();
        for j in jobs.iter_mut() {
            j.last_batch_member_ids = ids.clone().into();
        }
        // Same path as "Process all": Probing, then the run reports stages and the result.
        begin_probing(&mut jobs, &ids);
        let members = jobs.clone();
        let store = Arc::new(Mutex::new(jobs));
        let result = run_unit(&store, &ids, &CancelToken::none(), None, |ctx| {
            execute_batch_merge_pdf_in(&members, &request, ctx)
        });
        let fixture = Self {
            _work: work,
            out,
            store,
            secrets: Mutex::new(JobSecretStore::new()),
        };
        (fixture, result.unwrap_err())
    }

    /// Enter `password` from row `clicked`, as the dialog does.
    fn unlock(&self, clicked: i32, password: &str) -> Result<PathBuf, RefractError> {
        let claim = try_claim_password_unlock(&self.store, clicked, None)
            .unwrap()
            .unwrap();
        complete_password_unlock_claim(
            &self.store,
            &self.secrets,
            claim,
            SecretPassword::new(password),
            &CancelToken::none(),
            None,
        )
    }

    fn awaiting(&self) -> Vec<i32> {
        let store = self.store.lock().unwrap();
        store
            .iter()
            .filter(|j| j.awaiting_password)
            .map(|j| j.id)
            .collect()
    }

    fn prompts(&self) -> Vec<String> {
        self.store
            .lock()
            .unwrap()
            .iter()
            .map(|j| j.error.clone())
            .collect()
    }
}

#[test]
fn merge_unlocks_files_with_different_passwords_one_at_a_time() {
    let work = tempfile::tempdir().unwrap();
    let a = write_locked_marker_pdf(work.path(), "a.pdf", 101, 51, "alpha-pw");
    let open = write_marker_pdf(work.path(), "open.pdf", 102, 52);
    let b = write_locked_marker_pdf(work.path(), "b.pdf", 103, 53, "bravo-pw");
    let owner_only = work.path().join("owner.pdf");
    std::fs::copy(fixture_path("owner-only.pdf"), &owner_only).unwrap();
    let (fx, first) = MergeFixture::run(vec![a, open, b, owner_only], work);

    // First run: a.pdf is the locked file; every row shows the same prompt naming it.
    assert_eq!(first.code, ErrorCode::NeedsPassword);
    assert_eq!(fx.awaiting(), vec![1]);
    assert!(fx
        .prompts()
        .iter()
        .all(|p| p.contains("'a.pdf' is protected")));

    // Password for a.pdf, entered from a different row: a opens, b.pdf now needs its own.
    let err = fx.unlock(3, "alpha-pw").unwrap_err();
    assert_eq!(err.code, ErrorCode::NeedsPassword, "{}", err.message);
    assert_eq!(fx.awaiting(), vec![3]);
    assert!(fx
        .prompts()
        .iter()
        .all(|p| p.contains("'b.pdf' is protected")));
    assert!(fx.secrets.lock().unwrap().contains(1));

    // Password for b.pdf: the merge completes in queue order and every secret is dropped.
    let out = fx.unlock(3, "bravo-pw").unwrap();
    assert!(fx.secrets.lock().unwrap().is_empty());
    assert!(fx.awaiting().is_empty());
    let merged = std::fs::read(&out).unwrap();
    let pages = pdf::probe_pdf(&merged).unwrap().page_count;
    let owner_pages = pdf::probe_pdf(&std::fs::read(fixture_path("owner-only.pdf")).unwrap())
        .unwrap()
        .page_count;
    assert_eq!(pages, 3 + owner_pages);
    assert_eq!(page_embedded_image_dims(&merged, 1), (101, 51));
    assert_eq!(page_embedded_image_dims(&merged, 2), (102, 52));
    assert_eq!(page_embedded_image_dims(&merged, 3), (103, 53));
    assert_eq!(dir_names(fx.out.path()).len(), 1);
}

#[test]
fn one_password_unlocks_every_file_that_shares_it() {
    let work = tempfile::tempdir().unwrap();
    let a = write_locked_marker_pdf(work.path(), "a.pdf", 101, 51, "same-pw");
    let open = write_marker_pdf(work.path(), "open.pdf", 102, 52);
    let b = write_locked_marker_pdf(work.path(), "b.pdf", 103, 53, "same-pw");
    let (fx, _) = MergeFixture::run(vec![a, open, b], work);
    let out = fx.unlock(1, "same-pw").unwrap();
    let merged = std::fs::read(&out).unwrap();
    assert_eq!(page_embedded_image_dims(&merged, 3), (103, 53));
    assert!(fx.secrets.lock().unwrap().is_empty());
}

#[test]
fn wrong_password_drops_only_that_files_password() {
    let work = tempfile::tempdir().unwrap();
    let a = write_locked_marker_pdf(work.path(), "a.pdf", 101, 51, "alpha-pw");
    let b = write_locked_marker_pdf(work.path(), "b.pdf", 103, 53, "bravo-pw");
    let (fx, _) = MergeFixture::run(vec![a, b], work);

    fx.unlock(1, "alpha-pw").unwrap_err();
    assert_eq!(fx.awaiting(), vec![2]);
    let err = fx.unlock(2, "not-bravo").unwrap_err();
    assert_eq!(err.code, ErrorCode::WrongPassword);
    assert!(err.message.contains("'b.pdf'"));
    // a.pdf's password is kept; the wrong one for b.pdf is gone; b.pdf is still awaited.
    let secrets = fx.secrets.lock().unwrap();
    assert!(secrets.contains(1) && !secrets.contains(2));
    drop(secrets);
    assert_eq!(fx.awaiting(), vec![2]);
    assert!(dir_names(fx.out.path()).is_empty());
}

#[test]
fn removing_or_clearing_jobs_drops_their_passwords() {
    let work = tempfile::tempdir().unwrap();
    let a = write_locked_marker_pdf(work.path(), "a.pdf", 101, 51, "alpha-pw");
    let b = write_locked_marker_pdf(work.path(), "b.pdf", 103, 53, "bravo-pw");
    let c = write_locked_marker_pdf(work.path(), "c.pdf", 104, 54, "charlie-pw");
    let (fx, _) = MergeFixture::run(vec![a, b, c], work);
    fx.unlock(1, "alpha-pw").unwrap_err();
    fx.unlock(2, "bravo-pw").unwrap_err();
    assert!(fx.secrets.lock().unwrap().contains(1));

    // Remove one job (as the remove handler does): only its password goes.
    {
        let mut store = fx.store.lock().unwrap();
        store.retain(|j| j.id != 1);
        prune_secrets(&store, &fx.secrets);
    }
    let secrets = fx.secrets.lock().unwrap();
    assert!(!secrets.contains(1) && secrets.contains(2));
    drop(secrets);

    // Clear all.
    {
        let mut store = fx.store.lock().unwrap();
        store.clear();
        prune_secrets(&store, &fx.secrets);
    }
    assert!(fx.secrets.lock().unwrap().is_empty());
}

#[test]
fn passwords_never_appear_in_debug_output_or_errors() {
    let work = tempfile::tempdir().unwrap();
    let a = write_locked_marker_pdf(work.path(), "a.pdf", 101, 51, "alpha-secret-pw");
    let b = write_locked_marker_pdf(work.path(), "b.pdf", 103, 53, "bravo-secret-pw");
    let (fx, _) = MergeFixture::run(vec![a, b], work);
    let err1 = fx.unlock(1, "alpha-secret-pw").unwrap_err();
    let err2 = fx.unlock(2, "wrong-secret-pw").unwrap_err();
    let shown = format!(
        "{:?} {:?} {} {} {:?} {:?}",
        err1,
        err2,
        err1,
        err2,
        fx.secrets.lock().unwrap(),
        fx.store.lock().unwrap()
    );
    for pw in ["alpha-secret-pw", "bravo-secret-pw", "wrong-secret-pw"] {
        assert!(!shown.contains(pw), "leaked {pw}");
    }
}

#[test]
fn password_unlock_merge_pdf_batch_rejects_incompatible_and_missing_members() {
    let dir_a = tempfile::tempdir().unwrap();
    let dir_b = tempfile::tempdir().unwrap();
    let req_a = JobRequest::new(
        ToolId::MergePdf,
        DesktopToolOptions::MergePdf,
        OutputDestination::Directory(dir_a.path().to_path_buf()),
    )
    .unwrap();
    let req_b = JobRequest::new(
        ToolId::MergePdf,
        DesktopToolOptions::MergePdf,
        OutputDestination::Directory(dir_b.path().to_path_buf()),
    )
    .unwrap();

    // 1. Incompatible batch member request fails cleanly, marks BOTH batch members Failed
    //    (neither stays stuck in NeedsPassword), and leaves unrelated jobs untouched.
    let store_incompat = Arc::new(Mutex::new(Vec::new()));
    let mut next_id = 1;
    let unrelated_req = JobRequest::new(
        ToolId::CompressPdf,
        DesktopToolOptions::CompressPdf,
        OutputDestination::NextToSource,
    )
    .unwrap();
    {
        let mut guard = store_incompat.lock().unwrap();
        enqueue_files(
            &mut guard,
            &mut next_id,
            vec![fixture_path("locked.pdf")],
            &req_a,
        );
        enqueue_files(
            &mut guard,
            &mut next_id,
            vec![fixture_path("locked.pdf")],
            &req_b,
        );
        enqueue_files(
            &mut guard,
            &mut next_id,
            vec![fixture_path("locked.pdf")],
            &unrelated_req,
        );
        for j in &mut guard[..2] {
            j.status = JobState::NeedsPassword;
            j.last_batch_member_ids = vec![1, 2].into();
        }
        guard[2].status = JobState::NeedsPassword;
    }

    let err = try_claim_password_unlock(&store_incompat, 1, None)
        .unwrap()
        .err()
        .expect("expected incompatible batch error");
    assert_eq!(err.code, ErrorCode::InvalidOption);
    {
        let guard = store_incompat.lock().unwrap();
        assert_eq!(guard[0].status, JobState::Rejected);
        assert!(guard[0].error.contains("incompatible"));
        assert_eq!(guard[1].status, JobState::Rejected);
        assert!(guard[1].error.contains("incompatible"));
        // Unrelated job 3 must stay untouched in NeedsPassword
        assert_eq!(guard[2].status, JobState::NeedsPassword);
        assert!(guard[2].error.is_empty());
    }

    // 2. Missing batch member fails cleanly, updates remaining member, and writes no file
    let store_missing = Arc::new(Mutex::new(Vec::new()));
    let mut next_id_2 = 1;
    {
        let mut guard = store_missing.lock().unwrap();
        enqueue_files(
            &mut guard,
            &mut next_id_2,
            vec![fixture_path("locked.pdf"), fixture_path("locked.pdf")],
            &req_a,
        );
        for j in guard.iter_mut() {
            j.status = JobState::NeedsPassword;
            j.last_batch_member_ids = vec![1, 2].into();
        }
        guard.retain(|j| j.id != 2);
    }

    let missing_err = try_claim_password_unlock(&store_missing, 1, None)
        .unwrap()
        .err()
        .expect("expected missing member error");
    assert_eq!(missing_err.code, ErrorCode::InvalidOption);
    {
        let guard = store_missing.lock().unwrap();
        assert_eq!(guard[0].status, JobState::Rejected);
        assert!(
            guard[0].error.contains("missing") || guard[0].error.contains("removed"),
            "unexpected error: {}",
            guard[0].error
        );
    }
    assert!(std::fs::read_dir(dir_a.path()).unwrap().next().is_none());

    // 3. Password unlock refuses targets not in NeedsPassword without mutating their status
    for non_unlock_status in [
        JobState::Queued,
        JobState::Running,
        JobState::Saved,
        JobState::Failed,
    ] {
        let store_state = Arc::new(Mutex::new(Vec::new()));
        let mut next_id_3 = 1;
        {
            let mut guard = store_state.lock().unwrap();
            enqueue_files(
                &mut guard,
                &mut next_id_3,
                vec![fixture_path("locked.pdf")],
                &unrelated_req,
            );
            guard[0].status = non_unlock_status;
        }
        let status_err = try_claim_password_unlock(&store_state, 1, None)
            .unwrap()
            .err()
            .expect("expected invalid unlock state error");
        assert_eq!(status_err.code, ErrorCode::InvalidOption);
        assert_eq!(store_state.lock().unwrap()[0].status, non_unlock_status);
    }
}

#[test]
fn desktop_execution_paths_enforce_preflight_before_writing_outputs() {
    let out_dir = tempfile::tempdir().unwrap();
    let missing = out_dir.path().join("missing.png");
    let dest = OutputDestination::Directory(out_dir.path().to_path_buf());

    // 1. Single-file image tool rejects HEIC and missing file via preflight
    let conv_req = JobRequest::new(
        ToolId::ConvertImage,
        DesktopToolOptions::ConvertImage {
            target: Format::Jpeg,
            quality: 85,
        },
        dest.clone(),
    )
    .unwrap();
    let mut store = Vec::new();
    let mut next_id = 1;
    enqueue_files(
        &mut store,
        &mut next_id,
        vec![fixture_path("plain.heic"), missing.clone()],
        &conv_req,
    );
    assert_eq!(
        process_job(&store[0]).unwrap_err().code,
        ErrorCode::UnsupportedFormat
    );
    let miss_err = process_job(&store[1]).unwrap_err();
    assert_eq!(miss_err.code, ErrorCode::DamagedFile);
    assert!(miss_err.message.contains("could not be found"));

    // 2. PDF tool rejects empty file and wrong-format PNG via preflight
    let compress_req = JobRequest::new(
        ToolId::CompressPdf,
        DesktopToolOptions::CompressPdf,
        dest.clone(),
    )
    .unwrap();
    enqueue_files(
        &mut store,
        &mut next_id,
        vec![fixture_path("empty.heic"), fixture_path("plain.png")],
        &compress_req,
    );
    assert_eq!(
        process_job(&store[2]).unwrap_err().code,
        ErrorCode::EmptyFile
    );
    assert_eq!(
        process_job(&store[3]).unwrap_err().code,
        ErrorCode::UnsupportedFormat
    );

    // 3. merge-pdf batch with one valid PDF and one unsupported PNG fails without writing output
    let merge_req =
        JobRequest::new(ToolId::MergePdf, DesktopToolOptions::MergePdf, dest.clone()).unwrap();
    let mut merge_store = Vec::new();
    enqueue_files(
        &mut merge_store,
        &mut next_id,
        vec![fixture_path("plain.pdf"), fixture_path("plain.png")],
        &merge_req,
    );
    assert_eq!(
        execute_batch_merge_pdf(&merge_store, &merge_req)
            .unwrap_err()
            .code,
        ErrorCode::UnsupportedFormat
    );

    // 4. images-to-pdf batch with one valid PNG and one missing image fails cleanly
    let imgs_req = JobRequest::new(
        ToolId::ImagesToPdf,
        DesktopToolOptions::ImagesToPdf {
            dpi: 150.0,
            quality: 85,
        },
        dest.clone(),
    )
    .unwrap();
    let mut img_store = Vec::new();
    enqueue_files(
        &mut img_store,
        &mut next_id,
        vec![fixture_path("plain.png"), missing],
        &imgs_req,
    );
    assert_eq!(
        execute_batch_images_to_pdf(&img_store, &imgs_req)
            .unwrap_err()
            .code,
        ErrorCode::DamagedFile
    );

    // 5. Audio tool rejects non-audio file via preflight before spawning FFmpeg
    let audio_req = JobRequest::new(
        ToolId::ConvertAudio,
        DesktopToolOptions::ConvertAudio {
            target: Format::Mp3,
            bitrate_kbps: Some(192),
        },
        dest,
    )
    .unwrap();
    let mut audio_store = Vec::new();
    enqueue_files(
        &mut audio_store,
        &mut next_id,
        vec![fixture_path("plain.pdf")],
        &audio_req,
    );
    assert_eq!(
        process_job(&audio_store[0]).unwrap_err().code,
        ErrorCode::UnsupportedFormat
    );

    // Zero files were written to out_dir across all failed preflights
    assert!(std::fs::read_dir(out_dir.path()).unwrap().next().is_none());
}
