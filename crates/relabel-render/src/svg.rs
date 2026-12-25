//! SVG artwork, rendered to dots by resvg - at import, and only then.
//!
//! resvg 0.49 was built for SVG someone chose to open, and its defaults show
//! it: it reads any local file an `<image>` names, relative to the working
//! directory when no resource directory is set; it sizes a pattern tile from
//! the file with no cap, so a few hundred bytes can abort the process; and it
//! reports what it could not draw only to a log. Rendering at import keeps all
//! of that away from a shared label, which carries only the dots. Here, on a
//! file the user picked, it is fenced in:
//!
//! - no file access at all: both image resolvers refuse, and no resource
//!   directory is set;
//! - `<text>`, `<image>`, `<foreignObject>`, `<pattern>`, `<filter>` and
//!   `<marker>` are refused by name before usvg sees them - a marker is
//!   copied once per vertex of every path it decorates, and with visible
//!   overflow those copies need no layer the cap below would count - and any
//!   filter usvg still finds, CSS `filter: blur()` for one, is refused after;
//! - at most 64 clip paths and masks, counted before usvg sees them: usvg
//!   follows a chain of them by recursion, and a long enough chain overflows
//!   the stack, which aborts the process rather than failing;
//! - at most 64 isolated groups (masks, clips, opacity), nested at most 8
//!   deep, because each costs a full offscreen layer;
//! - at most a million dashes over the whole drawing, counted from each
//!   dashed path's length before anything is drawn: tiny-skia gives up past a
//!   million in one path, but not across paths, and a few thousand short
//!   paths each dashed far finer than a dot cost minutes of work;
//! - at most 2 MiB of XML, 100 000 nodes, and 262 144 dots of output.
//!
//! Text is refused rather than drawn: drawing it needs resvg's `text` feature,
//! which lays text out a second way, over `fontdb`, with unhinted glyphs that
//! would not match relabel's own text, and brings a Zlib-only dependency.
//! Converting text to outlines is one menu item in every editor that writes
//! SVG.
//!
//! Edges are crisp unless the file asks otherwise. An anti-aliased hairline
//! half a dot wide is a row of mid-grey dots, and a threshold prints none of
//! them; drawn crisp, it prints as a line.

use crate::artwork::{
    Artwork, ArtworkError, ImportNote, Stats, SvgRefusal, Want, fit_box, luma601, shrink,
};
use crate::document::ImageFit;
use crate::target::Dpmm;
use resvg::usvg;
use tiny_skia::{Color, Pixmap, Transform};

const MAX_BYTES: usize = 2 << 20;
const MAX_NODES: u32 = 100_000;
const MAX_XML_DEPTH: usize = 1024;
const MAX_ISOLATED: usize = 64;
const MAX_ISOLATION_DEPTH: usize = 8;
const MAX_DOTS: u64 = crate::artwork::SVG_MAX_DOTS;
const MAX_CLIPS: usize = 64;
/// tiny-skia's own cap for one path (`dash.rs`, `MAX_DASH_COUNT`), here for
/// the whole drawing.
const MAX_DASHES: f64 = 1_000_000.0;
/// Cap on effective transform scale for dashed curved paths before resvg hands
/// them to tiny-skia's `ContourMeasureIter` (whose curve-flattening tolerance
/// scales inversely with transform scale and runs before `MAX_DASH_COUNT`).
const MAX_DASH_CURVE_SCALE: f32 = 1_024.0;
const MAX_SVG_ERR_CHARS: usize = 200;
const REFUSED: [&str; 6] = [
    "foreignObject",
    "filter",
    "image",
    "marker",
    "pattern",
    "text",
];

fn sanitize_svg_error(s: &str) -> String {
    let mut out = String::new();
    let mut count = 0usize;
    let mut prev_space = true;
    let mut truncated = false;
    for c in s.chars() {
        if matches!(
            c,
            '\u{061C}'
                | '\u{200E}'
                | '\u{200F}'
                | '\u{202A}'..='\u{202E}'
                | '\u{2066}'..='\u{2069}'
                | '\u{E0000}'..='\u{E007F}'
        ) {
            continue;
        }
        if c.is_control() || c.is_whitespace() {
            if !prev_space && count < MAX_SVG_ERR_CHARS {
                out.push(' ');
                count += 1;
                prev_space = true;
            }
            continue;
        }
        if count >= MAX_SVG_ERR_CHARS {
            truncated = true;
            break;
        }
        out.push(c);
        count += 1;
        prev_space = false;
    }
    if out.ends_with(' ') {
        out.pop();
    }
    if truncated {
        out.push_str("...");
    }
    out
}

pub(crate) struct Rendered {
    pub art: Artwork,
    pub stats: Stats,
    /// The SVG's own size, in dots at the label's pitch.
    pub natural: (u32, u32),
    pub notes: Vec<ImportNote>,
}

fn refuse(r: SvgRefusal) -> ArtworkError {
    ArtworkError::Svg(r)
}

