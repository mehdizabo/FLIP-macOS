//! Multi-hop route gaps against the original FLIP **1.0.4** (Windows, tag `v1.0.4`).
//!
//! `original_flip_1_0_4_parity.rs` measures the **direct** conversions the original
//! offers and the port does not. This ledger measures the next layer: what the
//! original's `RoutePlanner` reaches in **2 or 3 hops** that the port cannot offer at
//! all. Direct (1-hop) gaps are deliberately not repeated here; they already live in
//! `flip-1.0.4-gaps.txt`. The 2-3 hop count is the size of the prize for the route
//! planner wave.
//!
//! The upstream graph is the one already reconstructed by the parity test (its
//! `upstream_edges()`), and the search is a Rust transcription of the 1.0.4
//! `RoutePlanner.FindRoutes` / `IsSensibleRoute` rules:
//!
//! - at most 3 hops, keeping the cheapest path per (extension, text-bridge) state;
//! - no continuation after `pdfa` or `doc`;
//! - a raster source does not continue after `pdf`;
//! - audio stays audio, video stays video/audio;
//! - an intermediate GIF does not go back into the media engine;
//! - text/data/spreadsheets do not bridge through `pdf` into pixels;
//! - a text/data bridge that leaves visual structure is rejected;
//! - multi-hop only within a family or across the validated structural bridges
//!   (document→pdf/raster, geometry→vector/cad/3d/pdf/raster, pdf/a conformation).
//!
//! Deterministic on purpose: `BTreeMap`/`BTreeSet` everywhere, no hash iteration, no
//! clocks, no environment-dependent engine detection. Engine availability is taken as
//! the full 1.0.4 capability set, matching the direct parity ledger.
//!
//! Regenerate the fixture with:
//!
//! ```text
//! FLIP_UPDATE_PARITY=1 cargo test --test original_flip_1_0_4_routes
//! ```

#[path = "original_flip_1_0_4_parity.rs"]
mod parity;

use flip_lib::core::policy::{outputs, EngineCapabilities};
use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

const ROUTE_GAPS_FILE: &str = "tests/fixtures/flip-1.0.4-route-gaps.txt";

/// `RoutePlanner.MaxRouteHops`.
const MAX_HOPS: usize = 3;

/// The direct ledger already records 1-hop gaps; this one starts at 2.
const MIN_RECORDED_HOPS: usize = 2;

/// Formats that only exist on Windows: never expected from the macOS port.
const WINDOWS_ONLY: &[&str] = &["wdp", "jxr"];

// ---- Upstream format categories (FormatRegistry.cs) ---------------------------------------
//
// Only the extensions that appear in the reconstructed upstream graph are listed. An
// extension missing from the original registry returns `None`, exactly like
// `FormatRegistry.Find`: the route rules then prune multi-hop paths through it.

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Category {
    ArchiveAndDisk,
    Audio,
    Cad,
    DataAndConfig,
    DocumentAndEmail,
    EbookAndComic,
    Geospatial,
    Model3D,
    Pdf,
    Presentation,
    RasterAndRaw,
    Spreadsheet,
    Subtitle,
    TextAndMarkup,
    Vector,
    Video,
}

fn category(extension: &str) -> Option<Category> {
    match extension {
        "7z" | "gz" | "rar" | "tar" | "tgz" | "zip" => Some(Category::ArchiveAndDisk),
        "aac" | "ac3" | "aiff" | "alac" | "amr" | "ape" | "dts" | "flac" | "m4a" | "mka"
        | "mp3" | "ogg" | "opus" | "ra" | "voc" | "wav" | "wma" => Some(Category::Audio),
        "dxf" => Some(Category::Cad),
        "csv" | "ini" | "json" | "jsonl" | "toml" | "tsv" | "xml" | "yaml" | "yml" => {
            Some(Category::DataAndConfig)
        }
        "doc" | "docx" | "odt" | "rtf" | "wps" => Some(Category::DocumentAndEmail),
        "azw3" | "cbz" | "epub" | "fb2" | "lit" | "mobi" => Some(Category::EbookAndComic),
        "geojson" | "gpx" | "kml" => Some(Category::Geospatial),
        "3mf" | "dae" | "fbx" | "glb" | "gltf" | "obj" | "ply" | "stl" => Some(Category::Model3D),
        "pdf" | "pdfa" => Some(Category::Pdf),
        "key" | "odp" | "ppt" | "pptx" => Some(Category::Presentation),
        "bmp" | "gif" | "ico" | "jpeg" | "jpg" | "png" | "tif" | "tiff" | "webp" => {
            Some(Category::RasterAndRaw)
        }
        "numbers" | "ods" | "xls" | "xlsb" | "xlsm" | "xlsx" | "xltx" => {
            Some(Category::Spreadsheet)
        }
        "ass" | "srt" | "vtt" => Some(Category::Subtitle),
        "adoc" | "htm" | "html" | "markdown" | "md" | "org" | "rst" | "tex" | "txt" => {
            Some(Category::TextAndMarkup)
        }
        "svg" => Some(Category::Vector),
        "3gp" | "asf" | "avi" | "divx" | "f4v" | "flv" | "m2ts" | "m4v" | "mkv" | "mov" | "mp4"
        | "mpeg" | "mpg" | "ogv" | "rmvb" | "ts" | "vob" | "webm" | "wmv" => Some(Category::Video),
        _ => None,
    }
}

