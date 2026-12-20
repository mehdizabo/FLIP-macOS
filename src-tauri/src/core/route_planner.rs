//! Wave A: pure, bounded conversion route planner.
//!
//! A deterministic Rust transcription of the route *search* half of FLIP 1.0.4's
//! `RoutePlanner` (`FindRoutes`, `IsSensibleRoute`, `IsMediaRouteAllowed`, the
//! graph-side `IsUsableEdge` and the engine-priority cost). Execution, staging and
//! the atomic commit stay in `engines/route_exec.rs`; this module only answers
//! "which targets are reachable from this source, through which hops, at what cost".
//!
//! The module is deliberately std-only and can be tested independently:
//!
//! ```text
//! rustc --edition 2021 --test src-tauri/src/core/route_planner.rs -o /tmp/route_planner_tests
//! /tmp/route_planner_tests
//! ```
//!
//! Input is a list of engine-tagged directed edges with positive base costs, a
//! [`Capabilities`] filter (the engines available in this build, plus their
//! priority order) and a [`FormatCatalog`] for the extension -> category lookup.
//! Output is a map from target extension to the cheapest [`Route`].
//!
//! Determinism: every container is a `BTreeMap`/`BTreeSet`, outgoing edges are
//! sorted by `(cost, engine, target)` and ties keep the first candidate, so the
//! result does not depend on the order edges are supplied in. No clocks, no
//! environment, no hash iteration.
//!
//! Scope note: only engines the macOS port ships are modelled. The LibreOffice
//! reader/writer filter table from upstream `IsUsableEdge` is *not* ported here; it
//! belongs to Wave B together with the engine. Rules that name an engine the port
//! lacks (the `pdf -> docx -> doc` rebuild needs LibreOffice) are kept verbatim for
//! parity but stay inert until such edges exist.

use std::collections::{BTreeMap, BTreeSet};

/// `RoutePlanner.MaxRouteHops`: the hard cap, whatever the caller asks for.
pub const MAX_ROUTE_HOPS: usize = 3;

/// `depth * 25` added to every hop beyond the first (`depth` is the expansion depth).
pub const DEPTH_COST: u64 = 25;

/// Upstream `FormatCategory` (`FormatRegistry.cs`).
///
/// Kept complete so a caller can describe any registered extension, even though the
/// route rules only consult a subset.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Category {
    ArchiveAndDisk,
    Audio,
    Cad,
    DataAndConfig,
    DocumentAndEmail,
    EbookAndComic,
    Font,
    Geospatial,
    Hwp,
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

/// Extension -> category lookup. The production implementation is backed by the
/// port's own format tables; tests use [`TableCatalog`].
pub trait FormatCatalog: Send + Sync {
    fn category(&self, extension: &str) -> Option<Category>;
}

/// A small in-memory [`FormatCatalog`] (case-insensitive, dot-tolerant).
#[derive(Clone, Debug, Default)]
pub struct TableCatalog {
    entries: BTreeMap<String, Category>,
}

impl TableCatalog {
    pub fn new(entries: &[(&str, Category)]) -> Self {
        let mut catalog = Self::default();
        for (extension, category) in entries {
            catalog.insert(extension, *category);
        }
        catalog
    }

    pub fn insert(&mut self, extension: &str, category: Category) {
        self.entries
            .insert(normalize_extension(extension), category);
    }
}

impl FormatCatalog for TableCatalog {
    fn category(&self, extension: &str) -> Option<Category> {
        self.entries.get(&normalize_extension(extension)).copied()
    }
}

/// One directed conversion the build can perform, tagged with the engine that runs it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Edge {
    pub source: String,
    pub target: String,
    pub engine: String,
    /// Positive upstream `BaseCost`; the planner enforces a floor of 1.
    pub base_cost: u32,
}

impl Edge {
    pub fn new(
        source: impl Into<String>,
        target: impl Into<String>,
        engine: impl Into<String>,
        base_cost: u32,
    ) -> Self {
        Self {
            source: source.into(),
            target: target.into(),
            engine: engine.into(),
            base_cost,
        }
    }
}

/// Which engines this build has, and their priority order.
#[derive(Clone, Debug, Default)]
pub struct Capabilities {
    enabled_engines: BTreeSet<String>,
    priority_order: Vec<String>,
}

impl Capabilities {
    pub fn new(enabled_engines: &[&str]) -> Self {
        Self {
            enabled_engines: enabled_engines
                .iter()
                .map(|engine| normalize_engine(engine))
                .collect(),
            priority_order: Vec::new(),
        }
    }

    /// Enables every engine that appears in `edges` (handy for tests and for a
    /// build whose availability is already reflected in the edge list).
    pub fn from_edges(edges: &[Edge]) -> Self {
        Self {
            enabled_engines: edges
                .iter()
                .map(|edge| normalize_engine(&edge.engine))
                .collect(),
            priority_order: Vec::new(),
        }
    }

    /// `EnginePriorityOrder` from settings: index 0 gets the largest bonus.
    pub fn with_priority_order(mut self, order: &[&str]) -> Self {
        self.priority_order = order
            .iter()
            .map(|engine| normalize_engine(engine))
            .collect();
        self
    }

    pub fn is_enabled(&self, engine: &str) -> bool {
        self.enabled_engines.contains(&normalize_engine(engine))
    }