pub(crate) fn rasterise(
    bytes: &[u8],
    want: Want<'_>,
    dpmm: Dpmm,
) -> Result<Rendered, ArtworkError> {
    if bytes.len() > MAX_BYTES {
        return Err(refuse(SvgRefusal::TooLarge { bytes: bytes.len() }));
    }
    let text = std::str::from_utf8(bytes).map_err(|_| refuse(SvgRefusal::NotUtf8))?;
    // Parsed here rather than by `Tree::from_str`, which cannot be given a node
    // limit: roxmltree's own default is four billion, and a 30 MB file of
    // rectangles built 393 MB of tree before usvg refused it. `allow_dtd: false`
    // also refuses shallow entity-expansion bombs before any expansion runs.
    let doc = usvg::roxmltree::Document::parse_with_options(
        text,
        usvg::roxmltree::ParsingOptions {
            allow_dtd: false,
            nodes_limit: MAX_NODES,
            ..Default::default()
        },
    )
    .map_err(|e| refuse(SvgRefusal::Xml(sanitize_svg_error(&e.to_string()))))?;
    check_xml_depth(&doc)?;
    // By local name, so a prefixed element is caught too.
    let mut found: Vec<&str> = doc
        .descendants()
        .filter(|n| n.is_element())
        .map(|n| n.tag_name().name())
        .filter(|n| REFUSED.contains(n))
        .collect();
    found.sort_unstable();
    found.dedup();
    if !found.is_empty() {
        let advice = |n: &str| match n {
            "text" => "convert text to outlines",
            "image" => "import the picture on its own",
            "foreignObject" => "remove it",
            _ => "expand it into plain shapes",
        };
        let names: Vec<String> = found
            .iter()
            .map(|n| format!("<{n}> ({})", advice(n)))
            .collect();
        return Err(refuse(SvgRefusal::Elements(names.join(", "))));
    }
    check_href_cycles(&doc)?;
    let clips = doc
        .descendants()
        .filter(|n| n.is_element() && matches!(n.tag_name().name(), "clipPath" | "mask"))
        .count();
    if clips > MAX_CLIPS {
        return Err(refuse(SvgRefusal::TooManyClips(clips)));
    }
    let has_use = doc
        .descendants()
        .any(|n| n.is_element() && n.tag_name().name() == "use");
    if clips > 0 || has_use {
        check_clip_mask_dag(&doc)?;
    }

    let tree = usvg::Tree::from_xmltree(&doc, &options(dpmm))
        .map_err(|e| refuse(SvgRefusal::Parse(sanitize_svg_error(&e.to_string()))))?;
    if !tree.filters().is_empty() || has_nested_filter(tree.root(), 0) {
        return Err(refuse(SvgRefusal::Filters));
    }
    let (mut groups, mut deepest) = (0, 0);
    isolation(tree.root(), 0, &mut groups, &mut deepest);
    if groups > MAX_ISOLATED {
        return Err(refuse(SvgRefusal::TooManyGroups(groups)));
    }
    if deepest > MAX_ISOLATION_DEPTH {
        return Err(refuse(SvgRefusal::TooDeep(deepest)));
    }

    let size = tree.size();
    let natural = (dots(size.width()), dots(size.height()));
    let mut notes = Vec::new();
    // The raster's size, the box the whole SVG is scaled to, and where that
    // box starts: at or left of and above the raster's corner, for a cover or
    // an overflowing one-to-one.
    let (raster, scaled, shift) = match want {
        Want::Within(max) => {
            let s = shrink(natural, max);
            (s, s, (0, 0))
        }
        Want::Frame(frame, fit) => {
            let p = fit_box(natural, frame, fit).ok_or(ArtworkError::EmptyFrame)?;
            let raster = (p.bw.min(frame.0), p.bh.min(frame.1));
            if *fit == ImageFit::Dots && raster != natural {
                notes.push(ImportNote::Cropped {
                    from: natural,
                    to: raster,
                });
            }
            if *fit == ImageFit::Cover && raster != (p.bw, p.bh) {
                notes.push(ImportNote::CoverCropped {
                    from: (p.bw, p.bh),
                    to: raster,
                });
            }
            (raster, (p.bw, p.bh), (p.ox.min(0), p.oy.min(0)))
        }
    };
    if u64::from(raster.0) * u64::from(raster.1) > MAX_DOTS {
        return Err(refuse(SvgRefusal::TooManyDots {
            w: raster.0,
            h: raster.1,
        }));
    }
    // Scale and translate only, never rotate: a turned element is turned by
    // index when it is drawn.
    let t = Transform::from_row(
        scaled.0 as f32 / size.width(),
        0.0,
        0.0,
        scaled.1 as f32 / size.height(),
        shift.0 as f32,
        shift.1 as f32,
    );
    let mut dashes = 0.0;
    count_dashes(tree.root(), t, 0, &mut dashes);
    // A NaN or extreme-scale curved dash is refused too.
    if dashes.is_nan() || dashes > MAX_DASHES {
        return Err(refuse(SvgRefusal::TooManyDashes(
            dashes.min(u64::MAX as f64) as u64,
        )));
    }
    let mut pm = Pixmap::new(raster.0, raster.1).ok_or(ArtworkError::EmptyFrame)?;
    pm.fill(Color::WHITE);
    resvg::render(&tree, t, &mut pm.as_mut());

    // Rendered onto opaque white, every pixel stays opaque, so the
    // premultiplied channels are the colour.
    let mut stats = Stats::default();
    let px: Vec<u8> = pm
        .data()
        .as_chunks::<4>()
        .0
        .iter()
        .map(|p| {
            let y = luma601(p[0], p[1], p[2]);
            stats.add(y, 255);
            y
        })
        .collect();
    if tree.root().has_children() && px.iter().all(|&v| v == 255) {
        notes.push(ImportNote::SvgDrewNothing);
    }
    Ok(Rendered {
        art: Artwork {
            w: raster.0,
            h: raster.1,
            px,
        },
        stats,
        natural,
        notes,
    })
}