/// `FormatRegistry.CanonicalExtension`.
fn canonical(extension: &str) -> &str {
    match extension {
        "jpeg" => "jpg",
        "tif" => "tiff",
        "markdown" => "md",
        "htm" => "html",
        "yml" => "yaml",
        "asciidoc" => "adoc",
        other => other,
    }
}

// ---- The upstream graph --------------------------------------------------------------------

type Graph = BTreeMap<String, BTreeSet<String>>;

fn upstream_graph() -> Graph {
    let mut graph = Graph::new();
    for (source, target) in parity::upstream_edges() {
        if WINDOWS_ONLY.contains(&source.as_str()) || WINDOWS_ONLY.contains(&target.as_str()) {
            continue;
        }
        graph.entry(source).or_default().insert(target);
    }
    graph
}

// ---- Route search (RoutePlanner.FindRoutes) -------------------------------------------------

fn is_text_or_data(extension: &str) -> bool {
    matches!(
        category(extension),
        Some(Category::TextAndMarkup | Category::DataAndConfig)
    )
}

fn has_visual_structure(extension: &str) -> bool {
    matches!(extension, "html" | "htm" | "xhtml")
        || matches!(
            category(extension),
            Some(
                Category::DocumentAndEmail
                    | Category::Spreadsheet
                    | Category::Presentation
                    | Category::Pdf
                    | Category::EbookAndComic
                    | Category::Vector
                    | Category::Cad
                    | Category::Model3D
                    | Category::RasterAndRaw
            )
        )
}

fn is_media_route_allowed(source: Category, target: &str, hops: &[String]) -> bool {
    let target_category = category(target);
    match source {
        Category::Audio => {
            target_category == Some(Category::Audio)
                || (hops.len() == 1 && matches!(canonical(target), "srt" | "txt"))
        }
        Category::Video => {
            matches!(target_category, Some(Category::Video | Category::Audio))
                || (hops.len() == 1 && matches!(canonical(target), "gif" | "webp"))
                || (hops.len() == 1 && matches!(canonical(target), "txt" | "srt"))
        }
        _ => true,
    }
}

