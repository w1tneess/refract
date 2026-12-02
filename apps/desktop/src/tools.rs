//! Manifest-driven tool execution: preflight, engine dispatch, output verification and saving.

use crate::pipeline::preflight::{preflight_inputs_with_passwords, PdfPasswords};
use crate::pipeline::runner::RunCtx;
use crate::pipeline::verify::{self, Expect};
use crate::pipeline::{DesktopToolOptions, JobRequest};
use refract_core::error::{ErrorCode, RefractError};
use refract_core::format::Format;
use refract_core::naming;
use refract_engine::pdf::SecretPassword;
use refract_engine::{audio, image, pdf, persist, render};
use std::collections::HashSet;
use std::path::{Path, PathBuf};

use crate::jobs::JobRecord;

pub(crate) fn format_primary_extension(fmt: Format) -> &'static str {
    fmt.primary_extension()
}

pub(crate) fn to_refract_err(e: std::io::Error) -> refract_core::error::RefractError {
    refract_core::error::RefractError::with_details(
        refract_core::error::ErrorCode::EngineFailed,
        "I/O error",
        e.to_string(),
    )
}

pub(crate) fn input_file_name(job: &JobRecord) -> String {
    job.input_path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "file".to_string())
}

/// Canonical manifest output name for `job`'s single output (e.g. `photo (converted).png`).
pub(crate) fn output_file_name(job: &JobRecord, extension: &str) -> String {
    naming::output_name_for_tool(
        job.request.tool(),
        &input_file_name(job),
        extension,
        &mut HashSet::new(),
    )
}

pub(crate) fn output_dir(job: &JobRecord) -> PathBuf {
    job.request
        .destination()
        .resolve_parent(&job.input_path)
        .to_path_buf()
}

/// Check every output against its expectation, then save them all together or none.
/// Names are numbered if taken; nothing is ever overwritten. Returns saved paths in order.
/// This is the only path by which Desktop saves image and PDF outputs. Reports `Verifying` first;
/// a cancel before or during the save leaves no output (the commit rolls back what it moved).
pub(crate) fn save_checked_outputs(
    job: &JobRecord,
    outputs: &[(String, &[u8])],
    expects: &[Expect],
    ctx: &RunCtx<'_>,
) -> Result<Vec<PathBuf>, RefractError> {
    ctx.begin_verify()?;
    let bytes: Vec<&[u8]> = outputs.iter().map(|(_, b)| *b).collect();
    verify::verify_all(&bytes, expects)?;
    let mut batch = persist::StagedOutputBatch::new(&output_dir(job));
    for (name, bytes) in outputs {
        batch.stage(name, bytes)?;
    }
    batch.commit(ctx.cancel)
}

/// Check and save one output under the canonical manifest name.
pub(crate) fn save_single_output(
    job: &JobRecord,
    extension: &str,
    bytes: &[u8],
    expect: Expect,
    ctx: &RunCtx<'_>,
) -> Result<PathBuf, RefractError> {
    let name = output_file_name(job, extension);
    let mut saved = save_checked_outputs(job, &[(name, bytes)], &[expect], ctx)?;
    Ok(saved.remove(0))
}

/// Preflight every input, then report `Running` (or stop if the run was canceled meanwhile).
/// All execution paths go through here, so the stage is reported in exactly one place.
pub(crate) fn preflight_then_work(
    request: &JobRequest,
    paths: &[&Path],
    passwords: PdfPasswords<'_>,
    ctx: &RunCtx<'_>,
) -> Result<crate::pipeline::preflight::PreflightReport, RefractError> {
    ctx.cancel.check()?;
    let result = preflight_inputs_with_passwords(request, paths, passwords);
    // A cancel during preflight wins over whatever it found (e.g. a password prompt).
    ctx.cancel.check()?;
    let report = result?;
    ctx.begin_work()?;
    Ok(report)
}

pub(crate) fn single_password(password: Option<&str>) -> PdfPasswords<'_> {
    PdfPasswords {
        all: password,
        ..Default::default()
    }
}

pub(crate) fn ensure_batch_compatible(
    jobs: &[JobRecord],
    request: &JobRequest,
) -> Result<(), RefractError> {
    if jobs.is_empty() {
        return Err(RefractError::new(
            ErrorCode::InvalidOption,
            "Batch job has no input files.",
        ));
    }
    if jobs
        .iter()
        .any(|job| !request.is_batch_compatible_with(&job.request))
    {
        return Err(RefractError::new(
            ErrorCode::InvalidOption,
            "Cannot combine jobs with incompatible options or output destinations.",
        ));
    }
    Ok(())
}