fn options(dpmm: Dpmm) -> usvg::Options<'static> {
    usvg::Options {
        // Millimetres and inches land on the dot grid: 40 x 12 mm is 320 x 96
        // at 8 dots per millimetre.
        dpi: (25.4 * f64::from(dpmm.num) / f64::from(dpmm.den.max(1))) as f32,
        resources_dir: None,
        // Only where the file says `auto`; an explicit choice in the file
        // stands.
        shape_rendering: usvg::ShapeRendering::CrispEdges,
        // A second guard behind the refusal of `<image>`: nothing is ever
        // loaded, from a file or from a data URL.
        image_href_resolver: usvg::ImageHrefResolver {
            resolve_data: Box::new(|_, _, _| None),
            resolve_string: Box::new(|_, _| None),
        },
        ..usvg::Options::default()
    }
}

/// Iteratively bound XML element nesting depth before any recursive helper or
/// `usvg` walks the tree, so a deeply nested document cannot overflow the stack.
fn check_xml_depth(doc: &usvg::roxmltree::Document<'_>) -> Result<(), ArtworkError> {
    let mut stack = vec![(doc.root(), 0usize)];
    while let Some((node, depth)) = stack.pop() {
        for child in node.children().filter(|c| c.is_element()) {
            let next = depth + 1;
            if next > MAX_XML_DEPTH {
                return Err(refuse(SvgRefusal::Xml(format!(
                    "element nesting exceeds {MAX_XML_DEPTH} levels"
                ))));
            }
            stack.push((child, next));
        }
    }
    Ok(())
}

/// Reject cyclic `href` / `xlink:href` chains on gradients (`g1 -> g2 -> g3 -> g2`
/// lollipop cycles spin `usvg::HrefIter` forever because it checks only `curr`
/// and `origin`).
fn check_href_cycles(doc: &usvg::roxmltree::Document<'_>) -> Result<(), ArtworkError> {
    use std::collections::{HashMap, HashSet};

    let mut by_id: HashMap<&str, Vec<usvg::roxmltree::Node<'_, '_>>> = HashMap::new();
    let mut gradients = Vec::new();
    for n in doc.descendants().filter(|n| n.is_element()) {
        if let Some(id) = n.attribute("id")
            && !id.is_empty()
        {
            by_id.entry(id).or_default().push(n);
        }
        if matches!(n.tag_name().name(), "linearGradient" | "radialGradient") {
            gradients.push(n);
        }
    }
    if gradients.is_empty() {
        return Ok(());
    }
    let mut safe: HashSet<usvg::roxmltree::NodeId> = HashSet::new();
    for start in gradients {
        if safe.contains(&start.id()) {
            continue;
        }
        // Iterative DFS tracking active path for cycle detection.
        let mut on_path: HashSet<usvg::roxmltree::NodeId> = HashSet::new();
        let mut stack: Vec<(usvg::roxmltree::Node<'_, '_>, bool)> = vec![(start, false)];
        while let Some((node, leaving)) = stack.pop() {
            if leaving {
                on_path.remove(&node.id());
                safe.insert(node.id());
                continue;
            }
            if safe.contains(&node.id()) {
                continue;
            }
            if !on_path.insert(node.id()) {
                return Err(refuse(SvgRefusal::Xml(
                    "circular gradient href reference".into(),
                )));
            }
            stack.push((node, true));
            for attr in node.attributes() {
                if attr.name() == "href"
                    && let Some(id) = attr.value().trim().strip_prefix('#')
                    && let Some(targets) = by_id.get(id)
                {
                    for &target in targets {
                        if on_path.contains(&target.id()) {
                            return Err(refuse(SvgRefusal::Xml(
                                "circular gradient href reference".into(),
                            )));
                        }
                        if !safe.contains(&target.id()) {
                            stack.push((target, false));
                        }
                    }
                }
            }
        }
    }
    Ok(())
}

