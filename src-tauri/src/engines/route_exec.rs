//! Wave A: atomic execution of a planned multi-hop conversion chain.
//!
//! A chain is the ordered list of output-format tokens returned by
//! `core::policy::planned_conversion_hops`: every token is one executable hop and
//! the final token is the requested target. Each hop runs through the existing
//! per-unit dispatcher ([`super::convert_standard_unit_with_target`] via the
//! caller's closure) in its own subdirectory of the job staging folder, so fixed
//! engine filenames (`output.pdf`, `extracted/`, ...) cannot collide between hops.
//!
//! Rules enforced here:
//!
//! - the original source is only ever read: every hop writes inside its own dir;
//! - an intermediate result must be exactly one regular file that lives inside
//!   that hop's directory (multi-artifact, directory and out-of-staging results
//!   are refused, never silently picked from);
//! - cancellation is checked before every hop and right after it, so a cancel
//!   during hop N never starts hop N+1;
//! - a failure names the hop and the total (`hop 2/3 (PDF → DOCX) failed: ...`).
//!
//! Nothing is published here. The caller commits the returned final outputs with
//! the usual naming rules ([`crate::core::staging::JobStaging::commit_all`]), so a
//! failed chain leaves the destination folder untouched and the job staging
//! directory is removed by [`JobStaging`]'s `Drop`.

use super::{validate_output, EngineError};
use crate::core::policy::ext_lower;
use crate::core::staging::JobStaging;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

/// The minimal staging surface a conversion unit needs: a private directory and
/// fixed filenames inside it.
///
/// Implemented by [`JobStaging`] for a normal conversion and by [`HopStaging`]
/// for one hop of a chain, so the dispatcher is shared instead of duplicated.
pub trait StagingArea {
    fn dir(&self) -> &Path;
    fn staged_path(&self, filename: &str) -> PathBuf;
}

impl StagingArea for JobStaging {
    fn dir(&self) -> &Path {
        JobStaging::dir(self)
    }

    fn staged_path(&self, filename: &str) -> PathBuf {
        JobStaging::staged_path(self, filename)
    }
}

/// One hop's private subdirectory of the job staging folder. Plain directory,
/// no extra cleanup owner: the parent [`JobStaging`] removes the whole tree.
pub struct HopStaging {
    dir: PathBuf,
}

impl HopStaging {
    pub fn new(dir: PathBuf) -> Self {
        Self { dir }
    }
}

impl StagingArea for HopStaging {
    fn dir(&self) -> &Path {
        &self.dir
    }

    fn staged_path(&self, filename: &str) -> PathBuf {
        self.dir.join(filename)
    }
}

/// Where a hop sits in the chain: `index` is zero-based, `total` is the chain length.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HopPosition {
    pub index: usize,
    pub total: usize,
}

impl HopPosition {
    pub fn is_final(&self) -> bool {
        self.index + 1 == self.total
    }

    /// `1/3`, `2/3`, ... for error messages and logs.
    pub fn label(&self) -> String {
        format!("{}/{}", self.index + 1, self.total)
    }
}

fn hop_dir_name(position: HopPosition, format: &str) -> String {
    let token: String = format
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() {
                c.to_ascii_lowercase()
            } else {
                '_'
            }
        })
        .collect();
    let token = token.trim_matches('_');
    if token.is_empty() {
        format!("hop-{:02}", position.index + 1)
    } else {
        format!("hop-{:02}-{token}", position.index + 1)
    }
}

fn labelled(position: HopPosition, from: &str, to: &str, err: EngineError) -> EngineError {
    if err.is_cancelled() {
        return EngineError::Cancelled;
    }
    EngineError::ConversionFailed(format!(
        "Route hop {} ({from} → {to}) failed: {err}",
        position.label()
    ))
}