fn is_sensible_route(source: &str, target: &str, hops: &[String]) -> bool {
    if hops.is_empty() {
        return false;
    }
    if canonical(source) == canonical(target) {
        return false;
    }
    if source == "docx" && target == "pdf" {
        // Only the direct layout-preserving export.
        return hops.len() == 1;
    }
    if target == "doc" {
        // Word 97-2003 is only rebuilt as PDF → DOCX → DOC.
        return source == "pdf" && hops.len() == 2 && hops[0] == "docx";
    }

    let source_category = category(source);
    let target_category = category(target);

    if matches!(source_category, Some(Category::Audio | Category::Video)) {
        let source_category = source_category.unwrap();
        if !is_media_route_allowed(source_category, target, hops) {
            return false;
        }
        if hops.len() == 1 {
            return true;
        }
        for intermediate in &hops[..hops.len() - 1] {
            let intermediate_category = category(intermediate);
            if source_category == Category::Audio && intermediate_category != Some(Category::Audio)
            {
                return false;
            }
            if source_category == Category::Video
                && !matches!(
                    intermediate_category,
                    Some(Category::Video | Category::Audio)
                )
            {
                return false;
            }
        }
        return true;
    }

    if matches!(
        source_category,
        Some(Category::TextAndMarkup | Category::DataAndConfig)
    ) || canonical(source) == "rtf"
    {
        if matches!(
            target_category,
            Some(
                Category::RasterAndRaw
                    | Category::Audio
                    | Category::Video
                    | Category::Model3D
                    | Category::Cad
                    | Category::Vector
            )
        ) {
            return false;
        }
    }

    if source_category == Some(Category::Spreadsheet)
        && matches!(
            target_category,
            Some(Category::RasterAndRaw | Category::Audio | Category::Video | Category::Model3D)
        )
    {
        return false;
    }

    if source_category == Some(Category::Model3D) {
        return hops.len() == 1
            && matches!(
                target_category,
                Some(
                    Category::Model3D
                        | Category::RasterAndRaw
                        | Category::Pdf
                        | Category::Vector
                        | Category::Cad
                )
            );
    }

    if hops.len() == 1 {
        return true;
    }

    let (Some(source_category), Some(target_category)) = (source_category, target_category) else {
        return false;
    };

    let all_same_category = target_category == source_category
        && hops[..hops.len() - 1]
            .iter()
            .all(|hop| category(hop) == Some(source_category));
    if all_same_category {
        return true;
    }

    // Archival PDF/A conformation: x → pdf → pdfa.
    if canonical(target) == "pdfa"
        && hops.len() == 2
        && canonical(&hops[0]) == "pdf"
        && matches!(
            source_category,
            Category::DocumentAndEmail
                | Category::Presentation
                | Category::EbookAndComic
                | Category::TextAndMarkup
                | Category::RasterAndRaw
        )
    {
        return true;
    }

    let is_document_bridge = matches!(
        source_category,
        Category::DocumentAndEmail
            | Category::Presentation
            | Category::EbookAndComic
            | Category::Pdf
    ) && canonical(source) != "rtf";
    if is_document_bridge && matches!(target_category, Category::Pdf | Category::RasterAndRaw) {
        let mut seen_raster = false;
        for intermediate in &hops[..hops.len() - 1] {
            let intermediate_category = category(intermediate);
            if intermediate_category == Some(Category::RasterAndRaw) {
                seen_raster = true;
            }
            if !matches!(
                intermediate_category,
                Some(Category::Pdf | Category::RasterAndRaw)
            ) && intermediate_category != Some(source_category)
            {
                return false;
            }
            // Never step backwards from pixels to PDF/document structure.
            if seen_raster && intermediate_category != Some(Category::RasterAndRaw) {
                return false;
            }
        }
        return !seen_raster || target_category == Category::RasterAndRaw;
    }

    let is_geometry_bridge = matches!(
        source_category,
        Category::Vector | Category::Cad | Category::Model3D
    );
    if is_geometry_bridge
        && matches!(
            target_category,
            Category::Vector
                | Category::Cad
                | Category::Model3D
                | Category::Pdf
                | Category::RasterAndRaw
        )
    {
        for intermediate in &hops[..hops.len() - 1] {
            if !matches!(
                category(intermediate),
                Some(Category::Vector | Category::Cad | Category::Model3D | Category::Pdf)
            ) {
                return false;
            }
        }
        return true;
    }

    false
}