/// Bound expanded `<mask>` / `<clipPath>` / `<use>` reference traversal before
/// handing `doc` to `usvg::Tree::from_xmltree`, whose post-processing walks
/// `subroots` and `<use>` graphs without memoising shared DAG targets and only
/// breaks 1- and 2-hop clip/mask cycles.
fn check_clip_mask_dag(doc: &usvg::roxmltree::Document<'_>) -> Result<(), ArtworkError> {
    use std::collections::HashMap;
    // Allow headroom above MAX_ISOLATED for empty groups usvg will prune while
    // cutting off exponential shared-mask/clip/<use> DAGs before usvg traverses them.
    const MAX_CLIP_VISITS: usize = MAX_ISOLATED * 4;
    const MAX_TOTAL_VISITS: usize = 4_096;
    const MAX_CSS_BLOCKS: usize = 4_096;
    const MAX_CSS_RULES: usize = 2_048;

    // Track every element carrying each `id` (covering both last-wins, which
    // usvg's `doc.links` uses, and first-wins) so an earlier decoy element with
    // a duplicate `id` cannot shadow a later `<mask>` or `<clipPath>`.
    let mut targets: HashMap<&str, Vec<usvg::roxmltree::Node<'_, '_>>> = HashMap::new();
    for n in doc.descendants().filter(|n| n.is_element()) {
        if let Some(id) = n.attribute("id")
            && !id.is_empty()
        {
            targets.entry(id).or_default().push(n);
        }
    }

    fn is_css_ws(b: u8) -> bool {
        matches!(b, b' ' | b'\t' | b'\r' | b'\n' | b'\x0C')
    }

    fn trim_css_ws(s: &str) -> &str {
        s.trim_matches(|c: char| matches!(c, ' ' | '\t' | '\r' | '\n' | '\x0C'))
    }

    fn contains_inherit_token(s: &str) -> bool {
        let bytes = s.as_bytes();
        let needle = b"inherit";
        if bytes.len() < needle.len() {
            return false;
        }
        for i in 0..=bytes.len() - needle.len() {
            if bytes[i..i + needle.len()].eq_ignore_ascii_case(needle) {
                let left_ok = i == 0
                    || !(bytes[i - 1].is_ascii_alphanumeric()
                        || bytes[i - 1] == b'-'
                        || bytes[i - 1] == b'_');
                let right = i + needle.len();
                let right_ok = right == bytes.len()
                    || !(bytes[right].is_ascii_alphanumeric()
                        || bytes[right] == b'-'
                        || bytes[right] == b'_');
                if left_ok && right_ok {
                    return true;
                }
            }
        }
        false
    }

    /// Extract `#id` targets from CSS/SVG `url(...)` functions while skipping
    /// surrounding string literals and honouring quoted arguments containing `)`
    /// or inner whitespace (matching `svgtypes::FuncIRI`).
    fn extract_url_ids<'a>(s: &'a str, out: &mut Vec<&'a str>) {
        let bytes = s.as_bytes();
        let mut i = 0;
        while i < bytes.len() {
            let b = bytes[i];
            if b == b'\'' || b == b'"' {
                let quote = b;
                i += 1;
                while i < bytes.len() {
                    if bytes[i] == b'\\' && i + 1 < bytes.len() {
                        i += 2;
                        continue;
                    }
                    if bytes[i] == quote {
                        i += 1;
                        break;
                    }
                    i += 1;
                }
                continue;
            }
            if i + 4 <= bytes.len() && bytes[i..i + 4].eq_ignore_ascii_case(b"url(") {
                i += 4;
                while i < bytes.len() && is_css_ws(bytes[i]) {
                    i += 1;
                }
                if i >= bytes.len() {
                    break;
                }
                let raw = if bytes[i] == b'\'' || bytes[i] == b'"' {
                    let quote = bytes[i];
                    i += 1;
                    let start = i;
                    let mut end = None;
                    while i < bytes.len() {
                        if bytes[i] == b'\\' && i + 1 < bytes.len() {
                            i += 2;
                            continue;
                        }
                        if bytes[i] == quote {
                            end = Some(i);
                            i += 1;
                            break;
                        }
                        i += 1;
                    }
                    let Some(q_end) = end else {
                        break;
                    };
                    // Advance to closing ')'.
                    while i < bytes.len() && bytes[i] != b')' {
                        i += 1;
                    }
                    if i < bytes.len() {
                        i += 1;
                    }
                    trim_css_ws(&s[start..q_end])
                } else {
                    let start = i;
                    while i < bytes.len() && bytes[i] != b')' {
                        i += 1;
                    }
                    if i >= bytes.len() {
                        break;
                    }
                    let end = i;
                    i += 1;
                    trim_css_ws(&s[start..end])
                };
                if let Some(id) = raw.strip_prefix('#')
                    && !id.is_empty()
                {
                    out.push(id);
                }
                continue;
            }
            i += 1;
        }
    }

    struct SimpleSelector {
        tag: Option<String>,
        id: Option<String>,
        classes: Vec<String>,
    }

    impl SimpleSelector {
        fn parse_rightmost(selector: &str) -> SimpleSelector {
            // Take the rightmost compound selector after the last combinator
            // outside `[...]`, `(...)`, and string literals.
            let bytes = selector.as_bytes();
            let mut bracket = 0usize;
            let mut paren = 0usize;
            let mut quote: Option<u8> = None;
            let mut split = 0usize;
            let mut idx = 0;
            while idx < bytes.len() {
                let b = bytes[idx];
                if let Some(q) = quote {
                    if b == b'\\' && idx + 1 < bytes.len() {
                        idx += 2;
                        continue;
                    }
                    if b == q {
                        quote = None;
                    }
                    idx += 1;
                    continue;
                }
                match b {
                    b'\'' | b'"' => quote = Some(b),
                    b'[' => bracket += 1,
                    b']' => bracket = bracket.saturating_sub(1),
                    b'(' => paren += 1,
                    b')' => paren = paren.saturating_sub(1),
                    b' ' | b'\t' | b'\r' | b'\n' | b'\x0C' | b'>' | b'+' | b'~'
                        if bracket == 0 && paren == 0 =>
                    {
                        split = idx + 1;
                    }
                    _ => {}
                }
                idx += 1;
            }
            let compound = trim_css_ws(&selector[split..]);
            let mut tag = None;
            let mut id = None;
            let mut classes = Vec::new();
            let mut i = 0;
            let cb = compound.as_bytes();
            // Leading type selector (if not `*`, `#`, `.`, `[`, `:`).
            if i < cb.len() && !matches!(cb[i], b'*' | b'#' | b'.' | b'[' | b':') {
                let start = i;
                while i < cb.len() && !matches!(cb[i], b'#' | b'.' | b'[' | b':') {
                    i += 1;
                }
                let t = &compound[start..i];
                // Strip optional namespace prefix (`svg|g`).
                let t = t.rsplit_once('|').map_or(t, |(_, name)| name);
                if !t.is_empty() && t != "*" {
                    tag = Some(t.to_string());
                }
            } else if i < cb.len() && cb[i] == b'*' {
                i += 1;
            }
            while i < cb.len() {
                match cb[i] {
                    b'#' => {
                        i += 1;
                        let start = i;
                        while i < cb.len() && !matches!(cb[i], b'#' | b'.' | b'[' | b':') {
                            i += 1;
                        }
                        if start < i {
                            id = Some(compound[start..i].to_string());
                        }
                    }
                    b'.' => {
                        i += 1;
                        let start = i;
                        while i < cb.len() && !matches!(cb[i], b'#' | b'.' | b'[' | b':') {
                            i += 1;
                        }
                        if start < i {
                            classes.push(compound[start..i].to_string());
                        }
                    }
                    b'[' => {
                        i += 1;
                        let mut q: Option<u8> = None;
                        while i < cb.len() {
                            let b = cb[i];
                            if let Some(qc) = q {
                                if b == b'\\' && i + 1 < cb.len() {
                                    i += 2;
                                    continue;
                                }
                                if b == qc {
                                    q = None;
                                }
                            } else if b == b'\'' || b == b'"' {
                                q = Some(b);
                            } else if b == b']' {
                                i += 1;
                                break;
                            }
                            i += 1;
                        }
                    }
                    b':' => {
                        i += 1;
                        let mut p = 0usize;
                        let mut q: Option<u8> = None;
                        while i < cb.len() {
                            let b = cb[i];
                            if let Some(qc) = q {
                                if b == b'\\' && i + 1 < cb.len() {
                                    i += 2;
                                    continue;
                                }
                                if b == qc {
                                    q = None;
                                }
                            } else if b == b'\'' || b == b'"' {
                                q = Some(b);
                            } else if b == b'(' {
                                p += 1;
                            } else if b == b')' {
                                p = p.saturating_sub(1);
                            } else if p == 0 && matches!(b, b'#' | b'.' | b'[' | b':') {
                                break;
                            }
                            i += 1;
                        }
                    }
                    _ => i += 1,
                }
            }
            SimpleSelector { tag, id, classes }
        }

        fn matches(&self, node: usvg::roxmltree::Node<'_, '_>) -> bool {
            if let Some(tag) = &self.tag
                && !node.tag_name().name().eq_ignore_ascii_case(tag)
            {
                return false;
            }
            if let Some(want_id) = &self.id
                && node.attribute("id") != Some(want_id.as_str())
            {
                return false;
            }
            if !self.classes.is_empty() {
                let Some(attr) = node.attribute("class") else {
                    return false;
                };
                for cls in &self.classes {
                    if !attr
                        .split([' ', '\t', '\r', '\n', '\x0C'])
                        .any(|c| c == cls)
                    {
                        return false;
                    }
                }
            }
            true
        }
    }

    struct CssRule {
        selectors: Vec<SimpleSelector>,
        refs: Vec<String>,
        inherits: bool,
    }

    fn strip_css_comments(s: &str) -> String {
        let mut out = String::with_capacity(s.len());
        let bytes = s.as_bytes();
        let mut i = 0;
        let mut quote: Option<u8> = None;
        while i < bytes.len() {
            let b = bytes[i];
            if let Some(q) = quote {
                if b == b'\\' && i + 1 < bytes.len() {
                    out.push_str(&s[i..i + 2]);
                    i += 2;
                    continue;
                }
                if b == q {
                    quote = None;
                }
                let ch = s[i..].chars().next().unwrap();
                out.push(ch);
                i += ch.len_utf8();
                continue;
            }
            if b == b'\'' || b == b'"' {
                quote = Some(b);
                out.push(b as char);
                i += 1;
                continue;
            }
            if b == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'*' {
                i += 2;
                while i + 1 < bytes.len() && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                    i += 1;
                }
                if i + 1 < bytes.len() {
                    i += 2;
                } else {
                    break;
                }
                continue;
            }
            let ch = s[i..].chars().next().unwrap();
            out.push(ch);
            i += ch.len_utf8();
        }
        out
    }

    fn find_unquoted(s: &str, target: u8) -> Option<usize> {
        let bytes = s.as_bytes();
        let mut i = 0;
        let mut quote: Option<u8> = None;
        while i < bytes.len() {
            let b = bytes[i];
            if let Some(q) = quote {
                if b == b'\\' && i + 1 < bytes.len() {
                    i += 2;
                    continue;
                }
                if b == q {
                    quote = None;
                }
            } else if b == b'\'' || b == b'"' {
                quote = Some(b);
            } else if b == target {
                return Some(i);
            }
            i += 1;
        }
        None
    }

    fn split_selectors(prelude: &str) -> Vec<SimpleSelector> {
        let bytes = prelude.as_bytes();
        let mut out = Vec::new();
        let mut start = 0;
        let mut quote: Option<u8> = None;
        let mut bracket = 0usize;
        let mut paren = 0usize;
        let mut i = 0;
        while i < bytes.len() {
            let b = bytes[i];
            if let Some(q) = quote {
                if b == b'\\' && i + 1 < bytes.len() {
                    i += 2;
                    continue;
                }
                if b == q {
                    quote = None;
                }
            } else {
                match b {
                    b'\'' | b'"' => quote = Some(b),
                    b'[' => bracket += 1,
                    b']' => bracket = bracket.saturating_sub(1),
                    b'(' => paren += 1,
                    b')' => paren = paren.saturating_sub(1),
                    b',' if bracket == 0 && paren == 0 => {
                        out.push(SimpleSelector::parse_rightmost(&prelude[start..i]));
                        start = i + 1;
                    }
                    _ => {}
                }
            }
            i += 1;
        }
        out.push(SimpleSelector::parse_rightmost(&prelude[start..]));
        out
    }

    fn parse_css_rules(css: &str, out: &mut Vec<CssRule>) -> Result<(), ArtworkError> {
        // Iteratively parse `{ ... }` blocks while respecting CSS string
        // literals; bound total blocks and rules to prevent quadratic DoS.
        let mut queue = vec![css];
        let mut blocks_seen = 0usize;
        while let Some(mut s) = queue.pop() {
            while let Some(open) = find_unquoted(s, b'{') {
                blocks_seen += 1;
                if blocks_seen > MAX_CSS_BLOCKS {
                    return Err(refuse(SvgRefusal::TooManyGroups(MAX_ISOLATED + 1)));
                }
                let prelude = trim_css_ws(&s[..open]);
                let after = &s[open + 1..];
                let bytes = after.as_bytes();
                let mut depth = 1usize;
                let mut quote: Option<u8> = None;
                let mut close = None;
                let mut i = 0;
                while i < bytes.len() {
                    let b = bytes[i];
                    if let Some(q) = quote {
                        if b == b'\\' && i + 1 < bytes.len() {
                            i += 2;
                            continue;
                        }
                        if b == q {
                            quote = None;
                        }
                    } else if b == b'\'' || b == b'"' {
                        quote = Some(b);
                    } else if b == b'{' {
                        depth += 1;
                    } else if b == b'}' {
                        depth -= 1;
                        if depth == 0 {
                            close = Some(i);
                            break;
                        }
                    }
                    i += 1;
                }
                let Some(end) = close else {
                    // Unclosed block: conservatively treat remaining `url(#...)`
                    // as universal.
                    let mut raw_refs = Vec::new();
                    extract_url_ids(after, &mut raw_refs);
                    let inherits = contains_inherit_token(after);
                    if !raw_refs.is_empty() || inherits {
                        if out.len() >= MAX_CSS_RULES {
                            return Err(refuse(SvgRefusal::TooManyGroups(MAX_ISOLATED + 1)));
                        }
                        out.push(CssRule {
                            selectors: vec![SimpleSelector {
                                tag: None,
                                id: None,
                                classes: Vec::new(),
                            }],
                            refs: raw_refs.into_iter().map(str::to_string).collect(),
                            inherits,
                        });
                    }
                    break;
                };
                let body = &after[..end];
                s = &after[end + 1..];
                if prelude.starts_with('@') {
                    queue.push(body);
                    continue;
                }
                let mut raw_refs = Vec::new();
                extract_url_ids(body, &mut raw_refs);
                let inherits = contains_inherit_token(body);
                if raw_refs.is_empty() && !inherits {
                    continue;
                }
                if out.len() >= MAX_CSS_RULES {
                    return Err(refuse(SvgRefusal::TooManyGroups(MAX_ISOLATED + 1)));
                }
                out.push(CssRule {
                    selectors: split_selectors(prelude),
                    refs: raw_refs.into_iter().map(str::to_string).collect(),
                    inherits,
                });
            }
        }
        Ok(())
    }

    let mut css_rules: Vec<CssRule> = Vec::new();
    for style_node in doc
        .descendants()
        .filter(|n| n.is_element() && n.tag_name().name() == "style")
    {
        let mut text = String::new();
        for child in style_node.children() {
            if let Some(t) = child.text() {
                text.push_str(t);
            }
        }
        if !text.is_empty() {
            let cleaned = strip_css_comments(&text);
            parse_css_rules(&cleaned, &mut css_rules)?;
        }
    }

    fn collect_direct_refs<'a>(
        node: usvg::roxmltree::Node<'a, '_>,
        css_rules: &'a [CssRule],
        out: &mut Vec<&'a str>,
    ) -> bool {
        let mut inherits = false;
        for attr in ["mask", "clip-path", "style"] {
            if let Some(v) = node.attribute(attr) {
                extract_url_ids(v, out);
                if contains_inherit_token(v) {
                    inherits = true;
                }
            }
        }
        for rule in css_rules {
            if rule.selectors.iter().any(|sel| sel.matches(node)) {
                for r in &rule.refs {
                    out.push(r.as_str());
                }
                if rule.inherits {
                    inherits = true;
                }
            }
        }
        inherits
    }

    enum Step<'a, 'd> {
        Visit(usvg::roxmltree::Node<'a, 'd>, usize),
        PopRef,
    }

    // Iterative traversal with an explicit heap stack so neither deep DOM
    // nesting nor clip/mask/<use> indirection can overflow the thread stack.
    let mut ref_stack: Vec<usvg::roxmltree::NodeId> = Vec::new();
    let mut work: Vec<Step<'_, '_>> = vec![Step::Visit(doc.root_element(), 0)];
    let mut clip_visits = 0usize;
    let mut total_visits = 0usize;

    while let Some(step) = work.pop() {
        let (node, depth) = match step {
            Step::PopRef => {
                ref_stack.pop();
                continue;
            }
            Step::Visit(n, d) => (n, d),
        };
        if depth > MAX_XML_DEPTH {
            return Err(refuse(SvgRefusal::TooDeep(depth)));
        }

        let mut refs: Vec<&str> = Vec::new();
        let mut inherits = collect_direct_refs(node, &css_rules, &mut refs);
        // Resolve `clip-path="inherit"` / `mask="inherit"` up the ancestor chain
        // so inherited clip/mask links cannot hide 3-hop cycles or DAGs.
        if inherits {
            let mut cur = node.parent_element();
            let mut steps = 0usize;
            while let Some(anc) = cur {
                steps += 1;
                if steps > MAX_XML_DEPTH {
                    return Err(refuse(SvgRefusal::TooDeep(steps)));
                }
                inherits = collect_direct_refs(anc, &css_rules, &mut refs);
                if !inherits {
                    break;
                }
                cur = anc.parent_element();
            }
        }
        if node.tag_name().name() == "use" {
            for attr in node.attributes() {
                if attr.name() == "href"
                    && let Some(id) = attr.value().trim().strip_prefix('#')
                    && !id.is_empty()
                {
                    refs.push(id);
                }
            }
        }

        // Push DOM children first (LIFO) so referenced targets are visited before
        // moving on, matching depth-first order.
        let children: Vec<_> = node
            .children()
            .filter(|c| {
                c.is_element()
                    && !matches!(
                        c.tag_name().name(),
                        "defs" | "clipPath" | "mask" | "style" | "symbol"
                    )
            })
            .collect();
        for child in children.into_iter().rev() {
            work.push(Step::Visit(child, depth + 1));
        }

        for id in refs.into_iter().rev() {
            let Some(nodes) = targets.get(id) else {
                continue;
            };
            for &target in nodes.iter().rev() {
                // Any clip/mask/<use> cycle (including 3-hop cycles that usvg's
                // 2-hop fix_recursive_links does not break) is refused upfront.
                if ref_stack.contains(&target.id()) {
                    return Err(refuse(SvgRefusal::TooManyGroups(MAX_ISOLATED + 1)));
                }
                total_visits += 1;
                if total_visits > MAX_TOTAL_VISITS || ref_stack.len() >= MAX_XML_DEPTH {
                    return Err(refuse(SvgRefusal::TooManyGroups(MAX_ISOLATED + 1)));
                }
                if matches!(target.tag_name().name(), "clipPath" | "mask") {
                    clip_visits += 1;
                    if clip_visits > MAX_CLIP_VISITS {
                        return Err(refuse(SvgRefusal::TooManyGroups(MAX_ISOLATED + 1)));
                    }
                }
                work.push(Step::PopRef);
                ref_stack.push(target.id());
                work.push(Step::Visit(target, depth + 1));
            }
        }
    }
    Ok(())
}