/// Merge `jobs` in order. Each locked file is opened with exactly the password preflight found
/// for it (its own, or another one entered for the batch); open files get no password at all.
pub(crate) fn execute_batch_merge_pdf_with_passwords(
    jobs: &[JobRecord],
    request: &JobRequest,
    passwords: PdfPasswords<'_>,
    ctx: &RunCtx<'_>,
) -> Result<PathBuf, RefractError> {
    ensure_batch_compatible(jobs, request)?;
    let paths: Vec<&Path> = jobs.iter().map(|j| j.input_path.as_path()).collect();
    let report = preflight_then_work(request, &paths, passwords, ctx)?;
    let inputs: Vec<(Vec<u8>, u32, Option<&str>)> = report
        .inputs
        .into_iter()
        .enumerate()
        .map(|(i, input)| {
            let password = passwords.for_source(i, input.unlocked_with);
            pdf_input_bytes_and_pages(input).map(|(bytes, pages)| (bytes, pages, password))
        })
        .collect::<Result<_, _>>()?;
    let total_pages: u32 = inputs.iter().map(|(_, pages, _)| pages).sum();
    let merge_inputs: Vec<pdf::PdfMergeInput<'_>> = inputs
        .iter()
        .map(|(bytes, _, password)| pdf::PdfMergeInput {
            bytes,
            password: *password,
        })
        .collect();
    let out_bytes = pdf::merge_pdfs_with_inputs(&merge_inputs, ctx.cancel)?;
    // Name comes from the first recorded member; destination is shared (checked by ensure_batch_compatible).
    save_single_output(
        &jobs[0],
        "pdf",
        &out_bytes,
        Expect::format(Format::Pdf).pages(total_pages),
        ctx,
    )
}

pub(crate) fn execute_batch_merge_pdf_in(
    jobs: &[JobRecord],
    request: &JobRequest,
    ctx: &RunCtx<'_>,
) -> Result<PathBuf, RefractError> {
    execute_batch_merge_pdf_with_passwords(jobs, request, PdfPasswords::default(), ctx)
}

pub(crate) fn execute_batch_images_to_pdf_in(
    jobs: &[JobRecord],
    request: &JobRequest,
    ctx: &RunCtx<'_>,
) -> Result<PathBuf, RefractError> {
    ensure_batch_compatible(jobs, request)?;
    let DesktopToolOptions::ImagesToPdf { dpi, quality } = *request.options() else {
        return Err(RefractError::new(
            ErrorCode::InvalidOption,
            "Expected ImagesToPdf options for batch compilation.",
        ));
    };
    let paths: Vec<&Path> = jobs.iter().map(|j| j.input_path.as_path()).collect();
    preflight_then_work(request, &paths, PdfPasswords::default(), ctx)?;
    let buffers: Vec<Vec<u8>> = jobs
        .iter()
        .map(|j| std::fs::read(&j.input_path).map_err(to_refract_err))
        .collect::<Result<_, _>>()?;
    let out_bytes =
        pdf::images_to_pdf_with_options(&buffers, pdf::PdfPageSize::Fit, dpi, quality, ctx.cancel)?;
    let pages = u32::try_from(buffers.len()).unwrap_or(u32::MAX);
    save_single_output(
        &jobs[0],
        "pdf",
        &out_bytes,
        Expect::format(Format::Pdf).pages(pages),
        ctx,
    )
}