    /// `GetEnginePriorityBonus`: `max(1, 15 - index * 3)` when listed, else 0.
    pub fn priority_bonus(&self, engine: &str) -> u32 {
        let engine = normalize_engine(engine);
        match self
            .priority_order
            .iter()
            .position(|candidate| *candidate == engine)
        {
            Some(index) => 15u32.saturating_sub((index as u32) * 3).max(1),
            None => 0,
        }
    }
}

/// One planned conversion inside a route.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Hop {
    pub source: String,
    pub target: String,
    pub engine: String,
    /// Priority-adjusted edge cost (no depth penalty).
    pub cost: u64,
}

/// A complete route from `source` to `target`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Route {
    pub source: String,
    pub target: String,
    pub hops: Vec<Hop>,
    /// Sum of hop costs plus `depth * DEPTH_COST` at every expansion.
    pub total_cost: u64,
}

/// A graph edge after capability filtering and priority adjustment.
#[derive(Clone, Debug)]
struct PlannedEdge {
    target: String,
    engine: String,
    cost: u64,
}

/// Candidate path carried through the search frontier.
#[derive(Clone, Debug)]
struct Path {
    hops: Vec<Hop>,
    cost: u64,
}

/// The pure route planner. Build it once per graph, then query it per source.
pub struct RoutePlanner<'a> {
    graph: BTreeMap<String, Vec<PlannedEdge>>,
    catalog: &'a dyn FormatCatalog,
}

impl<'a> RoutePlanner<'a> {
    /// Builds the graph: capability filter, `IsUsableEdge`, priority-adjusted cost,
    /// then a deterministic order per source node.
    pub fn new(
        edges: &[Edge],
        capabilities: &Capabilities,
        catalog: &'a dyn FormatCatalog,
    ) -> Self {
        let mut graph: BTreeMap<String, Vec<PlannedEdge>> = BTreeMap::new();
        for edge in edges {
            let source = normalize_extension(&edge.source);
            let target = normalize_extension(&edge.target);
            let engine = normalize_engine(&edge.engine);
            if source.is_empty() || target.is_empty() || !capabilities.is_enabled(&engine) {
                continue;
            }
            if !is_usable_edge(&engine, &source, &target, catalog) {
                continue;
            }
            let cost = u64::from(
                edge.base_cost
                    .saturating_sub(capabilities.priority_bonus(&engine))
                    .max(1),
            );
            graph.entry(source).or_default().push(PlannedEdge {
                target,
                engine,
                cost,
            });
        }
        for outgoing in graph.values_mut() {
            outgoing.sort_by(|a, b| {
                a.cost
                    .cmp(&b.cost)
                    .then_with(|| a.engine.cmp(&b.engine))
                    .then_with(|| a.target.cmp(&b.target))
            });
            outgoing
                .dedup_by(|a, b| a.cost == b.cost && a.engine == b.engine && a.target == b.target);
        }
        Self { graph, catalog }
    }

    /// `FindRoutes`: every reachable target within `max_hops` (hard-capped at
    /// [`MAX_ROUTE_HOPS`]) with its cheapest route.
    pub fn find_routes(&self, source: &str, max_hops: usize) -> BTreeMap<String, Route> {
        let source = normalize_extension(source);
        let mut best: BTreeMap<String, Route> = BTreeMap::new();
        let limit = max_hops.min(MAX_ROUTE_HOPS);
        if source.is_empty() || limit == 0 {
            return best;
        }

        let source_category = self.catalog.category(&source);
        let protect_structure = has_visual_structure(&source, self.catalog);
        let raster_source = source_category == Some(Category::RasterAndRaw);

        // At each depth keep the cheapest path per (extension, text-bridge) state.
        let mut frontier: BTreeMap<(String, bool), Path> = BTreeMap::new();
        frontier.insert(
            (source.clone(), false),
            Path {
                hops: Vec::new(),
                cost: 0,
            },
        );

        for depth in 0..limit {
            if frontier.is_empty() {
                break;
            }
            let mut next: BTreeMap<(String, bool), Path> = BTreeMap::new();

            for ((extension, has_bridge), path) in &frontier {
                let current = extension.as_str();
                if !can_expand(depth, source_category, raster_source, current, self.catalog) {
                    continue;
                }
                let Some(outgoing) = self.graph.get(current) else {
                    continue;
                };

                // Text or data is a bridge only when we continue past it.
                let text_bridge = *has_bridge
                    || (protect_structure && depth > 0 && is_text_or_data(current, self.catalog));

                for hop in outgoing {
                    // An image exported as GIF is a still, not a media stream.
                    if depth > 0 && current == "gif" && hop.engine == "ffmpeg" {
                        continue;
                    }
                    let target = hop.target.as_str();
                    if target == source || target == current {
                        continue;
                    }
                    if blocks_text_pdf_bridge(depth, current, target, &source, source_category) {
                        continue;
                    }

                    let mut hops = path.hops.clone();
                    hops.push(Hop {
                        source: current.to_string(),
                        target: target.to_string(),
                        engine: hop.engine.clone(),
                        cost: hop.cost,
                    });
                    if let Some(media_source) = source_category {
                        if matches!(media_source, Category::Audio | Category::Video)
                            && !is_media_route_allowed(media_source, target, &hops, self.catalog)
                        {
                            continue;
                        }
                    }

                    let cost = path.cost + hop.cost + depth as u64 * DEPTH_COST;
                    let key = (target.to_string(), text_bridge);
                    match next.get(&key) {
                        Some(previous) if previous.cost <= cost => {}
                        _ => {
                            next.insert(key, Path { hops, cost });
                        }
                    }
                }
            }

            for ((extension, text_bridge), path) in &next {
                if canonical_extension(extension) == canonical_extension(&source) {
                    continue;
                }
                if *text_bridge && has_visual_structure(extension, self.catalog) {
                    continue;
                }
                if !is_sensible_route(&source, extension, &path.hops, self.catalog) {
                    continue;
                }
                match best.get(extension) {
                    Some(previous) if previous.total_cost <= path.cost => {}
                    _ => {
                        best.insert(
                            extension.clone(),
                            Route {
                                source: source.clone(),
                                target: extension.clone(),
                                hops: path.hops.clone(),
                                total_cost: path.cost,
                            },
                        );
                    }
                }
            }

            frontier = next;
        }

        best
    }