/// Reachable targets from `source` (extension → minimum hops), within [`MAX_HOPS`].
fn find_routes(source: &str, graph: &Graph) -> BTreeMap<String, usize> {
    let source_category = category(source);
    let protect_structure = has_visual_structure(source);
    let raster_source = source_category == Some(Category::RasterAndRaw);

    // Best accepted route per extension: (hops, cost). Mirrors `bestRoutes`.
    let mut best: BTreeMap<String, (usize, i32)> = BTreeMap::new();

    // Frontier: (extension, has-text-bridge) → (hops, cost).
    let mut frontier: BTreeMap<(String, bool), (Vec<String>, i32)> = BTreeMap::new();
    frontier.insert((source.to_string(), false), (Vec::new(), 0));

    for depth in 0..MAX_HOPS {
        if frontier.is_empty() {
            break;
        }
        let mut next: BTreeMap<(String, bool), (Vec<String>, i32)> = BTreeMap::new();

        for ((extension, has_bridge), (hops, cost)) in &frontier {
            let current = extension.as_str();
            if depth > 0 && matches!(current, "pdfa" | "doc") {
                continue;
            }
            if raster_source && current == "pdf" {
                continue;
            }
            if depth > 0
                && source_category == Some(Category::Audio)
                && category(current) != Some(Category::Audio)
            {
                continue;
            }
            if depth > 0
                && source_category == Some(Category::Video)
                && !matches!(category(current), Some(Category::Video | Category::Audio))
            {
                continue;
            }
            let Some(outgoing) = graph.get(current) else {
                continue;
            };

            // Text or data is a bridge only when we continue past it.
            let text_bridge =
                *has_bridge || (protect_structure && depth > 0 && is_text_or_data(current));

            for target in outgoing {
                // An image exported as GIF is a still, not a media stream.
                if depth > 0
                    && current == "gif"
                    && matches!(
                        category(target),
                        Some(Category::Audio | Category::Subtitle | Category::Video)
                    )
                {
                    continue;
                }
                if target == source || target == current {
                    continue;
                }
                // Text/markup/data/spreadsheets must not bridge through PDF into pixels.
                if depth > 0
                    && current == "pdf"
                    && target != "pdfa"
                    && (matches!(
                        source_category,
                        Some(
                            Category::TextAndMarkup
                                | Category::DataAndConfig
                                | Category::Spreadsheet
                        )
                    ) || canonical(source) == "rtf")
                {
                    continue;
                }

                let mut candidate = hops.clone();
                candidate.push(target.clone());
                if let Some(media_source) = source_category {
                    if matches!(media_source, Category::Audio | Category::Video)
                        && !is_media_route_allowed(media_source, target, &candidate)
                    {
                        continue;
                    }
                }

                // Same ordering as upstream: one unit per hop plus the depth penalty.
                // Every non-PDF source pays two more to conform to PDF/A (12 vs 10), so
                // pdf → pdfa wins a tie against e.g. md → pdfa or ods → pdfa.
                let edge_cost = 1 + i32::from(target == "pdfa" && current != "pdf") * 2;
                let candidate_cost = cost + edge_cost + depth as i32;
                let key = (target.clone(), text_bridge);
                match next.get(&key) {
                    Some((_, previous_cost)) if candidate_cost >= *previous_cost => {}
                    _ => {
                        next.insert(key, (candidate, candidate_cost));
                    }
                }
            }
        }

        for ((extension, text_bridge), (hops, cost)) in &next {
            if canonical(extension) == canonical(source) {
                continue;
            }
            if *text_bridge && has_visual_structure(extension) {
                continue;
            }
            if !is_sensible_route(source, extension, hops) {
                continue;
            }
            let hop_count = hops.len();
            match best.get(extension) {
                Some((_, previous_cost)) if *previous_cost <= *cost => {}
                _ => {
                    best.insert(extension.clone(), (hop_count, *cost));
                }
            }
        }

        frontier = next;
    }

    best.into_iter()
        .map(|(extension, (hops, _))| (extension, hops))
        .collect()
}

// ---- Port coverage and ledger ---------------------------------------------------------------

fn port_outputs(extension: &str, capabilities: &EngineCapabilities) -> Vec<String> {
    outputs(
        &[PathBuf::from(format!(
            "/tmp/flip-route-parity/sample.{extension}"
        ))],
        capabilities,
    )
}

/// Extension → minimum hop depth, for routes the original reaches and the port does not.
fn computed_route_gaps() -> BTreeMap<String, BTreeMap<String, usize>> {
    let graph = upstream_graph();
    let capabilities = EngineCapabilities::all();
    let mut port_cache: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut gaps: BTreeMap<String, BTreeMap<String, usize>> = BTreeMap::new();

    for source in graph.keys() {
        let have = port_cache
            .entry(source.clone())
            .or_insert_with(|| port_outputs(source, &capabilities));
        for (target, hops) in find_routes(source, &graph) {
            if hops < MIN_RECORDED_HOPS {
                continue;
            }
            if parity::port_covers(have, source, &target) {
                continue;
            }
            let target = canonical(&target).to_string();
            let entry = gaps.entry(source.clone()).or_default();
            match entry.get(&target) {
                Some(previous) if *previous <= hops => {}
                _ => {
                    entry.insert(target, hops);
                }
            }
        }
    }

    gaps
}