/// Visit every clip-path and mask subroot attached to `g`, following arbitrarily
/// deep `clip_path()` / `mask()` chains rather than stopping at depth 2 as
/// `usvg::Group::subroots` does.
fn visit_group_subroots(g: &usvg::Group, mut f: impl FnMut(&usvg::Group, usize, Transform)) {
    let mut clip = g.clip_path();
    let mut step = 0usize;
    while let Some(c) = clip {
        f(c.root(), step, c.transform());
        clip = c.clip_path();
        step += 1;
        if step > MAX_ISOLATION_DEPTH + 2 {
            break;
        }
    }
    let mut mask = g.mask();
    let mut step = 0usize;
    while let Some(m) = mask {
        f(m.root(), step, Transform::identity());
        mask = m.mask();
        step += 1;
        if step > MAX_ISOLATION_DEPTH + 2 {
            break;
        }
    }
}

fn has_nested_filter(g: &usvg::Group, depth: usize) -> bool {
    if !g.filters().is_empty() {
        return true;
    }
    if depth > MAX_ISOLATION_DEPTH + 2 {
        return false;
    }
    for child in g.children() {
        if let usvg::Node::Group(cg) = child {
            if has_nested_filter(cg, depth + 1) {
                return true;
            }
            let mut found = false;
            visit_group_subroots(cg, |sg, step, _| {
                if !found && has_nested_filter(sg, depth + 1 + step) {
                    found = true;
                }
            });
            if found {
                return true;
            }
        }
    }
    false
}