    /// Convenience wrapper: the cheapest route to one target, if any.
    pub fn find_route(&self, source: &str, target: &str, max_hops: usize) -> Option<Route> {
        let target = normalize_extension(target);
        self.find_routes(source, max_hops).remove(&target)
    }
}

// ---- Normalisation -------------------------------------------------------------------------

/// `NormalizeExtension`: trim, drop leading dots, lowercase.
pub fn normalize_extension(extension: &str) -> String {
    extension
        .trim()
        .trim_start_matches('.')
        .to_ascii_lowercase()
}

fn normalize_engine(engine: &str) -> String {
    engine.trim().to_ascii_lowercase()
}

/// `FormatRegistry.CanonicalExtension` for an already-normalised extension.
pub fn canonical_extension(extension: &str) -> &str {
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

// ---- Graph-side rules ----------------------------------------------------------------------

/// `IsUsableEdge` for the engines this build ships.
///
/// The LibreOffice Writer/Calc/Impress filter table is intentionally absent: it
/// arrives with the engine in Wave B.
fn is_usable_edge(engine: &str, source: &str, target: &str, catalog: &dyn FormatCatalog) -> bool {
    match engine {
        "ffmpeg" => {
            !(source == "gif"
                && matches!(
                    catalog.category(target),
                    Some(Category::Audio | Category::Subtitle)
                ))
        }
        // The CLI wrapper passes reader/writer names verbatim. Pandoc uses plain
        // only as a writer, and expects latex, typst and asciidoc for file extensions.
        "pandoc" => {
            !matches!(source, "txt" | "tex" | "typ" | "adoc")
                && !matches!(target, "tex" | "typ" | "adoc")
        }
        _ => true,
    }
}

// ---- Search-side rules ---------------------------------------------------------------------

/// Whether a frontier node may still be expanded.
fn can_expand(
    depth: usize,
    source_category: Option<Category>,
    raster_source: bool,
    extension: &str,
    catalog: &dyn FormatCatalog,
) -> bool {
    // A route may end at pdfa/doc but never continue from it.
    if depth > 0 && matches!(extension, "pdfa" | "doc") {
        return false;
    }
    // Wrapping pixels in PDF adds no text or document structure to extract.
    if raster_source && extension == "pdf" {
        return false;
    }
    // Audio and video must never expand past non-media bridges into office,
    // document or image formats.
    if depth > 0
        && source_category == Some(Category::Audio)
        && catalog.category(extension) != Some(Category::Audio)
    {
        return false;
    }
    if depth > 0
        && source_category == Some(Category::Video)
        && !matches!(
            catalog.category(extension),
            Some(Category::Video | Category::Audio)
        )
    {
        return false;
    }
    true
}

/// Pure text, markup, data and spreadsheets must never bridge through PDF into
/// raster images (except archival PDF/A conformation pdf -> pdfa).
fn blocks_text_pdf_bridge(
    depth: usize,
    extension: &str,
    target: &str,
    source: &str,
    source_category: Option<Category>,
) -> bool {
    depth > 0
        && extension == "pdf"
        && target != "pdfa"
        && (matches!(
            source_category,
            Some(Category::TextAndMarkup | Category::DataAndConfig | Category::Spreadsheet)
        ) || canonical_extension(source) == "rtf")
}

fn is_text_or_data(extension: &str, catalog: &dyn FormatCatalog) -> bool {
    matches!(
        catalog.category(extension),
        Some(Category::TextAndMarkup | Category::DataAndConfig)
    )
}

/// `HasVisualStructure`: extensions whose content carries layout a text bridge
/// would flatten. HTML is explicit because its category is text.
fn has_visual_structure(extension: &str, catalog: &dyn FormatCatalog) -> bool {
    matches!(extension, "html" | "htm" | "xhtml")
        || matches!(
            catalog.category(extension),
            Some(
                Category::DocumentAndEmail
                    | Category::Hwp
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

/// `IsMediaRouteAllowed`: media sources may only cross media families, with the
/// one-hop exceptions for transcription and still export.
fn is_media_route_allowed(
    source: Category,
    target: &str,
    hops: &[Hop],
    catalog: &dyn FormatCatalog,
) -> bool {
    let target_category = catalog.category(target);
    match source {
        Category::Audio => {
            target_category == Some(Category::Audio)
                || (hops.len() == 1 && matches!(canonical_extension(target), "srt" | "txt"))
        }
        Category::Video => {
            matches!(target_category, Some(Category::Video | Category::Audio))
                || (hops.len() == 1 && matches!(canonical_extension(target), "gif" | "webp"))
                // Whisper transcription: one hop, local engine only.
                || (hops.len() == 1
                    && matches!(canonical_extension(target), "txt" | "srt")
                    && hops[0].engine.eq_ignore_ascii_case("whisper"))
        }
        _ => true,
    }
}

/// `IsSensibleRoute`: the family and intermediate prunes that decide whether a
/// searched path is actually offered.
fn is_sensible_route(
    source: &str,
    target: &str,
    hops: &[Hop],
    catalog: &dyn FormatCatalog,
) -> bool {
    if hops.is_empty() {
        return false;
    }
    if canonical_extension(source) == canonical_extension(target) {
        return false;
    }

    if source == "docx" && target == "pdf" {
        // Only the direct layout-preserving export.
        return hops.len() == 1 && matches!(hops[0].engine.as_str(), "libreoffice" | "pdf_builtin");
    }

    if target == "doc" {
        // Word 97-2003 is only rebuilt as PDF -> DOCX (built-in) -> DOC (LibreOffice).
        return source == "pdf"
            && hops.len() == 2
            && hops[0].target == "docx"
            && hops[0].engine == "pdf_builtin"
            && hops[1].engine == "libreoffice";
    }

    let source_category = catalog.category(source);
    let target_category = catalog.category(target);

    if matches!(source_category, Some(Category::Audio | Category::Video)) {
        let source_category = source_category.unwrap();
        if !is_media_route_allowed(source_category, target, hops, catalog) {
            return false;
        }
        if hops.len() == 1 {
            return true;
        }
        for hop in &hops[..hops.len() - 1] {
            let intermediate = catalog.category(&hop.target);
            match source_category {
                Category::Audio if intermediate != Some(Category::Audio) => return false,
                Category::Video
                    if !matches!(intermediate, Some(Category::Video | Category::Audio)) =>
                {
                    return false
                }
                _ => {}
            }
        }
        return true;
    }

    if (matches!(
        source_category,
        Some(Category::TextAndMarkup | Category::DataAndConfig)
    ) || canonical_extension(source) == "rtf")
        && matches!(
            target_category,
            Some(
                Category::RasterAndRaw
                    | Category::Audio
                    | Category::Video
                    | Category::Model3D
                    | Category::Cad
                    | Category::Vector
            )
        )
    {
        return false;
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

    // Multi-hop is only allowed within the same family or across the validated
    // structural bridges.
    let (Some(source_category), Some(target_category)) = (source_category, target_category) else {
        return false;
    };

    let all_same_category = target_category == source_category
        && hops[..hops.len() - 1]
            .iter()
            .all(|hop| catalog.category(&hop.target) == Some(source_category));
    if all_same_category {
        return true;
    }

    // Archival PDF/A conformation (e.g. docx/doc/odt/rtf/md/txt/html/png -> pdf -> pdfa).
    if canonical_extension(target) == "pdfa"
        && hops.len() == 2
        && canonical_extension(&hops[0].target) == "pdf"
        && matches!(
            source_category,
            Category::DocumentAndEmail
                | Category::Hwp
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
            | Category::Hwp
            | Category::Presentation
            | Category::EbookAndComic
            | Category::Pdf
    ) && canonical_extension(source) != "rtf";
    if is_document_bridge && matches!(target_category, Category::Pdf | Category::RasterAndRaw) {
        let mut seen_raster = false;
        for hop in &hops[..hops.len() - 1] {
            let intermediate = catalog.category(&hop.target);
            if intermediate == Some(Category::RasterAndRaw) {
                seen_raster = true;
            }
            if !matches!(intermediate, Some(Category::Pdf | Category::RasterAndRaw))
                && intermediate != Some(source_category)
            {
                return false;
            }
            // Never step backwards from pixels to PDF/document structure.
            if seen_raster && intermediate != Some(Category::RasterAndRaw) {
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
        for hop in &hops[..hops.len() - 1] {
            if !matches!(
                catalog.category(&hop.target),
                Some(Category::Vector | Category::Cad | Category::Model3D | Category::Pdf)
            ) {
                return false;
            }
        }
        return true;
    }

    false
}

// ---- Tests ---------------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    fn catalog() -> TableCatalog {
        TableCatalog::new(&[
            // Raster
            ("png", Category::RasterAndRaw),
            ("jpg", Category::RasterAndRaw),
            ("jpeg", Category::RasterAndRaw),
            ("gif", Category::RasterAndRaw),
            ("bmp", Category::RasterAndRaw),
            ("tiff", Category::RasterAndRaw),
            ("tif", Category::RasterAndRaw),
            ("ico", Category::RasterAndRaw),
            ("webp", Category::RasterAndRaw),
            ("heic", Category::RasterAndRaw),
            // PDF
            ("pdf", Category::Pdf),
            ("pdfa", Category::Pdf),
            // Documents / presentation / spreadsheet
            ("docx", Category::DocumentAndEmail),
            ("doc", Category::DocumentAndEmail),
            ("odt", Category::DocumentAndEmail),
            ("rtf", Category::DocumentAndEmail),
            ("wps", Category::DocumentAndEmail),
            ("pptx", Category::Presentation),
            ("odp", Category::Presentation),
            ("key", Category::Presentation),
            ("xlsx", Category::Spreadsheet),
            ("ods", Category::Spreadsheet),
            // Text / data
            ("txt", Category::TextAndMarkup),
            ("md", Category::TextAndMarkup),
            ("html", Category::TextAndMarkup),
            ("htm", Category::TextAndMarkup),
            ("csv", Category::DataAndConfig),
            ("json", Category::DataAndConfig),
            // Ebook
            ("epub", Category::EbookAndComic),
            ("azw3", Category::EbookAndComic),
            ("mobi", Category::EbookAndComic),
            ("cbz", Category::EbookAndComic),
            // Media
            ("mkv", Category::Video),
            ("mp4", Category::Video),
            ("mp3", Category::Audio),
            ("flac", Category::Audio),
            ("wav", Category::Audio),
            ("srt", Category::Subtitle),
            ("vtt", Category::Subtitle),
            // Geometry
            ("svg", Category::Vector),
            ("dxf", Category::Cad),
            ("stl", Category::Model3D),
            ("obj", Category::Model3D),
        ])
    }

    fn edge(source: &str, target: &str, engine: &str) -> Edge {
        Edge::new(source, target, engine, 1)
    }

    fn plan_with(
        edges: &[Edge],
        capabilities: &Capabilities,
        source: &str,
        max_hops: usize,
    ) -> BTreeMap<String, Route> {
        let catalog = catalog();
        let planner = RoutePlanner::new(edges, capabilities, &catalog);
        planner.find_routes(source, max_hops)
    }

    fn plan(edges: &[Edge], source: &str) -> BTreeMap<String, Route> {
        let capabilities = Capabilities::from_edges(edges);
        plan_with(edges, &capabilities, source, MAX_ROUTE_HOPS)
    }

    // ---- Direct routes ---------------------------------------------------------------------

    #[test]
    fn direct_routes_are_preserved() {
        let edges = [
            edge("epub", "pdf", "pdf_builtin"),
            edge("pdf", "png", "pdf_builtin"),
            edge("mkv", "mp3", "ffmpeg"),
            edge("heic", "pdf", "pdf_builtin"),
            edge("svg", "png", "image_builtin"),
            edge("stl", "obj", "mesh_builtin"),
        ];
        for (source, target) in [
            ("epub", "pdf"),
            ("pdf", "png"),
            ("mkv", "mp3"),
            ("heic", "pdf"),
            ("svg", "png"),
            ("stl", "obj"),
        ] {
            let routes = plan(&edges, source);
            assert_eq!(
                routes.get(target).map(|route| route.hops.len()),
                Some(1),
                "{source} -> {target} should stay a direct route"
            );
        }
    }

    #[test]
    fn direct_routes_win_ties_against_equal_cost_chains() {
        // Direct 27 versus chain 1 + 1 + 25 = 27: the direct route was planned first.
        let edges = [
            Edge::new("png", "gif", "image_builtin", 27),
            Edge::new("png", "bmp", "image_builtin", 1),
            Edge::new("bmp", "gif", "image_builtin", 1),
        ];
        let routes = plan(&edges, "png");
        assert_eq!(routes["gif"].hops.len(), 1);
        assert_eq!(routes["gif"].total_cost, 27);
    }

    #[test]
    fn a_cheaper_chain_beats_an_expensive_direct_route() {
        let edges = [
            Edge::new("png", "gif", "image_builtin", 100),
            Edge::new("png", "bmp", "image_builtin", 1),
            Edge::new("bmp", "gif", "image_builtin", 1),
        ];
        let routes = plan(&edges, "png");
        assert_eq!(routes["gif"].hops.len(), 2);
        assert_eq!(routes["gif"].total_cost, 27);
    }

    #[test]
    fn one_direct_family_restriction_matches_upstream() {
        // IsSensibleRoute rejects text -> raster even at one hop; this is upstream
        // behaviour, not a multi-hop-only prune.
        let edges = [edge("txt", "png", "image_builtin")];
        assert!(!plan(&edges, "txt").contains_key("png"));
    }

    // ---- Bounds and costs ------------------------------------------------------------------

    #[test]
    fn max_hops_is_capped_at_three() {
        let edges = [
            edge("png", "bmp", "image_builtin"),
            edge("bmp", "gif", "image_builtin"),
            edge("gif", "tiff", "image_builtin"),
            edge("tiff", "webp", "image_builtin"),
        ];
        let routes = plan_with(&edges, &Capabilities::from_edges(&edges), "png", 10);
        assert!(routes.contains_key("tiff"), "3 hops are allowed");
        assert!(!routes.contains_key("webp"), "4 hops are never allowed");
    }

    #[test]
    fn zero_max_hops_finds_nothing() {
        let edges = [edge("png", "bmp", "image_builtin")];
        assert!(plan_with(&edges, &Capabilities::from_edges(&edges), "png", 0).is_empty());
    }

    #[test]
    fn each_expansion_costs_twenty_five_per_depth() {
        let edges = [
            edge("png", "bmp", "image_builtin"),
            edge("bmp", "gif", "image_builtin"),
            edge("gif", "tiff", "image_builtin"),
        ];
        let routes = plan(&edges, "png");
        assert_eq!(routes["bmp"].total_cost, 1);
        assert_eq!(routes["gif"].total_cost, 1 + 1 + 25);
        assert_eq!(routes["tiff"].total_cost, 1 + 1 + 1 + 25 + 50);
    }

    #[test]
    fn engine_priority_lowers_edge_cost() {
        let capabilities = Capabilities::new(&["ffmpeg", "pdf_builtin"])
            .with_priority_order(&["ffmpeg", "pdf_builtin"]);
        assert_eq!(capabilities.priority_bonus("ffmpeg"), 15);
        assert_eq!(capabilities.priority_bonus("pdf_builtin"), 12);
        assert_eq!(capabilities.priority_bonus("unknown"), 0);

        let edges = [Edge::new("mkv", "mp4", "ffmpeg", 10)];
        let catalog = catalog();
        let planner = RoutePlanner::new(&edges, &capabilities, &catalog);
        assert_eq!(planner.find_route("mkv", "mp4", 3).unwrap().total_cost, 1);
    }

    #[test]
    fn disabled_engines_contribute_no_edges() {
        let edges = [
            edge("mkv", "mp4", "ffmpeg"),
            edge("mp4", "mkv", "pdf_builtin"),
        ];
        let capabilities = Capabilities::new(&["ffmpeg"]);
        let routes = plan_with(&edges, &capabilities, "mkv", MAX_ROUTE_HOPS);
        assert!(routes.contains_key("mp4"));
        assert!(
            !routes.contains_key("mkv"),
            "the disabled engine's edge is gone"
        );
    }

    // ---- Determinism -----------------------------------------------------------------------

    #[test]
    fn results_are_independent_of_edge_order() {
        let mut edges = vec![
            edge("pdf", "png", "image_builtin"),
            edge("pdf", "svg", "pdf_builtin"),
            edge("png", "gif", "image_builtin"),
            edge("svg", "gif", "image_builtin"),
            edge("pdf", "gif", "image_builtin"),
        ];
        let first = plan(&edges, "pdf");
        edges.reverse();
        let second = plan(&edges, "pdf");
        assert_eq!(first, second);
    }

    #[test]
    fn equal_cost_edges_resolve_by_engine_then_target() {
        let edges = [
            edge("png", "bmp", "zeta_engine"),
            edge("png", "bmp", "alpha_engine"),
        ];
        let routes = plan(&edges, "png");
        assert_eq!(routes["bmp"].hops[0].engine, "alpha_engine");
    }

    // ---- Structural prunes ----------------------------------------------------------------

    #[test]
    fn raster_source_does_not_continue_after_pdf() {
        let edges = [
            edge("png", "pdf", "pdf_builtin"),
            edge("pdf", "svg", "pdf_builtin"),
        ];
        let routes = plan(&edges, "png");
        assert!(routes.contains_key("pdf"), "the direct hop is kept");
        assert!(
            !routes.contains_key("svg"),
            "no expansion after pdf for a raster source"
        );
    }

    #[test]
    fn text_source_does_not_bridge_pdf_into_raster() {
        let edges = [
            edge("txt", "pdf", "pdf_builtin"),
            edge("pdf", "png", "pdf_builtin"),
            edge("pdf", "pdfa", "pdf_builtin"),
        ];
        let routes = plan(&edges, "txt");
        assert!(
            routes.contains_key("pdfa"),
            "pdf -> pdfa is the allowed exception"
        );
        assert!(!routes.contains_key("png"));
    }

    #[test]
    fn no_continuation_after_pdfa_or_doc() {
        let via_pdfa = [
            edge("docx", "pdf", "pdf_builtin"),
            edge("pdf", "pdfa", "pdf_builtin"),
            edge("pdfa", "png", "image_builtin"),
        ];
        let routes = plan(&via_pdfa, "docx");
        assert!(routes.contains_key("pdfa"));
        assert!(!routes.contains_key("png"));

        let via_doc = [
            edge("pdf", "docx", "pdf_builtin"),
            edge("docx", "doc", "libreoffice"),
            edge("doc", "png", "image_builtin"),
        ];
        let routes = plan(&via_doc, "pdf");
        assert!(routes.contains_key("doc"));
        assert!(!routes.contains_key("png"));
    }

    #[test]
    fn text_bridge_state_marks_text_intermediates_of_visual_sources() {
        let catalog = catalog();
        // Visual source, past the first hop, text intermediate: bridge.
        assert!(is_text_or_data("txt", &catalog));
        // The state helper is exercised through the search rules it feeds:
        assert!(has_visual_structure("pdf", &catalog));
        assert!(!has_visual_structure("txt", &catalog));
        assert!(
            has_visual_structure("html", &catalog),
            "HTML is explicitly visual"
        );
        assert!(!has_visual_structure("md", &catalog));
    }

    #[test]
    fn text_bridge_target_is_rejected() {
        // pdf (visual) -> txt (text bridge) -> png (visual target).
        let edges = [
            edge("pdf", "txt", "pdf_builtin"),
            edge("txt", "png", "image_builtin"),
        ];
        assert!(!plan(&edges, "pdf").contains_key("png"));
    }

    #[test]
    fn pixels_never_step_backwards_into_pdf_structure() {
        let edges = [
            edge("pdf", "png", "image_builtin"),
            edge("png", "pdfa", "pdf_builtin"),
        ];
        assert!(!plan(&edges, "pdf").contains_key("pdfa"));
    }

    // ---- Media families --------------------------------------------------------------------

    #[test]
    fn audio_routes_stay_audio_and_never_become_documents() {
        let edges = [
            edge("mp3", "wav", "ffmpeg"),
            edge("wav", "flac", "ffmpeg"),
            edge("wav", "docx", "ffmpeg"),
            edge("mp3", "pptx", "ffmpeg"),
        ];
        let routes = plan(&edges, "mp3");
        assert!(routes.contains_key("flac"));
        assert!(!routes.contains_key("docx"));
        assert!(!routes.contains_key("pptx"));
    }

    #[test]
    fn audio_transcription_is_one_hop_with_any_engine() {
        let edges = [
            edge("mp3", "srt", "ffmpeg"),
            edge("mp3", "txt", "whisper"),
            edge("wav", "mp3", "ffmpeg"),
            edge("mp3", "vtt", "whisper"),
        ];
        let routes = plan(&edges, "mp3");
        assert!(routes.contains_key("srt"));
        assert!(routes.contains_key("txt"));
        // vtt is a subtitle, not an audio/text exception: still blocked.
        assert!(!routes.contains_key("vtt"));
    }

    #[test]
    fn video_routes_stay_video_or_audio() {
        let edges = [
            edge("mkv", "mp4", "ffmpeg"),
            edge("mp4", "mp3", "ffmpeg"),
            edge("mp4", "docx", "ffmpeg"),
        ];
        let routes = plan(&edges, "mkv");
        assert!(routes.contains_key("mp3"), "video -> audio is allowed");
        assert!(!routes.contains_key("docx"));
    }

    #[test]
    fn video_to_gif_or_webp_is_one_hop_only() {
        let chain = [
            edge("mkv", "mp4", "ffmpeg"),
            edge("mp4", "gif", "ffmpeg"),
            edge("mp4", "webp", "ffmpeg"),
        ];
        let routes = plan(&chain, "mkv");
        assert!(!routes.contains_key("gif"));
        assert!(!routes.contains_key("webp"));

        let direct = [edge("mkv", "gif", "ffmpeg")];
        assert!(plan(&direct, "mkv").contains_key("gif"));
    }

    #[test]
    fn video_transcription_requires_whisper_on_the_first_hop() {
        let via_ffmpeg = [edge("mkv", "txt", "ffmpeg")];
        assert!(!plan(&via_ffmpeg, "mkv").contains_key("txt"));

        let via_whisper = [edge("mkv", "txt", "whisper")];
        assert!(plan(&via_whisper, "mkv").contains_key("txt"));

        let two_hops = [edge("mkv", "mp4", "ffmpeg"), edge("mp4", "txt", "whisper")];
        assert!(!plan(&two_hops, "mkv").contains_key("txt"));

        // Whisper's own direct vtt/md outputs are still blocked by the media rule.
        let vtt = [edge("mkv", "vtt", "whisper")];
        let md = [edge("mkv", "md", "whisper")];
        assert!(!plan(&vtt, "mkv").contains_key("vtt"));
        assert!(!plan(&md, "mkv").contains_key("md"));
    }

    #[test]
    fn gif_intermediate_does_not_reenter_ffmpeg() {
        let edges = [
            edge("pdf", "gif", "image_builtin"),
            edge("gif", "png", "ffmpeg"),
            edge("gif", "bmp", "image_builtin"),
        ];
        let routes = plan(&edges, "pdf");
        assert!(routes.contains_key("bmp"), "non-ffmpeg continuation works");
        assert!(!routes.contains_key("png"), "gif -> ffmpeg is pruned");

        let control = [
            edge("pdf", "gif", "image_builtin"),
            edge("gif", "png", "image_builtin"),
        ];
        assert!(plan(&control, "pdf").contains_key("png"));
    }

    // ---- Engine-gated rules ----------------------------------------------------------------

    #[test]
    fn docx_to_pdf_is_direct_and_engine_gated() {
        assert!(plan(&[edge("docx", "pdf", "pdf_builtin")], "docx").contains_key("pdf"));
        assert!(!plan(&[edge("docx", "pdf", "pandoc")], "docx").contains_key("pdf"));

        let indirect = [
            edge("docx", "odt", "openxml_builtin"),
            edge("odt", "pdf", "pdf_builtin"),
        ];
        assert!(!plan(&indirect, "docx").contains_key("pdf"));
    }

    #[test]
    fn doc_target_is_only_pdf_docx_libreoffice() {
        let valid = [
            edge("pdf", "docx", "pdf_builtin"),
            edge("docx", "doc", "libreoffice"),
        ];
        assert!(plan(&valid, "pdf").contains_key("doc"));

        let wrong_engine = [
            edge("pdf", "docx", "pandoc"),
            edge("docx", "doc", "libreoffice"),
        ];
        assert!(!plan(&wrong_engine, "pdf").contains_key("doc"));

        let direct = [edge("docx", "doc", "libreoffice")];
        assert!(!plan(&direct, "docx").contains_key("doc"));
    }

    #[test]
    fn model3d_routes_are_direct_only() {
        let edges = [
            edge("stl", "obj", "mesh_builtin"),
            edge("stl", "png", "render_builtin"),
            edge("obj", "png", "render_builtin"),
        ];
        let routes = plan(&edges, "stl");
        assert!(routes.contains_key("obj"));
        assert!(routes.contains_key("png"));

        let chain = [
            edge("stl", "obj", "mesh_builtin"),
            edge("obj", "png", "render_builtin"),
        ];
        assert!(!plan(&chain, "stl").contains_key("png"));
    }

    #[test]
    fn pandoc_named_readers_and_writers_are_filtered() {
        let catalog = catalog();
        assert!(!is_usable_edge("pandoc", "txt", "md", &catalog));
        assert!(!is_usable_edge("pandoc", "md", "tex", &catalog));
        assert!(!is_usable_edge("pandoc", "md", "typ", &catalog));
        assert!(!is_usable_edge("pandoc", "md", "adoc", &catalog));
        assert!(is_usable_edge("pandoc", "md", "docx", &catalog));
    }

    #[test]
    fn ffmpeg_never_turns_gif_into_audio_or_subtitles() {
        let catalog = catalog();
        assert!(!is_usable_edge("ffmpeg", "gif", "mp3", &catalog));
        assert!(!is_usable_edge("ffmpeg", "gif", "srt", &catalog));
        assert!(is_usable_edge("ffmpeg", "gif", "mp4", &catalog));
    }

    // ---- Families --------------------------------------------------------------------------

    #[test]
    fn spreadsheet_sources_never_reach_media_or_raster() {
        let edges = [
            edge("xlsx", "pdf", "pdf_builtin"),
            edge("pdf", "png", "pdf_builtin"),
            edge("xlsx", "csv", "openxml_builtin"),
        ];
        let routes = plan(&edges, "xlsx");
        assert!(routes.contains_key("pdf"));
        assert!(routes.contains_key("csv"));
        assert!(!routes.contains_key("png"));
    }

    #[test]
    fn unknown_extensions_cannot_bridge() {
        let edges = [
            edge("foo", "pdf", "pdf_builtin"),
            edge("pdf", "png", "pdf_builtin"),
        ];
        let routes = plan(&edges, "foo");
        assert!(
            routes.contains_key("pdf"),
            "direct routes do not need a category"
        );
        assert!(!routes.contains_key("png"));
    }

    #[test]
    fn same_family_chains_are_allowed() {
        let edges = [
            edge("png", "bmp", "image_builtin"),
            edge("bmp", "gif", "image_builtin"),
        ];
        assert!(plan(&edges, "png").contains_key("gif"));
    }

    // ---- Known paths and measured ledger ---------------------------------------------------

    #[test]
    fn known_paths_epub_to_png_heic_to_pdf_mkv_to_flac() {
        let edges = [
            edge("epub", "pdf", "ebook_builtin"),
            edge("pdf", "png", "pdf_builtin"),
            edge("heic", "pdf", "image_builtin"),
            edge("mkv", "mp3", "ffmpeg"),
            edge("mp3", "flac", "ffmpeg"),
        ];
        let epub = plan(&edges, "epub");
        let png = &epub["png"];
        assert_eq!(png.hops.len(), 2);
        assert_eq!(
            png.hops
                .iter()
                .map(|hop| hop.target.as_str())
                .collect::<Vec<_>>(),
            ["pdf", "png"]
        );

        assert!(plan(&edges, "heic").contains_key("pdf"));
        assert!(plan(&edges, "mkv").contains_key("flac"));
    }

    #[test]
    fn measured_ledger_bridges_are_planned() {
        // Shapes taken from flip-1.0.4-route-gaps.txt.
        let document_edges = [
            edge("azw3", "pdf", "ebook_builtin"),
            edge("pdf", "png", "pdf_builtin"),
            edge("epub", "pdf", "ebook_builtin"),
            edge("pdf", "bmp", "pdf_builtin"),
            edge("pdf", "gif", "image_builtin"),
        ];
        assert_eq!(plan(&document_edges, "azw3")["png"].hops.len(), 2);
        assert_eq!(plan(&document_edges, "epub")["bmp"].hops.len(), 2);
        assert_eq!(plan(&document_edges, "pdf")["gif"].hops.len(), 1);

        // dxf: pdfa@2 through the geometry bridge.
        let cad_edges = [
            edge("dxf", "pdf", "cad_builtin"),
            edge("pdf", "pdfa", "pdf_builtin"),
        ];
        assert_eq!(plan(&cad_edges, "dxf")["pdfa"].hops.len(), 2);

        // doc: bmp@2 (document -> pdf -> raster).
        let doc_edges = [
            edge("doc", "pdf", "pdf_builtin"),
            edge("pdf", "bmp", "pdf_builtin"),
        ];
        assert_eq!(plan(&doc_edges, "doc")["bmp"].hops.len(), 2);

        // doc: gif@3 (document -> pdf -> raster -> raster).
        let deep_edges = [
            edge("doc", "pdf", "pdf_builtin"),
            edge("pdf", "png", "pdf_builtin"),
            edge("png", "gif", "image_builtin"),
        ];
        assert_eq!(plan(&deep_edges, "doc")["gif"].hops.len(), 3);
    }

    #[test]
    fn canonical_aliases_are_folded() {
        assert_eq!(canonical_extension("jpeg"), "jpg");
        assert_eq!(canonical_extension("tif"), "tiff");
        assert_eq!(canonical_extension("markdown"), "md");
        assert_eq!(canonical_extension("htm"), "html");
        assert_eq!(canonical_extension("yml"), "yaml");
        assert_eq!(canonical_extension("asciidoc"), "adoc");
        assert_eq!(canonical_extension("png"), "png");
    }

    #[test]
    fn extension_normalisation_is_dot_and_case_tolerant() {
        assert_eq!(normalize_extension("  .PNG "), "png");
        assert_eq!(normalize_extension("..Jpeg"), "jpeg");
        assert_eq!(normalize_extension(""), "");
    }
}