pub(crate) fn render_or_extract_pdf_images(
    job: &JobRecord,
    bytes: &[u8],
    page_count: u32,
    target: Format,
    dpi: u32,
    password: Option<&str>,
    ctx: &RunCtx<'_>,
) -> Result<PathBuf, RefractError> {
    let format = format_primary_extension(target);
    let input_name = input_file_name(job);
    let stem = naming::stem_of(&input_name);

    // Entry names follow the manifest's pdf-to-images `entryTemplate` (`{name}-p{page}.{ext}`).
    let (outputs, expects): (Vec<(String, Vec<u8>)>, Vec<Expect>) =
        match render::render_pdf_to_images_with_password_cancellable(
            bytes, password, dpi, format, ctx.cancel,
        ) {
            Ok(pages) => {
                let outputs: Vec<(String, Vec<u8>)> = pages
                    .into_iter()
                    .map(|(page_num, page_bytes, ext)| {
                        (format!("{}-p{}.{}", stem, page_num, ext), page_bytes)
                    })
                    .collect();
                // Rendering produces one image per page, in the requested format.
                (outputs, vec![Expect::format(target); page_count as usize])
            }
            Err(render_err) => {
                // Extract embedded images only when no rasterizer is installed; a renderer that
                // fails must not be reported as a successful extraction.
                if render_err.code != ErrorCode::MissingDependency {
                    return Err(render_err);
                }
                let embedded =
                    pdf::extract_embedded_images_with_password(bytes, password, ctx.cancel)?;
                if embedded.is_empty() {
                    return Err(render_err);
                }
                let expects = vec![Expect::extracted_image(); embedded.len()];
                let outputs = embedded
                    .into_iter()
                    .map(|img| {
                        (
                            format!("{}-p{}.{}", stem, img.page, img.extension),
                            img.bytes,
                        )
                    })
                    .collect();
                (outputs, expects)
            }
        };

    let refs: Vec<(String, &[u8])> = outputs
        .iter()
        .map(|(name, b)| (name.clone(), b.as_slice()))
        .collect();
    let mut saved = save_checked_outputs(job, &refs, &expects, ctx)?;
    Ok(saved.remove(0))
}

/// Check and save every split part together (`{name}-p{range}.pdf`, the manifest
/// `entryTemplate`), or none. Each part must have its range's page count.
pub(crate) fn save_split_parts(
    job: &JobRecord,
    ranges: &str,
    page_count: u32,
    parts: Vec<(String, Vec<u8>)>,
    ctx: &RunCtx<'_>,
) -> Result<PathBuf, RefractError> {
    let expects: Vec<Expect> = pdf::parse_ranges(ranges, page_count)?
        .iter()
        .map(|range| Expect::format(Format::Pdf).pages(range.len() as u32))
        .collect();
    let input_name = input_file_name(job);
    let stem = naming::stem_of(&input_name);
    let refs: Vec<(String, &[u8])> = parts
        .iter()
        .map(|(label, b)| (format!("{}-{}.pdf", stem, label), b.as_slice()))
        .collect();
    let saved = save_checked_outputs(job, &refs, &expects, ctx)?;
    Ok(saved
        .into_iter()
        .last()
        .expect("commit never returns an empty list"))
}

pub(crate) fn pdf_input_bytes_and_pages(
    input: crate::pipeline::preflight::ValidatedInput,
) -> Result<(Vec<u8>, u32), RefractError> {
    match (input.pdf_bytes, input.page_count) {
        (Some(bytes), Some(pages)) => Ok((bytes, pages)),
        _ => Err(RefractError::new(
            ErrorCode::DamagedFile,
            "PDF input bytes were unavailable after preflight.",
        )),
    }
}

pub(crate) fn take_preflight_pdf(
    mut report: crate::pipeline::preflight::PreflightReport,
) -> Result<(Vec<u8>, u32), RefractError> {
    let input = report.inputs.pop().ok_or_else(|| {
        RefractError::new(
            ErrorCode::DamagedFile,
            "PDF input bytes were unavailable after preflight.",
        )
    })?;
    pdf_input_bytes_and_pages(input)
}