/// Count the groups resvg must draw into a layer of their own, and how deeply
/// they nest, including those inside clip paths and masks at any chain depth.
fn isolation(g: &usvg::Group, depth: usize, count: &mut usize, deepest: &mut usize) {
    if *count > MAX_ISOLATED || *deepest > MAX_ISOLATION_DEPTH {
        return;
    }
    let depth = if g.should_isolate() {
        *count += 1;
        depth + 1
    } else {
        depth
    };
    *deepest = (*deepest).max(depth);
    if *count > MAX_ISOLATED || *deepest > MAX_ISOLATION_DEPTH {
        return;
    }
    for child in g.children() {
        if *count > MAX_ISOLATED || *deepest > MAX_ISOLATION_DEPTH {
            return;
        }
        if let usvg::Node::Group(cg) = child {
            isolation(cg, depth, count, deepest);
            let child_depth = depth + usize::from(cg.should_isolate());
            if *count > MAX_ISOLATED || *deepest > MAX_ISOLATION_DEPTH {
                return;
            }
            visit_group_subroots(cg, |sg, step, _| {
                if step > 0 {
                    *count += 1;
                    *deepest = (*deepest).max(child_depth + step);
                }
                isolation(sg, child_depth + step, count, deepest);
            });
        }
    }
}