fn render(gaps: &BTreeMap<String, BTreeMap<String, usize>>) -> String {
    let total: usize = gaps.values().map(BTreeMap::len).sum();
    let at_two: usize = gaps
        .values()
        .map(|targets| targets.values().filter(|hops| **hops == 2).count())
        .sum();
    let at_three = total - at_two;

    let mut out = String::new();
    out.push_str(
        "# Multi-hop conversions FLIP 1.0.4 reaches within 3 hops that this port does not offer.\n",
    );
    out.push_str(
        "# One line per source extension; each target carries its minimum hops (@2 or @3).\n",
    );
    out.push_str("# Direct 1-hop gaps are not repeated here: see flip-1.0.4-gaps.txt.\n");
    out.push_str(
        "# Generated by tests/original_flip_1_0_4_routes.rs; regenerate with FLIP_UPDATE_PARITY=1.\n",
    );
    out.push_str(&format!(
        "# {} source extensions, {} missing routes ({} at 2 hops, {} at 3 hops).\n",
        gaps.len(),
        total,
        at_two,
        at_three
    ));
    for (source, targets) in gaps {
        let list: Vec<String> = targets
            .iter()
            .map(|(target, hops)| format!("{target}@{hops}"))
            .collect();
        out.push_str(&format!("{source}: {}\n", list.join(" ")));
    }
    out
}

fn parse(text: &str) -> BTreeMap<String, BTreeMap<String, usize>> {
    text.lines()
        .filter(|line| !line.starts_with('#') && !line.trim().is_empty())
        .filter_map(|line| line.split_once(':'))
        .map(|(source, targets)| {
            let targets = targets
                .split_whitespace()
                .filter_map(|target| {
                    let (extension, hops) = target.rsplit_once('@')?;
                    Some((extension.to_string(), hops.parse().ok()?))
                })
                .collect();
            (source.trim().to_string(), targets)
        })
        .collect()
}

#[test]
fn route_gaps_against_flip_1_0_4_match_the_checked_in_ledger() {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let path = root.join(ROUTE_GAPS_FILE);
    let gaps = computed_route_gaps();

    if std::env::var_os("FLIP_UPDATE_PARITY").is_some() {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, render(&gaps)).unwrap();
        return;
    }

    let recorded = parse(&std::fs::read_to_string(&path).unwrap_or_else(|error| {
        panic!("{ROUTE_GAPS_FILE} is missing ({error}); create it with FLIP_UPDATE_PARITY=1")
    }));

    let mut regressions = Vec::new();
    for (source, targets) in &gaps {
        for (target, hops) in targets {
            match recorded.get(source).and_then(|entries| entries.get(target)) {
                None => regressions.push(format!(".{source} → {target} (@{hops})")),
                Some(previous) if previous < hops => regressions.push(format!(
                    ".{source} → {target}: was @{previous}, now @{hops}"
                )),
                _ => {}
            }
        }
    }

    let mut stale = Vec::new();
    for (source, targets) in &recorded {
        for (target, hops) in targets {
            match gaps.get(source).and_then(|entries| entries.get(target)) {
                None => stale.push(format!(".{source} → {target} (@{hops})")),
                Some(current) if current < hops => {
                    stale.push(format!(".{source} → {target}: was @{hops}, now @{current}"))
                }
                _ => {}
            }
        }
    }

    assert!(
        regressions.is_empty(),
        "the port no longer covers routes it had, or they got longer: {regressions:?}"
    );
    assert!(
        stale.is_empty(),
        "these routes are now covered or shorter, update {ROUTE_GAPS_FILE} with FLIP_UPDATE_PARITY=1: {stale:?}"
    );
}

#[test]
fn the_route_search_finds_known_bridges() {
    let graph = upstream_graph();

    // epub → pdf → png.
    let epub = find_routes("epub", &graph);
    assert_eq!(epub.get("png"), Some(&2), "epub should reach png in 2 hops");

    // pdf → docx → doc, the only allowed way to rebuild Word 97-2003.
    let pdf = find_routes("pdf", &graph);
    assert_eq!(pdf.get("doc"), Some(&2), "pdf should reach doc in 2 hops");

    // The hop cap is real.
    for routes in [&epub, &pdf] {
        assert!(routes.values().all(|hops| *hops <= MAX_HOPS));
    }
}