/// Runs `chain` hop by hop, returning the final hop's outputs (still inside the
/// staging directory). `run_hop` is the existing dispatcher for a single hop:
/// it receives the hop source, the hop format token, a staging handle rooted at
/// that hop's private directory and a progress callback already scaled to the
/// whole chain.
pub fn run_chain<F>(
    source: &Path,
    chain: &[String],
    staging: &JobStaging,
    cancel: &Arc<AtomicBool>,
    unit_progress: &dyn Fn(u8),
    mut run_hop: F,
) -> Result<Vec<PathBuf>, EngineError>
where
    F: FnMut(
        &Path,
        &str,
        &HopStaging,
        &dyn Fn(u8),
        HopPosition,
    ) -> Result<Vec<PathBuf>, EngineError>,
{
    if chain.is_empty() {
        return Err(EngineError::ConversionFailed(
            "Planned route is empty".to_string(),
        ));
    }

    let total = chain.len();
    let mut current_source = source.to_path_buf();

    for (index, format) in chain.iter().enumerate() {
        let position = HopPosition { index, total };
        if cancel.load(Ordering::Relaxed) {
            return Err(EngineError::Cancelled);
        }

        let hop_dir = staging.staged_path(&hop_dir_name(position, format));
        std::fs::create_dir_all(&hop_dir)?;
        let hop_staging = HopStaging::new(hop_dir);

        let hop_progress = |pct: u8| {
            let pct = pct.min(100) as f64;
            let overall = ((index as f64) + pct / 100.0) / (total as f64) * 100.0;
            unit_progress(overall.round().clamp(0.0, 99.0) as u8);
        };

        let from = ext_lower(&current_source);
        let outputs = run_hop(
            &current_source,
            format,
            &hop_staging,
            &hop_progress,
            position,
        )
        .map_err(|err| labelled(position, &from, format, err))?;

        if cancel.load(Ordering::Relaxed) {
            return Err(EngineError::Cancelled);
        }

        if outputs.is_empty() {
            return Err(labelled(
                position,
                &from,
                format,
                EngineError::ConversionFailed("engine produced zero output files".to_string()),
            ));
        }

        if !position.is_final() {
            if outputs.len() > 1 {
                return Err(labelled(
                    position,
                    &from,
                    format,
                    EngineError::ConversionFailed(format!(
                        "refusing a multi-artifact intermediate ({} files); a bridge hop must produce exactly one file",
                        outputs.len()
                    )),
                ));
            }
            let intermediate = &outputs[0];
            let meta = std::fs::metadata(intermediate).map_err(|err| {
                labelled(
                    position,
                    &from,
                    format,
                    EngineError::ConversionFailed(format!(
                        "intermediate `{}` is not readable: {err}",
                        intermediate.display()
                    )),
                )
            })?;
            if !meta.is_file() {
                return Err(labelled(
                    position,
                    &from,
                    format,
                    EngineError::ConversionFailed(format!(
                        "refusing a non-file intermediate `{}`",
                        intermediate.display()
                    )),
                ));
            }
            if !intermediate.starts_with(hop_staging.dir()) {
                return Err(labelled(
                    position,
                    &from,
                    format,
                    EngineError::ConversionFailed(format!(
                        "intermediate `{}` escaped its hop staging directory",
                        intermediate.display()
                    )),
                ));
            }
            validate_output(intermediate, format)
                .map_err(|err| labelled(position, &from, format, err))?;
            current_source = intermediate.clone();
        } else {
            for output in &outputs {
                validate_output(output, format)
                    .map_err(|err| labelled(position, &from, format, err))?;
            }
            if cancel.load(Ordering::Relaxed) {
                return Err(EngineError::Cancelled);
            }
            return Ok(outputs);
        }
    }

    // The loop always returns on the final hop; reaching here means the chain was
    // empty, which is rejected above.
    Err(EngineError::ConversionFailed(
        "Planned route produced no final output".to_string(),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;
    use std::fs;
    use tempfile::tempdir;

    fn pdf_bytes(label: &str) -> Vec<u8> {
        format!("%PDF-1.4\n{label}\n%%EOF\n").into_bytes()
    }

    fn chain(tokens: &[&str]) -> Vec<String> {
        tokens.iter().map(|t| t.to_string()).collect()
    }

    /// The 2-hop chain keeps fixed engine filenames apart: each hop writes
    /// `output.<ext>` in its own directory and the next hop reads the previous
    /// hop's file, which is still there.
    #[test]
    fn hop_directories_keep_fixed_filenames_apart() {
        let dir = tempdir().unwrap();
        let source = dir.path().join("book.epub");
        fs::write(&source, b"original").unwrap();
        let cancel = Arc::new(AtomicBool::new(false));
        let staging = JobStaging::create(dir.path()).unwrap();

        let seen = Cell::new(Vec::<PathBuf>::new());
        let outputs = run_chain(
            &source,
            &chain(&["PDF", "TXT"]),
            &staging,
            &cancel,
            &|_| {},
            |input, format, hop_staging, _progress, position| {
                assert_eq!(position.total, 2);
                if position.is_final() {
                    assert_eq!(format, "TXT");
                    assert!(
                        fs::read(input).unwrap().starts_with(b"%PDF-"),
                        "hop 2 must read hop 1's PDF, not the original"
                    );
                }
                let out = hop_staging.staged_path(&format!(
                    "output.{}",
                    crate::core::naming::format_extension(format)
                ));
                if format == "PDF" {
                    fs::write(&out, pdf_bytes("hop one")).unwrap();
                } else {
                    fs::write(&out, b"hop two text").unwrap();
                }
                seen.set([seen.take(), vec![out.clone()]].concat());
                Ok(vec![out])
            },
        )
        .unwrap();

        assert_eq!(outputs.len(), 1);
        assert!(outputs[0].ends_with("output.txt"));
        // Both hop outputs coexist: no fixed filename was overwritten.
        let seen = seen.take();
        assert_eq!(seen.len(), 2);
        assert!(seen[0].is_file(), "hop 1 output must survive hop 2");
        assert!(seen[1].is_file());
        assert_ne!(
            seen[0].parent(),
            seen[1].parent(),
            "hops must not share a dir"
        );
        assert_eq!(fs::read(&source).unwrap(), b"original");
        staging.cleanup().unwrap();
    }

    /// A failure in the second hop publishes nothing and removes the job staging
    /// directory; the original source is untouched.
    #[test]
    fn second_hop_failure_cleans_staging_without_publishing() {
        let dir = tempdir().unwrap();
        let source = dir.path().join("book.epub");
        fs::write(&source, b"original").unwrap();
        let cancel = Arc::new(AtomicBool::new(false));

        let staging_path;
        let result = {
            let staging = JobStaging::create(dir.path()).unwrap();
            staging_path = staging.dir().to_path_buf();
            run_chain(
                &source,
                &chain(&["PDF", "PNG"]),
                &staging,
                &cancel,
                &|_| {},
                |_input, _format, hop_staging, _progress, position| {
                    if position.is_final() {
                        Err(EngineError::ConversionFailed(
                            "synthetic second hop failure".to_string(),
                        ))
                    } else {
                        let out = hop_staging.staged_path("output.pdf");
                        fs::write(&out, pdf_bytes("intermediate")).unwrap();
                        Ok(vec![out])
                    }
                },
            )
        };

        let err = result.unwrap_err();
        assert!(
            err.to_string().contains("Route hop 2/2 (pdf → PNG) failed"),
            "error must name the hop: {err}"
        );
        assert!(
            err.to_string().contains("synthetic second hop failure"),
            "error must keep the cause: {err}"
        );
        assert!(!staging_path.exists(), "staging directory must be cleaned");
        let mut names: Vec<String> = fs::read_dir(dir.path())
            .unwrap()
            .filter_map(Result::ok)
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        assert_eq!(names, vec!["book.epub"], "nothing may be published");
        assert_eq!(fs::read(&source).unwrap(), b"original");
    }

    /// Cancelling during the first hop stops before the second one.
    #[test]
    fn cancellation_between_hops_stops_before_the_next_hop() {
        let dir = tempdir().unwrap();
        let source = dir.path().join("book.epub");
        fs::write(&source, b"original").unwrap();
        let cancel = Arc::new(AtomicBool::new(false));
        let staging = JobStaging::create(dir.path()).unwrap();

        let calls = Cell::new(0usize);
        let cancel_from_hop = Arc::clone(&cancel);
        let result = run_chain(
            &source,
            &chain(&["PDF", "PNG"]),
            &staging,
            &cancel,
            &|_| {},
            |_input, _format, hop_staging, progress, _position| {
                calls.set(calls.get() + 1);
                progress(50);
                let out = hop_staging.staged_path("output.pdf");
                fs::write(&out, pdf_bytes("first hop")).unwrap();
                cancel_from_hop.store(true, Ordering::Relaxed);
                Ok(vec![out])
            },
        );

        assert!(matches!(result, Err(EngineError::Cancelled)));
        assert_eq!(calls.get(), 1, "hop 2 must never run after a cancel");
        staging.cleanup().unwrap();
    }

    #[test]
    fn cancellation_before_the_first_hop_runs_nothing() {
        let dir = tempdir().unwrap();
        let source = dir.path().join("book.epub");
        fs::write(&source, b"original").unwrap();
        let cancel = Arc::new(AtomicBool::new(true));
        let staging = JobStaging::create(dir.path()).unwrap();

        let calls = Cell::new(0usize);
        let result = run_chain(
            &source,
            &chain(&["PDF", "PNG"]),
            &staging,
            &cancel,
            &|_| {},
            |_input, _format, _staging, _progress, _position| {
                calls.set(calls.get() + 1);
                Ok(Vec::new())
            },
        );

        assert!(matches!(result, Err(EngineError::Cancelled)));
        assert_eq!(calls.get(), 0);
        staging.cleanup().unwrap();
    }

    /// A bridge hop that produces several artifacts is refused instead of
    /// guessing which one to feed to the next hop.
    #[test]
    fn multi_artifact_intermediate_is_refused() {
        let dir = tempdir().unwrap();
        let source = dir.path().join("book.pdf");
        fs::write(&source, pdf_bytes("source")).unwrap();
        let cancel = Arc::new(AtomicBool::new(false));
        let staging = JobStaging::create(dir.path()).unwrap();

        let second_hop_called = Cell::new(false);
        let result = run_chain(
            &source,
            &chain(&["PNG", "TXT"]),
            &staging,
            &cancel,
            &|_| {},
            |_input, _format, hop_staging, _progress, position| {
                if position.is_final() {
                    second_hop_called.set(true);
                    let out = hop_staging.staged_path("output.txt");
                    fs::write(&out, b"final").unwrap();
                    return Ok(vec![out]);
                }
                let a = hop_staging.staged_path("page-1.png");
                let b = hop_staging.staged_path("page-2.png");
                fs::write(&a, b"not a real png").unwrap();
                fs::write(&b, b"not a real png").unwrap();
                Ok(vec![a, b])
            },
        );

        let err = result.unwrap_err();
        assert!(err.to_string().contains("Route hop 1/2"), "{err}");
        assert!(
            err.to_string().contains("multi-artifact intermediate"),
            "{err}"
        );
        assert!(!second_hop_called.get(), "hop 2 must not run");
        staging.cleanup().unwrap();
    }

    #[test]
    fn directory_intermediate_is_refused() {
        let dir = tempdir().unwrap();
        let source = dir.path().join("bundle.zip");
        fs::write(&source, b"zip").unwrap();
        let cancel = Arc::new(AtomicBool::new(false));
        let staging = JobStaging::create(dir.path()).unwrap();

        let result = run_chain(
            &source,
            &chain(&["UNZIP", "TXT"]),
            &staging,
            &cancel,
            &|_| {},
            |_input, _format, hop_staging, _progress, _position| {
                let extracted = hop_staging.staged_path("extracted");
                fs::create_dir_all(&extracted).unwrap();
                fs::write(extracted.join("a.txt"), b"a").unwrap();
                Ok(vec![extracted])
            },
        );

        let err = result.unwrap_err();
        assert!(err.to_string().contains("Route hop 1/2"), "{err}");
        assert!(err.to_string().contains("non-file intermediate"), "{err}");
        staging.cleanup().unwrap();
    }

    #[test]
    fn intermediate_outside_hop_staging_is_refused() {
        let dir = tempdir().unwrap();
        let source = dir.path().join("book.epub");
        fs::write(&source, b"original").unwrap();
        let cancel = Arc::new(AtomicBool::new(false));
        let staging = JobStaging::create(dir.path()).unwrap();

        // An engine that "converts" by handing the original back must not be fed
        // into the next hop.
        let result = run_chain(
            &source,
            &chain(&["PDF", "TXT"]),
            &staging,
            &cancel,
            &|_| {},
            |input, _format, _hop_staging, _progress, _position| Ok(vec![input.to_path_buf()]),
        );

        let err = result.unwrap_err();
        assert!(err.to_string().contains("escaped its hop staging"), "{err}");
        staging.cleanup().unwrap();
    }

    /// The final hop keeps the multi-page contract: several outputs are returned
    /// as-is for the caller's usual `-pNNN` commit naming.
    #[test]
    fn final_hop_may_return_several_outputs() {
        let dir = tempdir().unwrap();
        let source = dir.path().join("book.pdf");
        fs::write(&source, pdf_bytes("source")).unwrap();
        let cancel = Arc::new(AtomicBool::new(false));
        let staging = JobStaging::create(dir.path()).unwrap();

        let outputs = run_chain(
            &source,
            &chain(&["TXT", "PNG"]),
            &staging,
            &cancel,
            &|_| {},
            |_input, format, hop_staging, _progress, position| {
                if position.is_final() {
                    let a = hop_staging.staged_path("page-1.png");
                    let b = hop_staging.staged_path("page-2.png");
                    // Valid 1x1 PNGs so the final validation is real.
                    for path in [&a, &b] {
                        let img = image::RgbaImage::from_pixel(1, 1, image::Rgba([0, 0, 0, 0]));
                        img.save(path).unwrap();
                    }
                    Ok(vec![a, b])
                } else {
                    assert_eq!(format, "TXT");
                    let out = hop_staging.staged_path("output.txt");
                    fs::write(&out, b"text").unwrap();
                    Ok(vec![out])
                }
            },
        )
        .unwrap();

        assert_eq!(outputs.len(), 2);
        assert!(outputs
            .iter()
            .all(|p| p.extension().and_then(|e| e.to_str()) == Some("png")));
        assert!(outputs.iter().all(|p| p.is_file()));
        staging.cleanup().unwrap();
    }
}