fn transform_max_scale(t: Transform) -> f32 {
    let s1 = t.sx.hypot(t.ky);
    let s2 = t.kx.hypot(t.sy);
    s1.max(s2)
}

fn path_has_curves(path: &usvg::tiny_skia_path::Path) -> bool {
    use usvg::tiny_skia_path::PathSegment;
    path.segments()
        .any(|s| matches!(s, PathSegment::QuadTo(..) | PathSegment::CubicTo(..)))
}

/// Add up the dashes every dashed stroke will be cut into, and reject dashed
/// curved paths under extreme transform scales that would cause tiny-skia's
/// `ContourMeasureIter` to subdivide curves 2^20 times before `MAX_DASH_COUNT`.
fn count_dashes(g: &usvg::Group, xf: Transform, depth: usize, total: &mut f64) {
    if total.is_nan() || *total > MAX_DASHES || depth > MAX_ISOLATION_DEPTH + 4 {
        return;
    }
    let xf = xf.pre_concat(g.transform());
    for child in g.children() {
        if total.is_nan() || *total > MAX_DASHES {
            return;
        }
        match child {
            usvg::Node::Group(cg) => {
                count_dashes(cg, xf, depth + 1, total);
                if total.is_nan() || *total > MAX_DASHES {
                    return;
                }
                visit_group_subroots(cg, |sg, _, sub_xf| {
                    count_dashes(sg, xf.pre_concat(sub_xf), depth + 1, total);
                });
            }
            usvg::Node::Path(p) => {
                if let Some(array) = p.stroke().and_then(|s| s.dasharray()) {
                    if path_has_curves(p.data()) {
                        let scale = transform_max_scale(xf);
                        if !scale.is_finite() || scale > MAX_DASH_CURVE_SCALE {
                            *total = MAX_DASHES + 1.0;
                            return;
                        }
                    }
                    let period: f64 = array.iter().map(|&v| f64::from(v)).sum();
                    let per = (array.len() / 2) as f64;
                    *total += outline_length(p.data()) * per / period;
                }
            }
            _ => {}
        }
    }
}