pub(crate) fn process_job_in(job: &JobRecord, ctx: &RunCtx<'_>) -> Result<PathBuf, RefractError> {
    match job.request.options() {
        DesktopToolOptions::ImagesToPdf { .. } => {
            return execute_batch_images_to_pdf_in(std::slice::from_ref(job), &job.request, ctx);
        }
        DesktopToolOptions::MergePdf => {
            return Err(RefractError::new(
                ErrorCode::InvalidOption,
                "Merge PDF needs at least 2 compatible PDF files with the same output destination.",
            ));
        }
        _ => {}
    }

    let report = preflight_then_work(
        &job.request,
        &[job.input_path.as_path()],
        PdfPasswords::default(),
        ctx,
    )?;
    let detected_format = report.inputs[0].format;
    let cancel = ctx.cancel;

    match job.request.options() {
        DesktopToolOptions::ConvertImage { target, quality } => {
            let bytes = std::fs::read(&job.input_path).map_err(to_refract_err)?;
            // Displayed size (EXIF orientation applied), which the converted image keeps.
            let (w, h) = image::probe_dimensions(&bytes)?;
            let out_bytes =
                image::convert_image_cancellable(&bytes, *target, Some(*quality), cancel)?;
            save_single_output(
                job,
                format_primary_extension(*target),
                &out_bytes,
                Expect::format(*target).dimensions(w, h),
                ctx,
            )
        }
        DesktopToolOptions::CompressImage { target_kb } => {
            let bytes = std::fs::read(&job.input_path).map_err(to_refract_err)?;
            let out_bytes = image::compress_image_cancellable(&bytes, *target_kb, cancel)?;
            // The engine may scale the image down to reach the target, so only size is fixed.
            let max_bytes = u64::from(*target_kb) * 1024;
            save_single_output(
                job,
                "jpg",
                &out_bytes,
                Expect::format(Format::Jpeg).max_bytes(max_bytes),
                ctx,
            )
        }
        opts @ DesktopToolOptions::ResizeImage { .. } => {
            let engine_opts = opts.as_engine_resize_options().ok_or_else(|| {
                RefractError::new(ErrorCode::InvalidOption, "Invalid resize options.")
            })?;
            let bytes = std::fs::read(&job.input_path).map_err(to_refract_err)?;
            let (src_w, src_h) = image::probe_dimensions(&bytes)?;
            let (w, h) = image::resolve_resize_dimensions(src_w, src_h, &engine_opts)?;
            let (out_bytes, out_fmt) =
                image::resize_image_with_options_cancellable(&bytes, &engine_opts, cancel)?;
            save_single_output(
                job,
                format_primary_extension(out_fmt),
                &out_bytes,
                Expect::format(out_fmt).dimensions(w, h),
                ctx,
            )
        }
        DesktopToolOptions::PdfToImages { target, dpi } => {
            let (bytes, pages) = take_preflight_pdf(report)?;
            render_or_extract_pdf_images(job, &bytes, pages, *target, *dpi, None, ctx)
        }
        DesktopToolOptions::CompressPdf => {
            let (bytes, pages) = take_preflight_pdf(report)?;
            let out_bytes = pdf::compress_pdf_cancellable(&bytes, None, cancel)?;
            save_single_output(
                job,
                "pdf",
                &out_bytes,
                Expect::format(Format::Pdf).pages(pages),
                ctx,
            )
        }
        DesktopToolOptions::SplitPdf { ranges } => {
            let (bytes, pages) = take_preflight_pdf(report)?;
            let parts = pdf::split_pdf_with_password(&bytes, ranges, None, cancel)?;
            save_split_parts(job, ranges, pages, parts, ctx)
        }
        DesktopToolOptions::ReorderPdf { order } => {
            let (bytes, pages) = take_preflight_pdf(report)?;
            let out_bytes = pdf::reorder_pdf_with_password(&bytes, order, None, cancel)?;
            save_single_output(
                job,
                "pdf",
                &out_bytes,
                Expect::format(Format::Pdf).pages(pages),
                ctx,
            )
        }
        DesktopToolOptions::ConvertAudio {
            target,
            bitrate_kbps,
        } => {
            let dir = output_dir(job);
            let name = output_file_name(job, format_primary_extension(*target));
            // FFmpeg may convert inputs ffprobe can't measure: then the length check is skipped and
            // only the type checks run. A cancel during the probe still stops the job.
            let input_secs = match audio::probe_duration_cancellable(&job.input_path, cancel) {
                Ok(secs) => Some(secs),
                Err(e) if e.code.is_cancellation() => return Err(e),
                Err(_) => None,
            };
            let mut expect = Expect::format(*target);
            if let Some(secs) = input_secs {
                expect = expect.duration(secs);
            }
            let probe_with_cancel = |p: &Path| audio::probe_duration_cancellable(p, cancel);
            let probe: verify::DurationProbe = &probe_with_cancel;
            let check = |out: &Path| {
                ctx.begin_verify()?;
                verify::verify_audio_file(out, &expect, input_secs.is_some().then_some(probe))
            };
            audio::convert_audio_to(
                &job.input_path,
                audio::AudioOutput::Unique {
                    dir: &dir,
                    name: &name,
                },
                *target,
                *bitrate_kbps,
                cancel,
                &check,
            )
        }
        DesktopToolOptions::TrimAudio {
            start_secs,
            end,
            bitrate_kbps,
        } => {
            let dir = output_dir(job);
            let name = output_file_name(job, format_primary_extension(detected_format));
            let start_arg = start_secs.to_string();
            let end_arg = end.to_engine_arg();
            // Same range resolution the engine uses, so "end of file" means the same length.
            let range = audio::resolve_trim_range(
                Some(start_arg.as_str()),
                end_arg.as_deref(),
                audio::probe_duration_cancellable(&job.input_path, cancel)?,
            )?;
            let expect = Expect::format(detected_format).duration(range.expected_duration_secs);
            let probe_with_cancel = |p: &Path| audio::probe_duration_cancellable(p, cancel);
            let probe: verify::DurationProbe = &probe_with_cancel;
            let check = |out: &Path| {
                ctx.begin_verify()?;
                verify::verify_audio_file(out, &expect, Some(probe))
            };
            audio::trim_audio_to(
                &job.input_path,
                audio::AudioOutput::Unique {
                    dir: &dir,
                    name: &name,
                },
                Some(start_arg.as_str()),
                end_arg.as_deref(),
                Some(*bitrate_kbps),
                cancel,
                &check,
            )
        }
        DesktopToolOptions::ImagesToPdf { .. } | DesktopToolOptions::MergePdf => unreachable!(),
    }
}