/// The length of every segment's control polygon, closing lines included.
fn outline_length(path: &usvg::tiny_skia_path::Path) -> f64 {
    use usvg::tiny_skia_path::{PathSegment, Point};
    let dist = |a: Point, b: Point| f64::from(a.distance(b));
    let (mut len, mut at, mut start) = (0.0, Point::zero(), Point::zero());
    for seg in path.segments() {
        match seg {
            PathSegment::MoveTo(p) => {
                (at, start) = (p, p);
            }
            PathSegment::LineTo(p) => {
                len += dist(at, p);
                at = p;
            }
            PathSegment::QuadTo(c, p) => {
                len += dist(at, c) + dist(c, p);
                at = p;
            }
            PathSegment::CubicTo(c1, c2, p) => {
                len += dist(at, c1) + dist(c1, c2) + dist(c2, p);
                at = p;
            }
            PathSegment::Close => {
                len += dist(at, start);
                at = start;
            }
        }
    }
    len
}

/// A length in dots, at least one; `as` saturates and takes NaN to zero.
fn dots(v: f32) -> u32 {
    (v.round() as u32).max(1)
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::Engine;

    /// The second guard behind the refusal of `<image>`, reached directly:
    /// with these options, nothing is loaded from a data URL or a file.
    #[test]
    fn options_load_nothing() {
        let png = Artwork {
            w: 1,
            h: 1,
            px: vec![0],
        }
        .to_png()
        .unwrap();
        let file = std::env::temp_dir().join(format!("relabel-svg-{}.png", std::process::id()));
        std::fs::write(&file, &png).unwrap();
        let data = format!(
            "data:image/png;base64,{}",
            base64::engine::general_purpose::STANDARD.encode(&png)
        );
        for href in [
            data.as_str(),
            file.to_str().unwrap(),
            "relabel-svg-nearby.png",
        ] {
            let text = format!(
                r#"<svg xmlns="http://www.w3.org/2000/svg" width="8" height="8"><image href="{href}" width="8" height="8"/></svg>"#
            );
            let doc = usvg::roxmltree::Document::parse(&text).unwrap();
            let tree = usvg::Tree::from_xmltree(&doc, &options(Dpmm::DPI_203)).unwrap();
            assert!(!tree.root().has_children(), "{href} was loaded");
        }
        let _ = std::fs::remove_file(&file);
    }
}