pub(crate) fn process_job_with_password_in(
    job: &JobRecord,
    password: &SecretPassword,
    ctx: &RunCtx<'_>,
) -> Result<PathBuf, RefractError> {
    let password = password.as_str();
    match job.request.options() {
        DesktopToolOptions::MergePdf => {
            return Err(RefractError::new(
                ErrorCode::InvalidOption,
                "Merge PDF unlock requires the complete recorded batch.",
            ));
        }
        DesktopToolOptions::CompressPdf
        | DesktopToolOptions::PdfToImages { .. }
        | DesktopToolOptions::SplitPdf { .. }
        | DesktopToolOptions::ReorderPdf { .. } => {}
        _ => {
            return Err(RefractError::new(
                ErrorCode::UnsupportedFormat,
                "Password not needed for this tool",
            ));
        }
    }

    let report = preflight_then_work(
        &job.request,
        &[job.input_path.as_path()],
        single_password(Some(password)),
        ctx,
    )?;
    let (bytes, pages) = take_preflight_pdf(report)?;
    let same_pages = Expect::format(Format::Pdf).pages(pages);
    let cancel = ctx.cancel;

    match job.request.options() {
        DesktopToolOptions::CompressPdf => {
            let out_bytes = pdf::compress_pdf_cancellable(&bytes, Some(password), cancel)?;
            save_single_output(job, "pdf", &out_bytes, same_pages, ctx)
        }
        DesktopToolOptions::PdfToImages { target, dpi } => {
            render_or_extract_pdf_images(job, &bytes, pages, *target, *dpi, Some(password), ctx)
        }
        DesktopToolOptions::SplitPdf { ranges } => {
            let parts = pdf::split_pdf_with_password(&bytes, ranges, Some(password), cancel)?;
            save_split_parts(job, ranges, pages, parts, ctx)
        }
        DesktopToolOptions::ReorderPdf { order } => {
            let out_bytes = pdf::reorder_pdf_with_password(&bytes, order, Some(password), cancel)?;
            save_single_output(job, "pdf", &out_bytes, same_pages, ctx)
        }
        _ => unreachable!(),
    }
}

/// Test helpers: run without a store, a cancel request or stage reporting.
#[cfg(test)]
pub(crate) fn process_job(job: &JobRecord) -> Result<PathBuf, RefractError> {
    let cancel = refract_core::cancel::CancelToken::none();
    process_job_in(job, &RunCtx::new(&cancel, &|_| {}))
}

#[cfg(test)]
pub(crate) fn process_job_with_password(
    job: &JobRecord,
    password: &SecretPassword,
) -> Result<PathBuf, RefractError> {
    let cancel = refract_core::cancel::CancelToken::none();
    process_job_with_password_in(job, password, &RunCtx::new(&cancel, &|_| {}))
}

#[cfg(test)]
pub(crate) fn execute_batch_merge_pdf(
    jobs: &[JobRecord],
    request: &JobRequest,
) -> Result<PathBuf, RefractError> {
    let cancel = refract_core::cancel::CancelToken::none();
    execute_batch_merge_pdf_in(jobs, request, &RunCtx::new(&cancel, &|_| {}))
}

#[cfg(test)]
pub(crate) fn execute_batch_images_to_pdf(
    jobs: &[JobRecord],
    request: &JobRequest,
) -> Result<PathBuf, RefractError> {
    let cancel = refract_core::cancel::CancelToken::none();
    execute_batch_images_to_pdf_in(jobs, request, &RunCtx::new(&cancel, &|_| {}))
}
